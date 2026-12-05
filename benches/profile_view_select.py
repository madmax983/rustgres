#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for `SELECT * FROM <view>` where
the view wraps a base table with a small expression list and a WHERE
filter -- and the same query against a view stacked N layers deep (a
"clean view -> summary view -> dashboard view" layering reporting/BI
schemas commonly use). Every ORM/BI tool/report that reads through a
view runs exactly this shape.

Each layer is CREATE VIEW bench_vI AS SELECT id, a+1 AS a, b*2 AS b FROM
bench_v(I-1) WHERE a > 0, stacked on the previous layer (layer 0 is the
base table itself -- a control with zero views in the FROM chain). The
same `SELECT * FROM <outermost>` statement runs `--rounds` times inside
one profiled process, so per-statement cost dominates one-time server
startup.

Launches its own `rustgres` server instance directly under valgrind
(same self-contained pattern as `profile_view_checkoption.py`).

Usage:
    cargo build
    python3 benches/profile_view_select.py --tool callgrind --sizes --rounds 50
    python3 benches/profile_view_select.py --tool callgrind --layers 0 --rounds 50  # control
    python3 benches/profile_view_select.py --tool dhat --layers 4 --rounds 10
"""
import argparse
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
BIN = os.path.join(ROOT, "target", "debug", "rustgres")
DEFAULT_LAYERS = [0, 1, 2, 4, 8]
BASE_ROWS = 200


def find_vg():
    vg = shutil.which("valgrind")
    if not vg:
        print("valgrind not found on PATH", file=sys.stderr)
        sys.exit(1)
    return vg


def free_port():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


class Wire:
    """Minimal simple-query client (startup + Query + sync wait)."""

    def __init__(self, port, timeout=900):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        body = struct.pack("!i", 196608) + b"user\x00postgres\x00\x00"
        self.s.sendall(struct.pack("!i", len(body) + 4) + body)
        while True:
            t, _ = self._msg()
            if t == b"Z":
                break

    def _rd(self, n):
        d = b""
        while len(d) < n:
            c = self.s.recv(n - len(d))
            if not c:
                raise RuntimeError("connection closed")
            d += c
        return d

    def _msg(self):
        t = self._rd(1)
        ln = struct.unpack("!i", self._rd(4))[0]
        return t, self._rd(ln - 4)

    def simple(self, q):
        qb = q.encode()
        self.s.sendall(struct.pack("!c", b"Q") + struct.pack("!i", len(qb) + 5) + qb + b"\x00")
        msgs = []
        while True:
            t, p = self._msg()
            msgs.append((t, p))
            if t == b"Z":
                return msgs
            if t == b"E":
                raise RuntimeError(p)

    def close(self):
        self.s.close()


def run_one(tool, layers, rounds, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgviewselprof_")
    log_dir = tempfile.mkdtemp(prefix="rgviewselprof_log_")
    log = os.path.join(log_dir, f"{tool}.out")
    args = [vg, f"--tool={tool}", f"--log-file={log}"]
    if tool == "callgrind":
        args += [
            "--callgrind-out-file=" + os.path.join(log_dir, "callgrind.out"),
            "--collect-jumps=yes",
            "--cache-sim=yes",
            "--branch-sim=yes",
        ]
    elif tool == "dhat":
        args += ["--dhat-out-file=" + os.path.join(log_dir, "dhat.out")]
    proc = subprocess.Popen(
        args + [BIN, "--data-dir", data_dir, "--port", str(port)],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        for _ in range(900):
            try:
                s = socket.create_connection(("127.0.0.1", port), timeout=1)
                s.close()
                break
            except OSError:
                time.sleep(0.5)
        else:
            raise RuntimeError("server did not start")

        w = Wire(port, timeout=900)
        w.simple(
            "CREATE TABLE bench_base(id SERIAL PRIMARY KEY, a INT, b INT, c TEXT)"
        )
        w.simple(
            "INSERT INTO bench_base(a, b, c) "
            f"SELECT g, g * 2, 'row' || g FROM generate_series(1, {BASE_ROWS}) g"
        )
        prev = "bench_base"
        for i in range(1, layers + 1):
            name = f"bench_v{i}"
            w.simple(
                f"CREATE VIEW {name} AS SELECT id, a + 1 AS a, b * 2 AS b, c "
                f"FROM {prev} WHERE a > 0"
            )
            prev = name
        target = prev

        # The statement under measurement, run --rounds times so
        # per-statement cost dominates one-time server/connection
        # startup. Each round is independent (SELECT only, no writes).
        for _ in range(rounds):
            w.simple(f"SELECT * FROM {target}")
        w.close()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=180)
        except Exception:
            proc.kill()
        shutil.rmtree(data_dir, ignore_errors=True)

    result = {}
    if tool == "callgrind":
        cg_out = os.path.join(log_dir, "callgrind.out")
        with open(cg_out) as f:
            for line in f:
                if line.startswith("totals:"):
                    result["Ir"] = int(line.split(":")[1].strip().split()[0])
        result["path"] = cg_out
    elif tool == "dhat":
        result["path"] = os.path.join(log_dir, "dhat.out")
        with open(result["path"]) as f:
            txt = f.read()
        result["raw"] = txt
    if keep_log:
        shutil.copy(result["path"], keep_log)
        result["kept"] = keep_log
    else:
        shutil.rmtree(log_dir, ignore_errors=True)
    return result


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                  formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tool", choices=["callgrind", "dhat"], default="callgrind")
    ap.add_argument("--layers", type=int, default=4,
                     help="number of views stacked on the base table "
                          "(0 = plain table, no view; default 4)")
    ap.add_argument("--rounds", type=int, default=20,
                     help="times the SELECT runs inside the one profiled "
                          "process (default 20)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --layers at {DEFAULT_LAYERS} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    layer_sizes = DEFAULT_LAYERS if args.sizes else [args.layers]
    single = not args.sizes
    for layers in layer_sizes:
        r = run_one(args.tool, layers, args.rounds,
                    keep_log=args.keep_log if single else None)
        if args.tool == "callgrind":
            print(f"layers={layers} rounds={args.rounds} Ir={r.get('Ir')}")
        else:
            lines = [ln for ln in r["raw"].splitlines()
                     if "total:" in ln or "At t-end" in ln or "guest_insns" in ln]
            print(f"layers={layers} rounds={args.rounds}")
            for ln in lines[:6]:
                print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

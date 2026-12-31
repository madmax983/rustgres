#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for a multi-action
ALTER TABLE ... ALTER COLUMN TYPE ... USING ... statement against a
table that already holds rows.

v2.69 (cluster B1, src/exec/alter.rs) added `precompute_alter_type_values`:
when a single ALTER TABLE statement carries two or more ALTER COLUMN TYPE
actions, every USING expression is evaluated once per column against the
table's original image (`exec_alter_flags`), then `alter_column_type_ext`'s
own per-action row-rewrite loop looks the precomputed values up instead of
re-evaluating. This is the ordinary multi-column type-widening migration
shape (`ALTER TABLE t ALTER COLUMN a TYPE bigint USING a * 1, ALTER COLUMN
b TYPE bigint USING b + 0`) and has never been profiled by a prior Bolt
harness -- it is brand new in this revision.

Launches its own `rustgres` server instance directly under valgrind (same
self-contained pattern as `profile_fk_addconstraint.py`).

`--rows` sizes the table both the precompute pass and the row-rewrite pass
scan. `--actions` is the number of ALTER COLUMN TYPE ... USING clauses in
the one statement (>=2 triggers the precomputed path; use 1 as a control
that takes the ordinary per-action live-row branch instead).

Usage:
    cargo build
    python3 benches/profile_alter_column_type_multi.py --tool callgrind --rows 2000
    python3 benches/profile_alter_column_type_multi.py --tool dhat --rows 2000

    # all three sizes in one go, printing just the Ir totals:
    python3 benches/profile_alter_column_type_multi.py --tool callgrind --sizes
"""
import argparse
import json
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
DEFAULT_SIZES = [500, 1000, 2000]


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

    def __init__(self, port, timeout=600):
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


def run_one(tool, rows, actions, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgaltertypeprof_")
    log_dir = tempfile.mkdtemp(prefix="rgaltertypeprof_log_")
    log = os.path.join(log_dir, f"{tool}-vglog.out")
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
            "CREATE TABLE bench_altertype(id INT PRIMARY KEY, a INT, b INT, c INT, d INT)"
        )
        w.simple(
            f"INSERT INTO bench_altertype SELECT g, g, g * 2, g * 3, g * 5 "
            f"FROM generate_series(1, {rows}) g"
        )
        # One statement: `actions` ALTER COLUMN TYPE ... USING clauses.
        # Each targets a distinct column so none depends on another's
        # converted value (isolates the precompute/row-rewrite cost from
        # the "later action reads an earlier action's new value" path).
        cols = ["a", "b", "c", "d"][:actions]
        clauses = ", ".join(
            f"ALTER COLUMN {c} TYPE BIGINT USING {c}::bigint * 1" for c in cols
        )
        w.simple(f"ALTER TABLE bench_altertype {clauses}")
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
    ap.add_argument("--rows", type=int, default=2000,
                     help="rows already in the table before ALTER TABLE (default 2000)")
    ap.add_argument("--actions", type=int, default=2,
                     help="number of ALTER COLUMN TYPE ... USING clauses in the one "
                          "statement; >=2 triggers the precomputed path, 1 is the "
                          "ordinary live-row control (default 2)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --rows at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.rows]
    for n in sizes:
        r = run_one(args.tool, n, args.actions,
                    keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"rows={n} actions={args.actions} Ir={r.get('Ir')}")
        else:
            d = json.loads(r["raw"])
            tb = sum(p.get("tb", 0) for p in d["pps"])
            tbk = sum(p.get("tbk", 0) for p in d["pps"])
            print(f"rows={n} actions={args.actions} "
                  f"total_bytes={tb} total_allocations={tbk}")


if __name__ == "__main__":
    main()

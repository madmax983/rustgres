#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for `has_table_privilege()`
(`src/exec/privfuncs.rs`), never profiled before.

Realistic shape: `has_table_privilege(table, priv)` is PG's documented
way to gate per-row visibility/annotations by privilege -- the classic
uses are a WHERE-clause access filter ("only show rows the caller may
read") and a SELECT-list flag column an app's access-control layer
reads back (an audit/annotation pattern: tag every row with whether
the current session could act on the underlying table). Either way the
executor evaluates the call once per row even though its arguments
(the role, the literal table name, the literal privilege string) never
change across rows in a single statement. This driver builds a table
of `--rows` rows and runs

    SELECT id FROM bench_priv WHERE has_table_privilege('bench_priv', 'SELECT')

through the real wire protocol / public SQL entry point.

Usage:
    cargo build
    python3 benches/profile_has_table_privilege.py --tool callgrind --rows 4000
    python3 benches/profile_has_table_privilege.py --tool dhat --rows 4000

    # several row counts in one go, printing just the Ir totals:
    python3 benches/profile_has_table_privilege.py --tool callgrind --sizes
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
DEFAULT_SIZES = [1000, 4000, 16000]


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


def run_one(tool, rows, queries, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rghastp_")
    log_dir = tempfile.mkdtemp(prefix="rghastp_log_")
    log = os.path.join(log_dir, f"{tool}.log")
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
        w.simple("CREATE TABLE bench_priv (id int PRIMARY KEY, body text)")

        chunk = 500
        for base in range(0, rows, chunk):
            n = min(chunk, rows - base)
            vals = ",".join(
                "({},'row body {}')".format(base + i, base + i) for i in range(n)
            )
            w.simple(f"INSERT INTO bench_priv VALUES {vals}")

        # The documented has_table_privilege() shape: a per-row
        # access-filter predicate whose arguments are constant across
        # the whole statement.
        q = "SELECT id FROM bench_priv WHERE has_table_privilege('bench_priv', 'SELECT')"
        for _ in range(queries):
            msgs = w.simple(q)
            n_rows = sum(1 for t, _ in msgs if t == b"D")
            assert n_rows == rows, (n_rows, rows)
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
    ap.add_argument("--rows", type=int, default=4000,
                     help="rows in bench_priv (default 4000)")
    ap.add_argument("--queries", type=int, default=5,
                     help="rounds of the has_table_privilege() query (default 5)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --rows at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.rows]
    for n in sizes:
        r = run_one(args.tool, n, args.queries,
                    keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"rows={n} queries={args.queries} Ir={r.get('Ir')}")
        else:
            d = json.loads(r["raw"])
            tb = sum(p.get("tb", 0) for p in d["pps"])
            tbk = sum(p.get("tbk", 0) for p in d["pps"])
            print(f"rows={n} queries={args.queries} "
                  f"total_bytes={tb} total_allocations={tbk}")


if __name__ == "__main__":
    main()

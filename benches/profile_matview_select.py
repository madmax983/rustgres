#!/usr/bin/env python3
"""Self-contained callgrind driver for SELECT-from-a-materialized-view
(`src/exec/views.rs`), never profiled before.

Realistic shape: a reporting dashboard that refreshes a summary
materialized view once (batch job, e.g. nightly) and then queries it
repeatedly during the day — the textbook reason to use a materialized
view instead of a plain view in the first place (pay the aggregation
cost once, read the cached result many times):

    CREATE TABLE bench_src(id INT, dept INT, val INT);
    CREATE MATERIALIZED VIEW bench_mv AS
        SELECT dept, count(*) AS n, sum(val) AS total
        FROM bench_src GROUP BY dept;
    REFRESH MATERIALIZED VIEW bench_mv;
    SELECT * FROM bench_mv;   -- repeated --selects times

`src/exec/views.rs::exec_refresh_matview`'s own comment states the
design: "the engine evaluates views at read time, so this just flips
`populated`" — i.e. REFRESH does not snapshot/cache any rows; it only
runs the query once for validation and flips a flag. Every subsequent
`SELECT * FROM bench_mv` re-runs the *entire* defining query (the
GROUP BY/aggregate over all of `bench_src`) from scratch, identically
to querying a plain (non-materialized) VIEW.

This driver holds `--rows` (bench_src size) fixed and varies
`--selects` (how many times the matview is queried after one REFRESH)
to show whether Ir scales with `--selects` (no caching -- the defining
query really does re-run every time) or stays flat (cached).

Usage:
    cargo build
    python3 benches/profile_matview_select.py --rows 2000 --selects 10
    python3 benches/profile_matview_select.py --rows 2000 --sizes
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
DEFAULT_SELECT_COUNTS = [1, 10, 20]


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


def tag_of(msgs):
    for t, p in msgs:
        if t == b"C":
            end = p.index(b"\x00")
            return p[:end].decode()
    return None


def run_one(rows, selects, groups=10, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgmv_")
    log_dir = tempfile.mkdtemp(prefix="rgmv_log_")
    log = os.path.join(log_dir, "callgrind.log")
    args = [
        vg, "--tool=callgrind", f"--log-file={log}",
        "--callgrind-out-file=" + os.path.join(log_dir, "callgrind.out"),
        "--collect-jumps=yes", "--cache-sim=yes", "--branch-sim=yes",
    ]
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
        w.simple("CREATE TABLE bench_src (id INT PRIMARY KEY, dept INT, val INT)")

        chunk = 1000
        for base in range(0, rows, chunk):
            n = min(chunk, rows - base)
            vals = ",".join(
                f"({i},{i % groups},{(i * 7 + 3) % 1000})"
                for i in range(base, base + n)
            )
            r = w.simple(f"INSERT INTO bench_src VALUES {vals}")
            assert tag_of(r) == f"INSERT 0 {n}", tag_of(r)

        r = w.simple(
            "CREATE MATERIALIZED VIEW bench_mv AS "
            "SELECT dept, count(*) AS n, sum(val) AS total "
            "FROM bench_src GROUP BY dept"
        )
        assert tag_of(r) == "CREATE MATERIALIZED VIEW", tag_of(r)
        r = w.simple("REFRESH MATERIALIZED VIEW bench_mv")
        assert tag_of(r) == "REFRESH MATERIALIZED VIEW", tag_of(r)

        for _ in range(selects):
            msgs = w.simple("SELECT * FROM bench_mv")
            tag = tag_of(msgs)
            if tag != f"SELECT {groups}":
                raise RuntimeError(f"unexpected tag {tag!r}")
        w.close()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=180)
        except Exception:
            proc.kill()
        shutil.rmtree(data_dir, ignore_errors=True)

    cg_out = os.path.join(log_dir, "callgrind.out")
    ir = None
    with open(cg_out) as f:
        for line in f:
            if line.startswith("totals:"):
                ir = int(line.split(":")[1].strip().split()[0])
    if keep_log:
        shutil.copy(cg_out, keep_log)
    shutil.rmtree(log_dir, ignore_errors=True)
    return ir


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                  formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--rows", type=int, default=2000,
                     help="rows in bench_src (default 2000)")
    ap.add_argument("--groups", type=int, default=10,
                     help="distinct dept values / matview row count (default 10)")
    ap.add_argument("--selects", type=int, default=10,
                     help="SELECT * FROM bench_mv repetitions after one REFRESH "
                          "(default 10)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --selects at {DEFAULT_SELECT_COUNTS} in one go, "
                          "rows/groups fixed")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw callgrind profile to this path "
                          "(single-run mode only)")
    args = ap.parse_args()

    counts = DEFAULT_SELECT_COUNTS if args.sizes else [args.selects]
    for n in counts:
        ir = run_one(args.rows, n, args.groups,
                     keep_log=args.keep_log if not args.sizes else None)
        print(f"rows={args.rows} groups={args.groups} selects={n} Ir={ir}")


if __name__ == "__main__":
    main()

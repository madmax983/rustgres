#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for v2.66 GROUPING SETS / CUBE /
ROLLUP execution (src/exec/agg.rs `exec_agg`'s `stmt.group_by_sets`
branch), never profiled since it landed in fcf6adf.

`exec_agg` resolves a CUBE/ROLLUP/GROUPING SETS clause into its N
component grouping sets (`resolve_grouping_sets_scoped`) and then calls
`exec_agg_one(..., set, ..., rows, ...)` **once per set**, each call
re-walking the *entire* input row slice from scratch: re-evaluating the
grouping-key expressions for every row (`eval_expr` in the `for row in
rows.iter()` loop) and rebuilding the hash-group index
(`HashMap<Vec<u8>, usize>`) from nothing. A `CUBE(a, b, c)` is 8 sets,
so the row source is walked 8 times for one SQL statement.

Realistic shape: the textbook OLAP subtotal query -- "sales by region,
product and channel, with subtotals at every rollup level" -- exactly
what `CUBE`/`ROLLUP` exist for:

    SELECT region, product, channel, sum(amount), count(*)
    FROM sales
    GROUP BY CUBE(region, product, channel)

driven through the real wire protocol / public SQL entry point against
a `sales` fact table with realistic low-cardinality dimension columns
and a skewed row count, not a microbenchmark of `exec_agg_one` in
isolation.

Usage:
    cargo build
    python3 benches/profile_grouping_sets.py --tool callgrind --rows 20000 --queries 20
    python3 benches/profile_grouping_sets.py --tool dhat --rows 20000 --queries 20

    # several row counts in one go, printing just the Ir totals:
    python3 benches/profile_grouping_sets.py --tool callgrind --sizes
"""
import argparse
import os
import random
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
BIN = os.path.join(ROOT, "target", "debug", "rustgres")
DEFAULT_SIZES = [5000, 10000, 20000]

REGIONS = ["east", "west", "north", "south", "central"]
PRODUCTS = ["widget", "gadget", "gizmo", "doohickey", "thingamajig",
            "contraption", "apparatus", "device", "unit", "module"]
CHANNELS = ["retail", "online", "wholesale"]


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
    data_dir = tempfile.mkdtemp(prefix="rggs_")
    log_dir = tempfile.mkdtemp(prefix="rggs_log_")
    # NOTE: --log-file must not collide with --callgrind-out-file /
    # --dhat-out-file below (both under log_dir) -- a collision splices
    # valgrind's own summary text into the profile data. See
    # benches/BASELINE.md, 2026-11-09 route_partition_inserts entry.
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
        w.simple(
            "CREATE TABLE sales (id int PRIMARY KEY, region text, "
            "product text, channel text, amount int)"
        )

        rng = random.Random(42)
        # Bulk load in chunks of 500 rows/statement -- a realistic bulk
        # insert, not a per-row round trip (setup cost should stay small
        # next to the repeated GROUP BY rounds below).
        chunk = 500
        for base in range(0, rows, chunk):
            n = min(chunk, rows - base)
            vals = []
            for i in range(n):
                rid = base + i
                region = rng.choice(REGIONS)
                product = rng.choice(PRODUCTS)
                channel = rng.choice(CHANNELS)
                amount = rng.randint(1, 10000)
                vals.append(
                    f"({rid},'{region}','{product}','{channel}',{amount})"
                )
            w.simple(f"INSERT INTO sales VALUES {','.join(vals)}")

        # Each round: one CUBE query over the whole fact table -- 8
        # full re-walks of `rows` inside exec_agg (2^3 grouping sets),
        # like a dashboard repeatedly refreshing a subtotal report.
        sql = (
            "SELECT region, product, channel, sum(amount), count(*) "
            "FROM sales GROUP BY CUBE(region, product, channel)"
        )
        for _ in range(queries):
            w.simple(sql)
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
    ap.add_argument("--rows", type=int, default=20000,
                     help="rows in sales (default 20000)")
    ap.add_argument("--queries", type=int, default=20,
                     help="rounds of the CUBE query over the table (default 20)")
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
            lines = [ln for ln in r["raw"].splitlines()
                     if "total:" in ln or "At t-end" in ln or "guest_insns" in ln]
            print(f"rows={n} queries={args.queries}")
            for ln in lines[:6]:
                print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

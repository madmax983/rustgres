#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for a user-defined aggregate
used as a window function (v2.59 AGGREGATES RESIDUE, src/exec/window.rs
`WindowFunc::User` branch / src/exec/agg.rs `eval_user_agg_values`),
never profiled since it landed.

Realistic shape: a ledger table (one row per transaction, `amt` the
transaction amount) queried with a cumulative running-total window
query over a *user-defined* aggregate --

    run_total(amt) OVER (ORDER BY id)

-- the textbook "custom running aggregate" use case CREATE AGGREGATE
exists for (PG's own docs use this exact running-sum shape as the
CREATE AGGREGATE tutorial example). The default frame is
`RANGE UNBOUNDED PRECEDING AND CURRENT ROW`, so the frame only grows
as the row position advances. `compute_partition`'s `WindowFunc::User`
arm re-gathers the *entire* frame's argument tuples from position 0
on every output row and re-folds them through the aggregate's
transition function from scratch (`eval_user_agg_values` re-parses
the INITCOND literal and replays every prior row's SFUNC call every
time) -- an O(n) rescan+refold per row, so one partition of n rows
costs O(n^2) total, the same class of waste the built-in
`sum_int_cat` fast path and the RANGE-offset `RangeFrameCursor` fix
already avoid for *built-in* aggregates.

`--sizes` runs several partition sizes in one go so the Ir growth
curve (quadratic vs. linear) is visible directly from instruction
counts, per Bolt's asymptotic-argument evidence rule.

Usage:
    cargo build
    python3 benches/profile_window_user_agg.py --tool callgrind --rows 200
    python3 benches/profile_window_user_agg.py --tool dhat --rows 200

    # several partition sizes in one go, printing just the Ir totals:
    python3 benches/profile_window_user_agg.py --tool callgrind --sizes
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
# NOTE: the O(n^2) baseline cost here is steep enough (measured
# ~542M/1.2B/2.1B Ir at rows=100/150/200, queries=1) that the usual
# 500/1000/2000 sizes this file's siblings use would each take several
# CPU-minutes under callgrind at the baseline. Smaller sizes still show
# the curve clearly.
DEFAULT_SIZES = [100, 150, 200]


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
    data_dir = tempfile.mkdtemp(prefix="rgwinuagg_")
    log_dir = tempfile.mkdtemp(prefix="rgwinuagg_log_")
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
        # The PG CREATE AGGREGATE tutorial's own running-sum example
        # shape: a SQL-language SFUNC plus a STYPE/INITCOND, no
        # finalfunc. Not `sum`/`int4pl` (which the engine already
        # fast-paths for cumulative integer frames) -- a genuinely
        # user-defined aggregate, the case that path has no coverage
        # for.
        w.simple(
            "CREATE FUNCTION run_total_sfunc(state numeric, val numeric) "
            "RETURNS numeric AS $$ SELECT $1 + $2 $$ LANGUAGE SQL"
        )
        w.simple(
            "CREATE AGGREGATE run_total(numeric) "
            "(SFUNC = run_total_sfunc, STYPE = numeric, INITCOND = '0')"
        )
        w.simple("CREATE TABLE ledger (id int PRIMARY KEY, amt numeric)")
        # One partition (no PARTITION BY) -- the whole table is one
        # ordered run, which is exactly the shape that makes the
        # WindowFunc::User per-row full-frame rebuild expensive: a
        # single partition of n rows, not many small ones.
        chunk = 500
        for base in range(0, rows, chunk):
            n = min(chunk, rows - base)
            vals = ",".join(
                f"({base+i},{(base+i) % 97}.{(base+i) % 100:02d})"
                for i in range(n)
            )
            w.simple(f"INSERT INTO ledger VALUES {vals}")

        # Cumulative running total -- the default frame (RANGE
        # UNBOUNDED PRECEDING AND CURRENT ROW), the standard shape for
        # a running balance/score. Each of the n output rows invokes
        # the WindowFunc::User arm once.
        q = "SELECT id, run_total(amt) OVER (ORDER BY id) FROM ledger"
        for _ in range(queries):
            w.simple(q)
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
    ap.add_argument("--rows", type=int, default=200,
                     help="rows in ledger / partition size (default 200)")
    ap.add_argument("--queries", type=int, default=3,
                     help="rounds of the running-total window query (default 3)")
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
            # dhat's JSON format (dhatFileVersion 2): sum total bytes
            # (tb) and total allocation count (tbk) across all program
            # points (pps) for the whole-run totals BASELINE.md records.
            d = json.loads(r["raw"])
            tb = sum(p.get("tb", 0) for p in d["pps"])
            tbk = sum(p.get("tbk", 0) for p in d["pps"])
            print(f"rows={n} queries={args.queries} "
                  f"total_bytes={tb} total_allocations={tbk}")


if __name__ == "__main__":
    main()

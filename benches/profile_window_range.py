#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for RANGE-offset window
frames (v2.51 WINDOW REMAINDER, src/exec/window.rs
`range_offset_frame`), never profiled since it landed.

Realistic shape: a time-series table (sensor readings ordered by
`ts`), queried with a trailing-window aggregate --
`sum(val) OVER (ORDER BY ts RANGE BETWEEN 300 PRECEDING AND CURRENT ROW)`
-- the textbook RANGE-offset use case (a moving sum/average over a
numeric or time ordering column). `resolve_frame` calls
`range_offset_frame` once per output row, and that function scans
`idxs` from position 0 on every call to find the frame head/tail --
an O(n) rescan per row, so a single partition of n rows costs O(n^2)
total. `--sizes` runs several partition sizes in one go so the Ir
growth curve (quadratic vs. linear) is visible directly from
instruction counts, per Bolt's asymptotic-argument evidence rule.

Usage:
    cargo build
    python3 benches/profile_window_range.py --tool callgrind --rows 2000
    python3 benches/profile_window_range.py --tool dhat --rows 2000

    # several partition sizes in one go, printing just the Ir totals:
    python3 benches/profile_window_range.py --tool callgrind --sizes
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


def run_one(tool, rows, queries, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgwinrange_")
    log_dir = tempfile.mkdtemp(prefix="rgwinrange_log_")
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
        w.simple("CREATE TABLE sensor_t (id int PRIMARY KEY, ts int, val int)")
        # One partition (no PARTITION BY) -- the whole table is one
        # ordered run, which is exactly the shape that makes
        # range_offset_frame's per-row O(n) rescan expensive: a single
        # partition of n rows, not many small ones.
        chunk = 500
        for base in range(0, rows, chunk):
            n = min(chunk, rows - base)
            vals = ",".join(
                f"({base+i},{base+i},{(base+i) * 7 % 1000})"
                for i in range(n)
            )
            w.simple(f"INSERT INTO sensor_t VALUES {vals}")

        # A trailing moving-sum over a RANGE-offset frame -- the
        # standard "moving average/sum over a numeric or time axis"
        # window query. Each of the n output rows calls
        # range_offset_frame once.
        q = (
            "SELECT id, sum(val) OVER ("
            "ORDER BY ts RANGE BETWEEN 300 PRECEDING AND CURRENT ROW"
            ") FROM sensor_t"
        )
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
    ap.add_argument("--rows", type=int, default=2000,
                     help="rows in sensor_t / partition size (default 2000)")
    ap.add_argument("--queries", type=int, default=10,
                     help="rounds of the RANGE-offset window query (default 10)")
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

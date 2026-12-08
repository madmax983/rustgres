#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for v2.58's geometry operators
(src/exec/geometry.rs, never profiled since v2.58 added ~2000 lines of
box/circle/lseg/path/line code).

Realistic shape: PG's own `fast_emp4000`-style spatial filter --
`SELECT ... FROM t WHERE bbox && <box literal>` -- a bounding-box
overlap test against a fixed query rectangle, run over a table of
distinct boxes (PG's create_am.sql/create_index.sql regression tests
run exactly this query shape over a 4000-row table). Every row's
`bbox` is real, distinct data (not a repeated constant), so this is
genuine per-row scan work, not a parse-cache-friendly workload.

Every row funnels through eval_expr(Expr::JsonOp) ->
geometry::eval_geo_containment("&&", ...) -> parse_box(text) on BOTH
operands. The right operand is the same literal box text on every
row (the query rectangle never changes across the scan), so it is
reparsed from scratch, every row, for a value that is identical every
time.

This harness isolates the geometry overlap cost two ways:
  * `--op geo` vs `--op plain`: `WHERE bbox && '(…)'::box` vs
    `WHERE id > -1` (same row count, same table, no geometry touched)
    -- diffing the two isolates eval_geo_containment/parse_box cost
    from generic per-row scan/WAL-free SELECT overhead.
  * `--sizes` scans the row-count axis to show the scaling shape.

Usage:
    cargo build
    python3 benches/profile_geo_scan.py --tool callgrind --rows 2000
    python3 benches/profile_geo_scan.py --tool callgrind --rows 2000 --op plain
    python3 benches/profile_geo_scan.py --tool dhat --rows 2000

    # scan the row-count axis, printing Ir:
    python3 benches/profile_geo_scan.py --tool callgrind --sizes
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
DEFAULT_ROW_SIZES = [1000, 2000, 4000]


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


def box_for(i):
    """A distinct box per row: a 10x10 box tiled across a grid, so
    roughly a fixed fraction overlaps the fixed query rectangle below
    (real, varied data -- not a repeated constant)."""
    x = (i % 200) * 10
    y = (i // 200) * 10
    return f"(({x},{y}),({x + 10},{y + 10}))"


QUERY_BOX = "(500,500),(560,560)"  # fixed query rectangle, same every row


def run_one(tool, rows, op, chunk=200, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rggeo_")
    log_dir = tempfile.mkdtemp(prefix="rggeo_log_")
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
        w.simple("CREATE TABLE t (id int, bbox box)")
        for start in range(0, rows, chunk):
            end = min(start + chunk, rows)
            vals = ",".join(f"({i},'{box_for(i)}')" for i in range(start, end))
            w.simple(f"INSERT INTO t VALUES {vals}")

        # Measured statement: one full-table scan+filter.
        if op == "geo":
            w.simple(f"SELECT id FROM t WHERE bbox && '{QUERY_BOX}'::box")
        else:
            w.simple("SELECT id FROM t WHERE id > -1")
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
                     help="rows in t, each with a distinct box (default 2000)")
    ap.add_argument("--op", choices=["geo", "plain"], default="geo",
                     help="geo = WHERE bbox && box_literal; "
                          "plain = WHERE id > -1 (baseline, same row count, no geo touch)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --rows at {DEFAULT_ROW_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    if args.sizes:
        for n in DEFAULT_ROW_SIZES:
            r = run_one(args.tool, n, args.op)
            if args.tool == "callgrind":
                print(f"rows={n} op={args.op} Ir={r.get('Ir')}")
        return

    r = run_one(args.tool, args.rows, args.op, keep_log=args.keep_log)
    if args.tool == "callgrind":
        print(f"rows={args.rows} op={args.op} Ir={r.get('Ir')}")
    else:
        lines = [ln for ln in r["raw"].splitlines()
                 if "total:" in ln or "At t-end" in ln or "guest_insns" in ln]
        print(f"rows={args.rows} op={args.op}")
        for ln in lines[:6]:
            print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

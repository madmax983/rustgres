#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for the v2.58 GEOMETRY FAMILY
code path (`src/exec/geometry.rs`, lseg/line/path types and their
operators) -- 2,004 lines added in v2.58, never profiled since.

Geometric values have no dedicated `Value` variant (unlike `Numeric`):
every geo operator (`eval_geo_user_op`, `eval_geo_cmp`, `eval_geo_prefix`,
`eval_geo_arith`) re-parses both operands from their stored `Text`
representation on every call via `parse_lseg`/`parse_line`/etc. This
driver measures whether that per-call reparse is actually a cost worth
paying attention to on a realistic workload, or just inherent shape.

Realistic workload: a table with `lseg` and `line` columns (the two
brand-new v2.58 types -- `point`/`box`/`circle`/`polygon` predate v2.58),
`--rows` rows, queried with the two query shapes real geometry use
actually takes:

  - nearest-neighbor: `ORDER BY seg <-> :ref LIMIT 20` (the `<->`
    distance operator, in `eval_geo_user_op`, driving a sort)
  - containment/comparison scan: `WHERE seg ?-| :ref` (perpendicularity,
    `eval_geo_user_op`) combined with an `ln = :refline` equality check
    (`eval_geo_cmp`)

both run `--queries` times over the same static data.

Usage:
    cargo build
    python3 benches/profile_geometry.py --tool callgrind --rows 2000 --queries 50
    python3 benches/profile_geometry.py --tool callgrind --sizes
    python3 benches/profile_geometry.py --tool dhat --rows 2000 --queries 50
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


def run_one(tool, rows, queries, keep_log=None):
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
        w.simple("CREATE TABLE bench_geo(id int, seg lseg, ln line)")
        batch = 500
        i = 0
        while i < rows:
            n = min(batch, rows - i)
            values = []
            for j in range(i, i + n):
                x1, y1 = (j % 97), (j % 53)
                x2, y2 = x1 + 1 + (j % 7), y1 + 1 + (j % 5)
                # line through two distinct points, varied per row
                lx1, ly1 = (j % 41), (j % 31)
                lx2, ly2 = lx1 + 2 + (j % 3), ly1 + (j % 11)
                values.append(
                    f"({j}, '[({x1},{y1}),({x2},{y2})]', "
                    f"'(({lx1},{ly1}),({lx2},{ly2}))')"
                )
            w.simple(f"INSERT INTO bench_geo (id, seg, ln) VALUES {','.join(values)}")
            i += n

        for _ in range(queries):
            w.simple(
                "SELECT id FROM bench_geo ORDER BY seg <-> '[(0,0),(1,1)]'::lseg LIMIT 20"
            )
            w.simple(
                "SELECT count(*) FROM bench_geo WHERE seg ?-| '[(0,0),(0,5)]'::lseg "
                "AND ln = '((0,0),(2,0))'::line"
            )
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
                     help="number of rows in bench_geo (default 2000)")
    ap.add_argument("--queries", type=int, default=50,
                     help="number of repeated query-pair iterations (default 50)")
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

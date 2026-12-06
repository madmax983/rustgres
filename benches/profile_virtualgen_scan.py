#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for the v2.56 VIRTUAL
generated-column read-path recompute funnel in `src/exec/join.rs`
(`build_source`'s "every base-table access path funnels into `rows`
here" step, just above the `compute_virtual_generated_columns` call).

That funnel runs on *every* base-table scan reached through
`build_source` -- plain `SELECT * FROM t`, no generated columns
required. Before checking whether the table has any VIRTUAL generated
column (`t.gen_cols.iter().any(...)`), it does:

    let t = q.eng.db.find_table(name, q.snap, &q.all_xids, q.session).cloned();

`.cloned()` deep-clones the *entire* `Table` -- including
`rows: Vec<RowVersion>`, the table's full row storage -- to check one
boolean and (if true) build a `TableMeta` (which only needs the small
per-column metadata fields, not `rows` at all). For a table with no
VIRTUAL generated column (the overwhelming common case: generated
columns are rare, and most that exist are STORED, not VIRTUAL), the
clone's only product -- the boolean -- is false, and the entire cloned
`Table`, rows included, is dropped having done nothing.

`--variant plain` (default): an ordinary table, no generated columns
at all -- isolates the wasted whole-table clone's own cost, since
`t.gen_cols.iter().any(...)` is always false here.
`--variant virtual`: identical schema plus one
`GENERATED ALWAYS AS (...) VIRTUAL` column -- confirms the fix still
recomputes virtual columns correctly and shows the funnel's cost when
the boolean is actually true.

Realistic workload: a table with a representative column mix (int PK,
text, numeric amount) and `--rows` rows, queried with `--queries`
repeated `SELECT * FROM bench_virtualgen` statements -- the single
most common query shape in any program using this engine.

Usage:
    cargo build
    python3 benches/profile_virtualgen_scan.py --tool callgrind --rows 5000 --queries 200
    python3 benches/profile_virtualgen_scan.py --tool callgrind --rows 5000 --queries 200 \
        --variant virtual
    python3 benches/profile_virtualgen_scan.py --tool dhat --rows 5000 --queries 200

    # several row counts in one go, printing just the Ir totals:
    python3 benches/profile_virtualgen_scan.py --tool callgrind --sizes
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
DEFAULT_SIZES = [1000, 2500, 5000]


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


def run_one(tool, rows, queries, keep_log=None, variant="plain"):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgvgen_")
    log_dir = tempfile.mkdtemp(prefix="rgvgen_log_")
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
        if variant == "virtual":
            w.simple(
                "CREATE TABLE bench_virtualgen(a int, b text, amount numeric, "
                "c bigint GENERATED ALWAYS AS (a * 2) VIRTUAL)"
            )
        else:
            w.simple("CREATE TABLE bench_virtualgen(a int, b text, amount numeric)")
        batch = 500
        i = 0
        while i < rows:
            n = min(batch, rows - i)
            values = ", ".join(
                f"({i + j}, 'k{i + j}', {(i + j) * 1.5})" for j in range(n)
            )
            w.simple(f"INSERT INTO bench_virtualgen (a, b, amount) VALUES {values}")
            i += n

        for _ in range(queries):
            w.simple("SELECT * FROM bench_virtualgen")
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
    ap.add_argument("--rows", type=int, default=2500,
                     help="number of rows in bench_virtualgen (default 2500)")
    ap.add_argument("--queries", type=int, default=200,
                     help="number of repeated SELECT * FROM bench_virtualgen (default 200)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --rows at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    ap.add_argument("--variant", choices=["plain", "virtual"], default="plain",
                     help="'plain' has no generated columns at all (the v2.56 waste "
                          "this harness targets); 'virtual' adds one VIRTUAL generated "
                          "column (default 'plain')")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.rows]
    for n in sizes:
        r = run_one(args.tool, n, args.queries,
                    keep_log=args.keep_log if not args.sizes else None,
                    variant=args.variant)
        if args.tool == "callgrind":
            print(f"rows={n} queries={args.queries} variant={args.variant} Ir={r.get('Ir')}")
        else:
            lines = [ln for ln in r["raw"].splitlines()
                     if "total:" in ln or "At t-end" in ln or "guest_insns" in ln]
            print(f"rows={n} queries={args.queries} variant={args.variant}")
            for ln in lines[:6]:
                print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

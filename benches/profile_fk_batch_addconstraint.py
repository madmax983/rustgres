#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for the pg_restore "constraints
section" shape: a schema with many already-loaded child tables, each
getting its own `ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY`
statement in one batch after the data load (pg_dump/pg_restore splits
a schema into "create tables" + "load data" + "add constraints"
passes specifically so FKs can be added once, in bulk, after bulk
load -- see pg_dump's --disable-triggers / post-data section; any
tool that restores or migrates a multi-table schema with FKs runs
this exact shape).

This exercises `exec_alter_stmt`'s v2.67 pg_locks bookkeeping
(`record_alter_locks`, `src/exec/locks.rs`), which has never been
profiled by a prior Bolt harness. Each ADD CONSTRAINT statement with
an enforced FK calls `pk_index_oid` twice (once for the referenced
table, once for the table being altered); `pk_index_oid` rebuilds
`visible_index_defs` (a clone of every visible index's `IndexDef`
across the WHOLE database) and `index_oid_map_from` from scratch on
every call. With N child tables, each carrying its own PK index, the
visible-index count grows with N, so N statements each paying an
O(N) rebuild is O(N^2) -- on top of the O(child_rows) per-statement
FK row-validation scan that `profile_fk_addconstraint.py` already
measures.

`--tables` (N) sizes how many child tables (and FK-ADD statements) run
in the batch; each child table gets a fixed, small `--child-rows` (R)
row count so the row-validation scan stays ~constant per statement
while the catalog-wide bookkeeping cost (if any) should grow with N.

Usage:
    cargo build
    python3 benches/profile_fk_batch_addconstraint.py --tool callgrind --tables 200
    python3 benches/profile_fk_batch_addconstraint.py --tool dhat --tables 200

    # a few sizes in one go, to see whether Ir scales linearly or worse:
    python3 benches/profile_fk_batch_addconstraint.py --tool callgrind --sizes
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
DEFAULT_SIZES = [100, 200, 400]
CHILD_ROWS = 20
PARENT_ROWS = 2000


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


def run_one(tool, n_tables, child_rows, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgfkbatchprof_")
    log_dir = tempfile.mkdtemp(prefix="rgfkbatchprof_log_")
    log = os.path.join(log_dir, f"{tool}-summary.out")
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
        w.simple("CREATE TABLE bench_fk_parent(id INT PRIMARY KEY, name TEXT)")
        w.simple(
            f"INSERT INTO bench_fk_parent SELECT g, 'name' || g "
            f"FROM generate_series(1, {PARENT_ROWS}) g"
        )
        # N child tables, each with its own PK index (so the
        # visible-index count scales with N) and a fixed, small row
        # count, created and loaded WITHOUT the FK -- the "data
        # already exists, constraints land in a later pass" shape.
        for i in range(n_tables):
            w.simple(f"CREATE TABLE bench_fk_child_{i}(id INT PRIMARY KEY, parent_id INT, val TEXT)")
            w.simple(
                f"INSERT INTO bench_fk_child_{i} SELECT g, ((g - 1) % {PARENT_ROWS}) + 1, "
                f"'val' || g FROM generate_series(1, {child_rows}) g"
            )
        # The statements under measurement: one ADD CONSTRAINT per
        # child table, in one batch -- exactly what a restore's
        # constraints pass issues.
        for i in range(n_tables):
            w.simple(
                f"ALTER TABLE bench_fk_child_{i} ADD CONSTRAINT bench_fk_{i} "
                f"FOREIGN KEY (parent_id) REFERENCES bench_fk_parent(id)"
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
        with open(log) as f:
            result["raw"] = f.read()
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
    ap.add_argument("--tables", type=int, default=200,
                     help=f"number of child tables / FK-ADD statements in the batch "
                          f"(default 200)")
    ap.add_argument("--child-rows", type=int, default=CHILD_ROWS,
                     help=f"rows in each child table (default {CHILD_ROWS})")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --tables at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.tables]
    for n in sizes:
        r = run_one(args.tool, n, args.child_rows,
                    keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"tables={n} child_rows={args.child_rows} Ir={r.get('Ir')}")
        else:
            lines = [ln for ln in r["raw"].splitlines()
                     if "Total:" in ln or "At t-end" in ln or "At t-gmax" in ln]
            print(f"tables={n} child_rows={args.child_rows}")
            for ln in lines[:6]:
                print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

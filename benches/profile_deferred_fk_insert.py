#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for a bulk INSERT into a child
table whose FOREIGN KEY is `DEFERRABLE INITIALLY DEFERRED` --
`src/exec/deferred.rs`'s `flush_deferred_fk` / `fire_child` path.
Never profiled before.

Realistic shape: `DEFERRABLE INITIALLY DEFERRED` FKs are PG's
documented way to bulk-load data where parent/child insert order can't
be guaranteed up front (a common ETL/data-migration pattern -- load a
batch of child rows in one transaction, let the FK checks run once at
COMMIT instead of failing mid-load on not-yet-inserted parents). Each
child row queues one `PendingFk::Child` entry
(`exec::constraint::check_fk_child_row_pv` -> `queue_child_fk`); the
implicit COMMIT at the end of the statement then calls
`flush_deferred_fk`, which fires every queued entry individually
through `fire_child`.

This driver builds a `--rows`-row parent table, then runs one
multi-row

    INSERT INTO bench_dfk_child
    SELECT g, g, 'val' || g FROM generate_series(1, --rows) g

against a child table whose FK is `DEFERRABLE INITIALLY DEFERRED`, so
every one of `--rows` inserted rows queues a deferred check and all of
them fire at the single implicit COMMIT.

Usage:
    cargo build
    python3 benches/profile_deferred_fk_insert.py --tool callgrind --rows 1000
    python3 benches/profile_deferred_fk_insert.py --tool dhat --rows 1000

    # several row counts in one go, printing just the Ir totals (shows
    # the curve -- quadratic if each queued check's cost scales with
    # table size):
    python3 benches/profile_deferred_fk_insert.py --tool callgrind --sizes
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
DEFAULT_SIZES = [250, 500, 1000]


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


def run_one(tool, rows, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgdfkprof_")
    log_dir = tempfile.mkdtemp(prefix="rgdfkprof_log_")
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
        w.simple("CREATE TABLE bench_dfk_parent (id int PRIMARY KEY)")
        w.simple(
            f"INSERT INTO bench_dfk_parent SELECT g FROM generate_series(1, {rows}) g"
        )
        w.simple(
            "CREATE TABLE bench_dfk_child (id int PRIMARY KEY, "
            "parent_id int REFERENCES bench_dfk_parent(id) "
            "DEFERRABLE INITIALLY DEFERRED, val text)"
        )

        # The one statement under measurement: a single multi-row
        # INSERT of `rows` rows, each with a valid parent_id. Every
        # row's FK check is deferred (queued); the implicit COMMIT at
        # the end of this statement fires all `rows` queued checks.
        msgs = w.simple(
            f"INSERT INTO bench_dfk_child SELECT g, g, 'val' || g "
            f"FROM generate_series(1, {rows}) g"
        )
        for t, p in msgs:
            if t == b"E":
                raise RuntimeError(p)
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
    ap.add_argument("--rows", type=int, default=500,
                     help="rows in the parent table AND in the single "
                          "multi-row child INSERT (default 500)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --rows at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.rows]
    for n in sizes:
        r = run_one(args.tool, n,
                    keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"rows={n} Ir={r.get('Ir')}")
        else:
            d = json.loads(r["raw"])
            tb = sum(p.get("tb", 0) for p in d["pps"])
            tbk = sum(p.get("tbk", 0) for p in d["pps"])
            print(f"rows={n} total_bytes={tb} total_allocations={tbk}")


if __name__ == "__main__":
    main()

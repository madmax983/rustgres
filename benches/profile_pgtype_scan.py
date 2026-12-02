#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for `SELECT * FROM pg_type`
(src/exec/catalog.rs's `pg_type_scan`), v2.54's new per-relation
rowtype/array-type rows -- never profiled before this harness.

Realistic shape: a database with a schema of N ordinary tables (the
kind any migrated/multi-tenant app accumulates), hit by the catalog
introspection every ORM/driver runs -- psycopg2, SQLAlchemy, JDBC and
`psql \\d` all query `pg_type` at connect time and after DDL changes
to refresh their type-OID cache. `--rounds` repeats the same
`SELECT * FROM pg_type` against the static schema (the catalog does
not mutate between selects), giving a clean multiplier on top of the
one-shot per-schema cost, the same trick `profile_analyze.py` and
`profile_catalog_scan.py` use.

`pg_type_scan` emits a rowtype + array-type row for every table and
an array-type row for every user type (v2.54), and resolves each
array type's collision-free name via `array_type_name`, which builds
a fresh `HashSet` over *all* type and table names on every single
call (src/exec/catalog.rs). That makes one `pg_type_scan` call
O((T+N)^2) in the number of types+tables N, not O(N) -- this harness
demonstrates the curve.

Usage:
    cargo build
    python3 benches/profile_pgtype_scan.py --tool callgrind --tables 200 --rounds 20
    python3 benches/profile_pgtype_scan.py --tool dhat --tables 200 --rounds 20

    # several table counts in one go, printing just the Ir totals:
    python3 benches/profile_pgtype_scan.py --tool callgrind --sizes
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


def run_one(tool, tables, rounds, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgpgtype_")
    log_dir = tempfile.mkdtemp(prefix="rgpgtype_log_")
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
        for i in range(tables):
            w.simple(f"CREATE TABLE t_pgtype_{i}(id int, name text, amount numeric)")

        # Fixed-iteration SELECT rounds -- the connect-time/ORM
        # type-cache-refresh pattern. The schema never changes, so
        # each round is exact replicated work.
        for _ in range(rounds):
            w.simple("SELECT * FROM pg_type")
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
    ap.add_argument("--tables", type=int, default=200,
                     help="tables in the schema (default 200)")
    ap.add_argument("--rounds", type=int, default=20,
                     help="repeated SELECT * FROM pg_type statements (default 20)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --tables at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.tables]
    for n in sizes:
        r = run_one(args.tool, n, args.rounds,
                     keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"tables={n} rounds={args.rounds} Ir={r.get('Ir')}")
        else:
            lines = [ln for ln in r["raw"].splitlines()
                     if "total:" in ln or "At t-end" in ln or "guest_insns" in ln]
            print(f"tables={n} rounds={args.rounds}")
            for ln in lines[:6]:
                print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

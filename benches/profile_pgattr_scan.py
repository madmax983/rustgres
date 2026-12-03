#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for `SELECT * FROM pg_attribute`
(src/exec/catalog.rs's `pg_attribute_scan`) against an inheritance
hierarchy -- never profiled before this harness.

Realistic shape: a schema-reflection / migration-tool query
(`SELECT * FROM pg_attribute`, same connect-time/ORM-refresh pattern
`profile_pgtype_scan.py` and `profile_catalog_scan.py` use) against a
table family built the way multi-tenant/partitioned-by-convention
apps commonly use plain `INHERITS` -- one wide parent table (lots of
shared columns) with several child tables that each add a few of
their own. `--rounds` repeats the identical `SELECT * FROM
pg_attribute` against the static schema, the same replicated-work
trick the sibling catalog harnesses use.

`pg_attribute_scan` calls `locality::att_inhcount` once per attribute
row to derive PG19's `attinhcount`. `att_inhcount` resolves the
table's direct parents and, for each parent, calls
`Table::column_index`, which linearly scans the *parent's* full
column vector (`self.columns.iter().position(...)`) looking for the
child column's name by string compare. That scan is redone from
scratch for every child column (and every child table), even though
the parent's column list does not change across that whole
`pg_attribute_scan` call -- so growing the parent's column count `C`
makes the per-child cost grow like `C^2` (sum of a full-ish parent
scan per child column), not `C`. This harness sweeps the parent's
column count to show the curve, holding the child count fixed.

Usage:
    cargo build
    python3 benches/profile_pgattr_scan.py --tool callgrind --parent-cols 100 --children 20 --rounds 10
    python3 benches/profile_pgattr_scan.py --tool dhat --parent-cols 100 --children 20 --rounds 10

    # several parent-column counts in one go, printing just the Ir totals:
    python3 benches/profile_pgattr_scan.py --tool callgrind --sizes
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
DEFAULT_SIZES = [50, 100, 200]
DEFAULT_CHILDREN = 20
DEFAULT_EXTRA_COLS = 3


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


def run_one(tool, parent_cols, children, extra_cols, rounds, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgpgattr_")
    log_dir = tempfile.mkdtemp(prefix="rgpgattr_log_")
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
        parent_col_defs = ", ".join(f"c{i} int" for i in range(parent_cols))
        w.simple(f"CREATE TABLE pg_attr_parent({parent_col_defs})")
        for i in range(children):
            extra_defs = ", ".join(f"extra{j} int" for j in range(extra_cols))
            sep = ", " if extra_defs else ""
            w.simple(
                f"CREATE TABLE pg_attr_child_{i}({extra_defs}{sep}dummy_{i} int) "
                f"INHERITS (pg_attr_parent)"
            )

        # Fixed-iteration SELECT rounds -- the connect-time/ORM
        # type-cache-refresh pattern. The schema never changes, so
        # each round is exact replicated work.
        for _ in range(rounds):
            w.simple("SELECT * FROM pg_attribute")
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
    ap.add_argument("--parent-cols", type=int, default=100,
                     help="columns on the shared parent table (default 100)")
    ap.add_argument("--children", type=int, default=DEFAULT_CHILDREN,
                     help=f"child tables INHERITing the parent (default {DEFAULT_CHILDREN})")
    ap.add_argument("--extra-cols", type=int, default=DEFAULT_EXTRA_COLS,
                     help=f"extra local columns per child (default {DEFAULT_EXTRA_COLS})")
    ap.add_argument("--rounds", type=int, default=10,
                     help="repeated SELECT * FROM pg_attribute statements (default 10)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --parent-cols at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.parent_cols]
    for n in sizes:
        r = run_one(args.tool, n, args.children, args.extra_cols, args.rounds,
                     keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"parent_cols={n} children={args.children} rounds={args.rounds} Ir={r.get('Ir')}")
        else:
            lines = [ln for ln in r["raw"].splitlines()
                     if "total:" in ln or "At t-end" in ln or "guest_insns" in ln]
            print(f"parent_cols={n} children={args.children} rounds={args.rounds}")
            for ln in lines[:6]:
                print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

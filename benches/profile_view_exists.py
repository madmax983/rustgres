#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for a correlated `EXISTS` subquery
evaluated *inside a view's own body* -- the "reporting view with a
row-level filter" shape (a view definition that itself says "only rows
that have a matching child row", not a filter applied on top of a plain
view):

    CREATE VIEW customers_v AS
        SELECT c.id, c.name FROM customers c
        WHERE EXISTS (SELECT 1 FROM orders o
                      WHERE o.customer_id = c.id AND o.status = 'open')
    SELECT * FROM customers_v

A `CREATE VIEW` with no `WITH (security_invoker)` clause is
`security_invoker = false` by default (PG19 definer rights): `join.rs`'s
view-expansion arm sets `q.priv_role_override = Some(view.owner.clone())`
for the whole view-body evaluation (`run_select(q, &select, outer)` over
the view's own parsed query) -- which is exactly where this EXISTS's WHERE
clause runs, once per `customers` row. Every correlated-subquery
evaluation inside that scope (`eval_expr`'s `Exists`/`ScalarSub`/`In`/
quantified-comparison arms, src/exec/eval.rs) builds a fresh `Q` for the
subquery and does `priv_role_override: q.priv_role_override.clone()` --
an `Option<String>` clone, carrying a heap allocation whenever the
override is `Some`, which it is for the whole body of any ordinary
(non-security_invoker, the default) view. A WHERE EXISTS/IN/scalar
subquery written directly in a view definition therefore pays that clone
once per row of the view's underlying table, every time the view is
queried.

Each size scales the number of *customers* (one view row, one EXISTS
eval, each); the orders table is fixed (`--total-orders`) so only the
per-row overhead this harness targets grows with size. The same
statement runs `--rounds` times inside one profiled process so
per-statement cost dominates one-time server startup. Driven through
the real public entry point (`src/server.rs`'s simple-query path).

Usage:
    cargo build
    python3 benches/profile_view_exists.py --tool callgrind --sizes --rounds 5
    python3 benches/profile_view_exists.py --tool callgrind --customers 800 --rounds 5 \
        --keep-log /tmp/cg.out
    python3 benches/profile_view_exists.py --tool dhat --customers 800 --rounds 5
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
DEFAULT_SIZES = [200, 400, 800, 1600]
TOTAL_ORDERS = 600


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


def run_one(tool, customers, total_orders, rounds, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgviewexistsprof_")
    log_dir = tempfile.mkdtemp(prefix="rgviewexistsprof_log_")
    log = os.path.join(log_dir, f"{tool}-vglog.out")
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
        w.simple("CREATE TABLE customers(id SERIAL PRIMARY KEY, name TEXT)")
        w.simple(
            "INSERT INTO customers(name) "
            f"SELECT 'cust' || g FROM generate_series(1, {customers}) g"
        )
        w.simple(
            "CREATE TABLE orders(id SERIAL PRIMARY KEY, customer_id INT, status TEXT)"
        )
        # Fixed-size orders table (independent of `customers`) so the
        # inherent per-EXISTS scan cost stays constant as the outer row
        # count grows.
        w.simple(
            "INSERT INTO orders(customer_id, status) "
            "SELECT ((g - 1) % "
            f"{customers}) + 1, "
            "CASE WHEN g % 5 = 0 THEN 'open' ELSE 'closed' END "
            f"FROM generate_series(1, {total_orders}) g"
        )
        # Default CREATE VIEW: security_invoker = false (definer
        # rights) -- this is the part that matters for the workload.
        # The EXISTS lives in the VIEW's own WHERE, not a filter
        # layered on top, so it runs inside the priv_role_override
        # scope join.rs installs while expanding the view body.
        w.simple(
            "CREATE VIEW customers_v AS "
            "SELECT c.id, c.name FROM customers c WHERE EXISTS "
            "(SELECT 1 FROM orders o WHERE o.customer_id = c.id "
            "AND o.status = 'open')"
        )

        query = "SELECT * FROM customers_v"
        for _ in range(rounds):
            w.simple(query)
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
    ap.add_argument("--customers", type=int, default=400,
                     help="number of outer (view) rows, one EXISTS eval "
                          "each (default 400)")
    ap.add_argument("--total-orders", type=int, default=TOTAL_ORDERS,
                     help="fixed size of the inner table, independent of "
                          "--customers (default 600)")
    ap.add_argument("--rounds", type=int, default=5,
                     help="times the SELECT runs inside the one profiled "
                          "process (default 5)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --customers at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.customers]
    single = not args.sizes
    for n in sizes:
        r = run_one(args.tool, n, args.total_orders, args.rounds,
                    keep_log=args.keep_log if single else None)
        if args.tool == "callgrind":
            print(f"customers={n} rounds={args.rounds} Ir={r.get('Ir')}")
        else:
            lines = [ln for ln in r["raw"].splitlines()
                     if "Total:" in ln or "At t-end" in ln or "guest_insns" in ln]
            print(f"customers={n} rounds={args.rounds}")
            for ln in lines[:6]:
                print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

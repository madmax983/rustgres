#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for a LATERAL "top-N per group"
query -- the standard shape for "most recent order per customer",
"latest login per user", "top 3 scores per player" reporting/dashboard
queries that `JOIN LATERAL (... ORDER BY ... LIMIT n)` exists to serve:

    SELECT c.id, o.id, o.amount
    FROM customers c
    JOIN LATERAL (
        SELECT id, amount FROM orders o
        WHERE o.customer_id = c.id
        ORDER BY o.amount DESC LIMIT 3
    ) o ON true

Each outer (customer) row evaluates the lateral subquery once
(`eval_lateral_right` / `LateralRight::Derived` in src/exec/join.rs),
which builds a fresh executor context (`Q`) per left row to thread the
left row's scope into `run_select`. Driven through the real public
entry point (`src/server.rs`'s simple-query path -> `run_select` ->
`eval_lateral_join`), not a microbenchmark of any single function.

Each layer size scales the number of *customers* (one LATERAL
evaluation per customer row); the orders table is a fixed size
(`--total-orders`, independent of `--customers`) so the inherent
per-evaluation scan+sort cost stays constant and the curve isolates
the per-row overhead around that scan. The same statement runs
`--rounds` times inside one profiled process so per-statement cost
dominates one-time server startup.

Usage:
    cargo build
    python3 benches/profile_lateral_topn.py --tool callgrind --sizes --rounds 5
    python3 benches/profile_lateral_topn.py --tool callgrind --customers 800 --rounds 5 \
        --keep-log /tmp/cg.out
    python3 benches/profile_lateral_topn.py --tool dhat --customers 400 --rounds 3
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
DEFAULT_SIZES = [50, 100, 200, 400]
TOTAL_ORDERS = 400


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
    data_dir = tempfile.mkdtemp(prefix="rglatprof_")
    log_dir = tempfile.mkdtemp(prefix="rglatprof_log_")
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
            "CREATE TABLE orders(id SERIAL PRIMARY KEY, customer_id INT, amount INT)"
        )
        # Fixed-size orders table (independent of `customers`), round-robin
        # over customers, with a varying amount so ORDER BY ... LIMIT in
        # the lateral body actually discriminates instead of being a
        # no-op sort.
        w.simple(
            "INSERT INTO orders(customer_id, amount) "
            "SELECT ((g - 1) % "
            f"{customers}) + 1, (g * 37) % 1000 "
            f"FROM generate_series(1, {total_orders}) g"
        )

        query = (
            "SELECT c.id, o.id, o.amount FROM customers c "
            "JOIN LATERAL (SELECT id, amount FROM orders o "
            "WHERE o.customer_id = c.id "
            "ORDER BY o.amount DESC LIMIT 3) o ON true"
        )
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
    ap.add_argument("--customers", type=int, default=200,
                     help="number of outer rows (one LATERAL eval each; default 200)")
    ap.add_argument("--total-orders", type=int, default=TOTAL_ORDERS,
                     help="fixed size of the inner table, independent of "
                          "--customers (default 400)")
    ap.add_argument("--rounds", type=int, default=3,
                     help="times the SELECT runs inside the one profiled "
                          "process (default 3)")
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
            d = json.loads(r["raw"])
            total_bytes = sum(p["tb"] for p in d["pps"])
            total_blocks = sum(p["tbk"] for p in d["pps"])
            print(f"customers={n} rounds={args.rounds} "
                  f"total_bytes={total_bytes} total_blocks={total_blocks}")


if __name__ == "__main__":
    main()

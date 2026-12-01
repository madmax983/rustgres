#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for TIMESTAMPTZ output
formatting (v2.53 TIMESTAMPTZ, src/datetime.rs), never profiled since
it landed.

Realistic shape: a table with two `timestamptz` columns (e.g.
`created_at`/`updated_at` on an orders-style table), bulk-loaded with
`--rows` rows spread across ~30 years so every row renders a distinct
instant, then `SELECT * FROM ...` over the real wire protocol with the
session `TimeZone` GUC set to a named zone with DST rules
(`America/New_York`) -- the common "server stores UTC, client/session
displays local time" deployment shape, not the trivial `UTC` no-op
path. Every cell of every row goes through `Value::to_text` ->
`format_timestamptz` (src/storage.rs:5057), so the harness is
dominated by the per-cell timestamptz-to-text cost rather than
one-time DDL/INSERT setup.

Usage:
    cargo build
    python3 benches/profile_timestamptz.py --tool callgrind --rows 2000
    python3 benches/profile_timestamptz.py --tool dhat --rows 2000

    # several sizes in one go, printing just the Ir totals:
    python3 benches/profile_timestamptz.py --tool callgrind --sizes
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
    data_dir = tempfile.mkdtemp(prefix="rgtstz_")
    log_dir = tempfile.mkdtemp(prefix="rgtstz_log_")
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
        w.simple(
            "CREATE TABLE bench_tstz (id int PRIMARY KEY, "
            "created_at timestamptz, updated_at timestamptz)"
        )
        # Deployment shape: server stores UTC, session renders in a
        # named zone with DST rules (not the trivial fixed-offset/UTC
        # no-op path) -- the common "app server in one TZ" setup.
        w.simple("SET TimeZone = 'America/New_York'")
        chunk = 500
        for base in range(0, rows, chunk):
            n = min(chunk, rows - base)
            vals = ",".join(
                # Spread across ~30 years of distinct seconds so no
                # single rendered value is trivially cached/repeated.
                f"({base + i}, "
                f"'epoch'::timestamptz + interval '1 second' * {(base + i) * 94967},"
                f"'epoch'::timestamptz + interval '1 second' * {(base + i) * 94967 + 3600})"
                for i in range(n)
            )
            w.simple(f"INSERT INTO bench_tstz VALUES {vals}")

        # The realistic read path: render every column of every row as
        # text over the wire, same as any client fetching the table.
        q = "SELECT id, created_at, updated_at FROM bench_tstz"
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
                     help="rows in bench_tstz (default 2000)")
    ap.add_argument("--queries", type=int, default=10,
                     help="rounds of the SELECT * query (default 10)")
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

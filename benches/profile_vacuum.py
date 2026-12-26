#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for VACUUM (src/storage.rs
`Engine::vacuum_table`/`vacuum_toast_chunks`) -- never profiled before
this harness.

Realistic shape: this engine's `auto_vacuum` (src/server.rs) runs
`vacuum_table` on every table touched by `DeleteRow`/`UpdateRow` at the
end of *every* committing write transaction (see the call sites at
server.rs:2086 ff. and the COMMIT/implicit-commit paths) -- not PG's
real background autovacuum, which is periodic and threshold-gated. So
the dominant real-world trigger for `vacuum_table` is not a DBA's
explicit `VACUUM` command (which, in this engine, usually finds nothing
left to do -- auto_vacuum already reaped it) but the single-row point
UPDATE: the bread-and-butter OLTP statement (`UPDATE t SET ... WHERE
id = ?`), issued through the public wire-protocol entry point. Each one
commits, and each commit rescans the *entire* table for dead versions,
independent of how many rows the UPDATE itself touched. `--updates`
point-updates (one row each, scattered by id) against a `--rows`-row
table reproduces exactly that O(updates * rows) pattern.

Usage:
    cargo build
    python3 benches/profile_vacuum.py --tool callgrind --rows 2000 --updates 300
    python3 benches/profile_vacuum.py --tool dhat --rows 2000 --updates 300

    # several row counts in one go, printing just the Ir totals:
    python3 benches/profile_vacuum.py --tool callgrind --sizes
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


CATEGORIES = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel"]


def row_values(i):
    cat = CATEGORIES[i % len(CATEGORIES)]
    name = f"item-{i}-{'x' * (i % 17)}"
    amount = f"{(i % 997) + 0.5:.2f}"
    return f"({i},'{cat}','{name}',{amount},0)"


def run_one(tool, rows, updates, chunk=500, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgvacuum_")
    log_dir = tempfile.mkdtemp(prefix="rgvacuum_log_")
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
            "CREATE TABLE bench_vacuum(id int, cat text, name text, "
            "amount numeric, touches int)"
        )
        for start in range(0, rows, chunk):
            end = min(start + chunk, rows)
            vals = ",".join(row_values(i) for i in range(start, end))
            w.simple(f"INSERT INTO bench_vacuum VALUES {vals}")

        # OLTP point-update traffic: each single-row UPDATE commits on
        # its own (autocommit), and auto_vacuum rescans the whole table
        # for dead versions at every commit -- the realistic trigger for
        # vacuum_table, not an explicit VACUUM command.
        for i in range(updates):
            rid = (i * 37) % rows
            w.simple(f"UPDATE bench_vacuum SET touches = touches + 1 WHERE id = {rid}")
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
                     help="rows in bench_vacuum (default 2000)")
    ap.add_argument("--updates", type=int, default=300,
                     help="single-row point UPDATEs, each its own commit "
                          "(default 300)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --rows at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.rows]
    for n in sizes:
        r = run_one(args.tool, n, args.updates,
                     keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"rows={n} updates={args.updates} Ir={r.get('Ir')}")
        else:
            lines = [ln for ln in r["raw"].splitlines()
                     if "total:" in ln or "At t-end" in ln or "guest_insns" in ln]
            print(f"rows={n} updates={args.updates}")
            for ln in lines[:6]:
                print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

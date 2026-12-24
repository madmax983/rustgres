#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for the tsquery `@>`/`<@`
containment operators (v2.60 TEXT-SEARCH DICTIONARY CLUSTER,
src/exec/tsearch.rs eval_ts_op's JsonOp::Contains/ContainedBy arm +
tsquery_mcontains), never profiled since they landed.

Realistic shape: a table of saved search alerts, each with a stored
`tsquery` column (PG's documented way to persist a user's saved
search terms -- "notify me when a new document matches this
query"), checked with the textbook superset/subset test:

    SELECT count(*) FROM saved_queries WHERE q <@ '<broad topic>'::tsquery;

i.e. "which of my saved alerts are already covered by this broader
topic query" -- exactly PG's documented tsq_mcontains use case. Each
row evaluates `eval_ts_op`'s containment arm once (one
`JsonOp::ContainedBy` call per row), driven through the real wire
protocol / public SQL entry point, not a microbenchmark of
`tsquery_mcontains` in isolation.

Usage:
    cargo build
    python3 benches/profile_tsquery_contains.py --tool callgrind --rows 2000 --queries 30
    python3 benches/profile_tsquery_contains.py --tool dhat --rows 2000 --queries 30

    # several row counts in one go, printing just the Ir totals:
    python3 benches/profile_tsquery_contains.py --tool callgrind --sizes
"""
import argparse
import os
import random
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

# A vocabulary of plain, distinct lexemes (post-simple-dict-lexize
# shape -- lowercase, no stemming ambiguity) so the saved queries'
# operand trees vary in both term identity and tree shape, like real
# saved search terms would.
VOCAB = [
    "fat", "rat", "cat", "sat", "mat", "hat", "bat", "pat",
    "quick", "fox", "lazy", "dog", "jump", "run", "walk", "talk",
    "red", "blue", "green", "fast", "slow", "big", "small", "loud",
]

# A broader topic tsquery sharing vocabulary with the saved queries,
# so some rows are genuinely contained (operand-subset match) and
# some are not -- not a degenerate all-true/all-false filter.
BROAD_TERMS = ["fat", "rat", "cat", "sat", "quick", "fox", "lazy", "dog"]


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


def tsquery_literal(terms):
    return " & ".join(terms)


def run_one(tool, rows, queries, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgtsq_")
    log_dir = tempfile.mkdtemp(prefix="rgtsq_log_")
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
        w.simple("CREATE TABLE saved_queries (id int PRIMARY KEY, q tsquery)")

        rng = random.Random(42)
        # Bulk load in chunks of 500 rows/statement -- a realistic bulk
        # insert, not a per-row round trip (setup cost should stay small
        # next to the repeated WHERE rounds below).
        chunk = 500
        for base in range(0, rows, chunk):
            n = min(chunk, rows - base)
            vals = []
            for i in range(n):
                nterms = 2 + (base + i) % 4  # 2..5 terms, varied tree shape
                terms = rng.sample(VOCAB, nterms)
                vals.append(f"({base + i}, '{tsquery_literal(terms)}'::tsquery)")
            w.simple(f"INSERT INTO saved_queries VALUES {','.join(vals)}")

        # Each round: one containment filter over the whole table --
        # one eval_ts_op(ContainedBy) call per row -- against a
        # different broad topic query, like repeatedly checking "which
        # saved alerts are covered by this topic" for several topics.
        broad = tsquery_literal(BROAD_TERMS)
        for qi in range(queries):
            # rotate which 6 of the 8 broad terms are used, so results
            # vary slightly across rounds without changing cardinality much
            terms = BROAD_TERMS[qi % 2:] + BROAD_TERMS[: qi % 2]
            lit = tsquery_literal(terms[:6])
            w.simple(f"SELECT count(*) FROM saved_queries WHERE q <@ '{lit}'::tsquery")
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
                     help="rows in saved_queries (default 2000)")
    ap.add_argument("--queries", type=int, default=30,
                     help="rounds of containment filter over the table (default 30)")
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

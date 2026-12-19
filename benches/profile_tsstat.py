#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for `ts_stat()` (v2.60 TEXT-SEARCH
DICTIONARY CLUSTER SRF, `src/exec/tsearch.rs` `"ts_stat"` arm +
`ts_stat_rows`), never profiled since it landed.

Realistic shape: `ts_stat()` is PG's own documented way to get
corpus-wide word-frequency statistics over a text-search index column --
the textbook example from the PG docs is exactly

    SELECT * FROM ts_stat('SELECT body_tsv FROM documents')

run by a DBA/search-feature maintainer against a real documents table to
see the vocabulary distribution (most/least common words, stopword
leakage, etc). This driver builds a `documents` table of `--rows` tsvector
values with a realistic Zipfian-ish vocabulary: each document draws most
of its lexemes from a small common pool (so most documents share most
words -- exactly how real natural-language text behaves, and exactly the
case that makes a word's entry recur across many documents) plus a
long-tail of rarer words, each with 1-3 word positions attached (plain
to_tsvector-shaped output, no weight letters).

Two call-site allocations on this path have never been measured:
  1. `"ts_stat"` arm: `vectors.push((**v).clone())` deep-clones every
     document's `TsVectorVal` (a `Vec<(String, Vec<(u16,u8)>)>`) out of
     its `Arc` just to hand it to `ts_stat_rows` by value, even though
     `ts_stat_rows` only ever reads through a shared reference.
  2. `ts_stat_rows`: `counts.entry(lexeme.clone())` clones the lexeme
     `String` on *every* entry, including the (common-word) case where
     the key is already in the map and the clone is thrown away.

Usage:
    cargo build
    python3 benches/profile_tsstat.py --tool callgrind --rows 400
    python3 benches/profile_tsstat.py --tool dhat --rows 400

    # several document counts in one go, printing just the Ir totals:
    python3 benches/profile_tsstat.py --tool callgrind --sizes
"""
import argparse
import json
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
DEFAULT_SIZES = [200, 400, 800]

COMMON_POOL = [f"cw{i:03d}" for i in range(120)]
TAIL_POOL_SIZE = 4000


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


def doc_tsvector(rng, doc_idx):
    """One realistic tsvector literal: mostly common-pool words (shared
    across documents, like real natural-language text) plus a few
    long-tail words unique-ish to this document, each with 1-3 word
    positions (plain to_tsvector shape, no weight letters)."""
    n_common = 60
    n_tail = 20
    words = rng.sample(COMMON_POOL, n_common)
    words += [f"tw{(doc_idx * 37 + i) % TAIL_POOL_SIZE:05d}" for i in range(n_tail)]
    words = sorted(set(words))
    pos = 1
    lexemes = []
    for w in words:
        k = rng.randint(1, 3)
        positions = ",".join(str(pos + j) for j in range(k))
        pos += k + 1
        lexemes.append(f"{w}:{positions}")
    return " ".join(lexemes)


def run_one(tool, rows, queries, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgtsstat_")
    log_dir = tempfile.mkdtemp(prefix="rgtsstat_log_")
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
        w.simple("CREATE TABLE bench_tsstat (id int PRIMARY KEY, a tsvector)")

        rng = random.Random(1234)
        chunk = 200
        for base in range(0, rows, chunk):
            n = min(chunk, rows - base)
            vals = ",".join(
                "({},{})".format(
                    base + i,
                    "'" + doc_tsvector(rng, base + i).replace("'", "''") + "'",
                )
                for i in range(n)
            )
            w.simple(f"INSERT INTO bench_tsstat VALUES {vals}")

        # The PG docs' own textbook ts_stat() usage: corpus-wide word
        # frequency over a text-search column.
        q = "SELECT * FROM ts_stat('SELECT a FROM bench_tsstat')"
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
    ap.add_argument("--rows", type=int, default=400,
                     help="documents in bench_tsstat (default 400)")
    ap.add_argument("--queries", type=int, default=5,
                     help="rounds of the ts_stat() query (default 5)")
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
            d = json.loads(r["raw"])
            tb = sum(p.get("tb", 0) for p in d["pps"])
            tbk = sum(p.get("tbk", 0) for p in d["pps"])
            print(f"rows={n} queries={args.queries} "
                  f"total_bytes={tb} total_allocations={tbk}")


if __name__ == "__main__":
    main()

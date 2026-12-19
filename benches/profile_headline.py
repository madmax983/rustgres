#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for `ts_headline` (v2.60,
`src/exec/ts_headline.rs`) -- added in v2.60 and never profiled since.

Realistic workload: PG's documented full-text-search idiom of
highlighting matched terms in search *results* (`docs/textsearch-controls`,
"Additional Controls" / highlighting section) -- rank the matching rows,
then call `ts_headline()` on each one to produce a snippet with matched
terms wrapped in `<b>...</b>`:

    SELECT id, ts_headline('english', body, to_tsquery('english', '...'))
    FROM bench_headline
    WHERE tsv @@ to_tsquery('english', '...')
    ORDER BY ts_rank(tsv, to_tsquery('english', '...')) DESC
    LIMIT 10

Article bodies are realistic multi-sentence text (same vocabulary shape
as profile_tsearch.py): mixed stopwords, repeated/inflected content
words, punctuation, numbers -- not single-word toys. `--queries` controls
how many times the full ranked-search-plus-highlight query runs; `--rows`
controls the indexed table size.

Usage:
    cargo build
    python3 benches/profile_headline.py --tool callgrind --rows 2000 --queries 20
    python3 benches/profile_headline.py --tool callgrind --sizes
    python3 benches/profile_headline.py --tool dhat --rows 2000 --queries 20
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
DEFAULT_SIZES = [500, 1000, 2000]

STOPWORDS = [
    "the", "a", "an", "of", "in", "on", "and", "or", "to", "for", "with",
    "is", "are", "was", "were", "it", "its", "this", "that", "by", "as",
    "at", "from", "be", "has", "have", "had",
]
CONTENT_WORDS = [
    "run", "running", "runs", "ran", "runner",
    "connect", "connected", "connecting", "connection", "connections",
    "nation", "national", "nationally", "nationalize",
    "happy", "happiness", "happily", "unhappy",
    "fish", "fishing", "fisher", "fishes",
    "database", "databases", "transaction", "transactions", "query",
    "queries", "index", "indexes", "indexing", "indexed",
    "server", "servers", "client", "clients", "network", "networks",
    "networking", "protocol", "protocols", "storage", "stored", "storing",
    "cluster", "clusters", "replicate", "replication", "replicated",
    "optimize", "optimizer", "optimization", "optimized",
    "lexeme", "lexemes", "token", "tokens", "tokenize", "tokenizer",
    "document", "documents", "ranking", "ranked", "rank", "search",
    "searching", "searches", "searched", "vector", "vectors", "parser",
    "parsing", "parsed", "engine", "engines", "write", "writing", "written",
    "read", "reading", "reader", "developer", "developers", "developing",
    "system", "systems", "performance", "benchmark", "benchmarking",
]
VOCAB = STOPWORDS + CONTENT_WORDS


def doc_body(i, rng, words_per_doc=60):
    words = rng.choices(VOCAB, k=words_per_doc)
    sentences = []
    pos = 0
    while pos < len(words):
        n = rng.randint(6, 14)
        chunk = words[pos:pos + n]
        pos += n
        if not chunk:
            continue
        chunk[0] = chunk[0].capitalize()
        sentences.append(" ".join(chunk) + ".")
    body = " ".join(sentences)
    return f"Report {i}, revision {i % 7}: {body} See section {i % 20} for details."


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


QUERY_TERMS = "database & (query | connection) & !fishing"


def run_one(tool, rows, queries, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rghl_")
    log_dir = tempfile.mkdtemp(prefix="rghl_log_")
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
        w.simple("CREATE TABLE bench_headline(id INT, body TEXT, tsv TSVECTOR)")

        rng = random.Random(42)
        batch = 100
        i = 0
        while i < rows:
            n = min(batch, rows - i)
            vals = ",".join(
                "({0},'{1}',to_tsvector('english','{1}'))".format(
                    j, doc_body(j, rng).replace("'", "''")
                )
                for j in range(i, i + n)
            )
            w.simple(f"INSERT INTO bench_headline VALUES {vals}")
            i += n

        sql = (
            "SELECT id, ts_headline('english', body, "
            f"to_tsquery('english', '{QUERY_TERMS}')) "
            "FROM bench_headline "
            f"WHERE tsv @@ to_tsquery('english', '{QUERY_TERMS}') "
            "ORDER BY ts_rank(tsv, to_tsquery('english', "
            f"'{QUERY_TERMS}')) DESC LIMIT 10"
        )
        for _ in range(queries):
            w.simple(sql)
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
                     help="documents in bench_headline (default 2000)")
    ap.add_argument("--queries", type=int, default=20,
                     help="number of repeated ranked-search+highlight iterations (default 20)")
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

#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for `to_tsvector(config, text)`
against a *custom, Ispell/Hunspell-backed* text search configuration --
the textbook recipe PG's own docs give for morphology-aware stemming
(plain `english`/Snowball has no affix dictionary; real deployments that
want it attach an ISPELL/HUNSPELL dictionary via
`CREATE TEXT SEARCH DICTIONARY ... (TEMPLATE = ispell, ...)` and map the
word token classes onto it in a custom CONFIGURATION). v2.60 added the
whole ISPELL/HUNSPELL machinery (`src/exec/ts_ispell.rs`, ~2000 lines:
affix-rule parsing, flag-set resolution, compound rules, a word trie) and
it has never been profiled.

Same rationale as profile_virtualgen_scan.py: bench.py-style workloads are
time-boxed, so two profiling runs execute a different amount of work
whenever wall-clock speed jitters under valgrind, confounding a
before/after instruction/allocation comparison. This driver does a fixed
amount of work instead:

  1. SETUP: CREATE TEXT SEARCH DICTIONARY from the embedded
     `hunspell_sample_long` affix/dict pair (the larger of the two
     embedded Ispell fixtures -- 53 affix rules, 11 dictionary entries,
     see src/exec/ts_data/hunspell_sample_long.*), mapped into a COPY-of-
     `english` configuration over all the word token classes (the exact
     `ALTER MAPPING` shape src/exec/test_mods/v260_tests.rs uses).
  2. INDEX phase: insert --rows realistic multi-sentence document bodies
     (mixed stopwords, inflected word forms, punctuation, numbers --
     the same vocabulary shape as profile_tsearch.py, not single-word
     toys).
  3. SCAN phase: --queries exact repeats of
     `SELECT to_tsvector('mycfg', body) FROM bench_tsvi` -- the textbook
     "build/rebuild a search index column" query, over the real wire
     protocol. Total to_tsvector() calls = rows * queries, all against
     the *same* dictionary definition.

Usage:
    cargo build
    python3 benches/profile_tsvector_ispell.py --tool callgrind --rows 300 --queries 20
    python3 benches/profile_tsvector_ispell.py --tool dhat --rows 300 --queries 20

    # several row counts in one go, printing just the Ir totals:
    python3 benches/profile_tsvector_ispell.py --tool callgrind --sizes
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
# Each to_tsvector() call against the Ispell-backed config costs ~27M
# instructions under callgrind (confirmed by a --rows 100 queries=1 vs
# queries=3 sweep: marginal Ir per 100-call scan is ~2.75B) -- so these
# defaults are deliberately small; --rows/--queries above a few hundred
# calls total makes a callgrind run take tens of minutes.
DEFAULT_SIZES = [25, 50, 100]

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


def doc_body(i, rng, words_per_doc=50):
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


SETUP_SQL = [
    "CREATE TEXT SEARCH DICTIONARY bench_ispell "
    "(TEMPLATE = ispell, DictFile = hunspell_sample_long, "
    "AffFile = hunspell_sample_long)",
    "CREATE TEXT SEARCH CONFIGURATION bench_cfg (COPY = english)",
    "ALTER TEXT SEARCH CONFIGURATION bench_cfg ALTER MAPPING FOR "
    "word, numword, asciiword, hword, numhword, asciihword, hword_part, "
    "hword_numpart, hword_asciipart WITH bench_ispell, english_stem",
]


def run_one(tool, rows, queries, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgtsvi_")
    log_dir = tempfile.mkdtemp(prefix="rgtsvi_log_")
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
        for stmt in SETUP_SQL:
            w.simple(stmt)
        w.simple("CREATE TABLE bench_tsvi(id INT, body TEXT)")

        rng = random.Random(42)
        batch = 50
        i = 0
        while i < rows:
            n = min(batch, rows - i)
            vals = ",".join(
                "({0},'{1}')".format(j, doc_body(j, rng).replace("'", "''"))
                for j in range(i, i + n)
            )
            r = w.simple(f"INSERT INTO bench_tsvi VALUES {vals}")
            i += n

        sql = "SELECT to_tsvector('bench_cfg', body) FROM bench_tsvi"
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
    ap.add_argument("--rows", type=int, default=50,
                     help="number of documents in bench_tsvi (default 50)")
    ap.add_argument("--queries", type=int, default=3,
                     help="number of repeated SELECT to_tsvector(...) scans (default 3)")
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

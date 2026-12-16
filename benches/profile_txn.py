#!/usr/bin/env python3
"""Fixed-iteration-count driver for the BEGIN + single-row INSERT + COMMIT
workload (mirrors bench.py's `txn` workload, which is time-boxed and thus
unsuitable for before/after instruction-count comparisons).

This exercises the full per-transaction commit path once per iteration:
WAL record derivation + fsync-equivalent append, deferred-FK flush,
pgstat commit bookkeeping, xid retirement, auto_vacuum bookkeeping, and
temp-table ON COMMIT handling -- the real cost of a short OLTP-style
transaction, not just the INSERT itself.

Usage:
    cargo build && ./target/debug/rustgres &                  # terminal 1
    python3 benches/profile_txn.py --count 50                  # terminal 2
    # or under valgrind, same as benches/profile.sh:
    valgrind --tool=callgrind ./target/debug/rustgres &
    python3 benches/profile_txn.py --count 50
"""
import argparse
import os
import sys

sys.path.insert(0, os.path.dirname(__file__))
from bench import Conn, tag_of  # noqa: E402

DEFAULT_HOST = "127.0.0.1"
DEFAULT_PORT = 5433


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--host", default=DEFAULT_HOST)
    ap.add_argument("--port", type=int, default=DEFAULT_PORT)
    ap.add_argument("--count", type=int, default=50,
                     help="exact number of BEGIN/INSERT/COMMIT cycles")
    ap.add_argument("--timeout", type=float, default=600.0,
                     help="socket timeout in seconds (valgrind is slow; "
                          "bench.py's default 30s is too short here)")
    args = ap.parse_args()

    conn = Conn(args.host, args.port)
    conn.s.settimeout(args.timeout)
    conn.simple("DROP TABLE IF EXISTS bench_txn")
    r = conn.simple("CREATE TABLE bench_txn(id INT, v TEXT)")
    assert tag_of(r) == "CREATE TABLE"

    for _ in range(args.count):
        msgs = conn.simple("BEGIN")
        assert tag_of(msgs) == "BEGIN", tag_of(msgs)
        msgs = conn.simple("INSERT INTO bench_txn VALUES (1, 'x')")
        assert tag_of(msgs) == "INSERT 0 1", tag_of(msgs)
        msgs = conn.simple("COMMIT")
        assert tag_of(msgs) == "COMMIT", tag_of(msgs)

    print(
        f"ran {args.count} iterations of BEGIN + 1-row INSERT + COMMIT",
        file=sys.stderr,
    )


if __name__ == "__main__":
    main()

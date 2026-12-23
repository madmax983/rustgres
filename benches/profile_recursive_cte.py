#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for `WITH RECURSIVE` (v0.10
`src/exec/cte.rs` `eval_recursive_cte`), never profiled since it landed.

Realistic shape: the textbook `WITH RECURSIVE` use case from the PG docs
themselves is an organizational-chart / bill-of-materials traversal --
walk a parent/child hierarchy downward from a root, one level at a time:

    WITH RECURSIVE subordinates AS (
        SELECT id, parent_id, name, 0 AS depth
          FROM bench_tree WHERE id = 1
        UNION ALL
        SELECT e.id, e.parent_id, e.name, s.depth + 1
          FROM bench_tree e JOIN subordinates s ON e.parent_id = s.id
    )
    SELECT * FROM subordinates

This driver builds a `--fanout`-ary tree of `--depth` levels under
`bench_tree` (so the UNION ALL loop in `eval_recursive_cte` runs exactly
`--depth` iterations, each producing one tree level's worth of new rows)
and sends an exact COUNT of the same query over the real wire protocol.

One call-site allocation on this path has never been measured: each loop
iteration does `binding.rows.extend(new_rows.clone()); working = new_rows;`
-- cloning the whole `Vec<QRow>` for the level just finished, solely so
both the accumulated result (`binding.rows`) and the next iteration's
join input (`working`) can own a copy, even though a `Vec<QRow>` clone is
one fresh heap allocation (plus a refcount bump per row, since `QRow`'s
`cells: Row` is already `Arc<Vec<Value>>`).

Usage:
    cargo build
    python3 benches/profile_recursive_cte.py --tool callgrind --depth 7
    python3 benches/profile_recursive_cte.py --tool dhat --depth 7

    # several depths in one go, printing just the Ir totals:
    python3 benches/profile_recursive_cte.py --tool callgrind --sizes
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
DEFAULT_DEPTHS = [5, 6, 7]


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


def tag_of(msgs):
    for t, p in msgs:
        if t == b"C":
            end = p.index(b"\x00")
            return p[:end].decode()
    return None


def build_tree(fanout, depth):
    """BFS-order (id, parent_id, name) rows: root id=1 (parent NULL),
    each non-leaf node has exactly `fanout` children, `depth` levels
    below the root."""
    nodes = [(1, None, "n1")]
    next_id = 2
    frontier = [1]
    for _level in range(depth):
        new_frontier = []
        for parent in frontier:
            for _ in range(fanout):
                nid = next_id
                next_id += 1
                nodes.append((nid, parent, f"n{nid}"))
                new_frontier.append(nid)
        frontier = new_frontier
    return nodes


QUERY = (
    "WITH RECURSIVE subordinates AS ("
    "SELECT id, parent_id, name, 0 AS depth FROM bench_tree WHERE id = 1 "
    "UNION ALL "
    "SELECT e.id, e.parent_id, e.name, s.depth + 1 "
    "FROM bench_tree e JOIN subordinates s ON e.parent_id = s.id"
    ") SELECT * FROM subordinates"
)


def run_one(tool, fanout, depth, queries, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgrcte_")
    log_dir = tempfile.mkdtemp(prefix="rgrcte_log_")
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
    nodes = build_tree(fanout, depth)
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
            "CREATE TABLE bench_tree "
            "(id INT PRIMARY KEY, parent_id INT, name TEXT)"
        )

        chunk = 500
        for base in range(0, len(nodes), chunk):
            batch = nodes[base:base + chunk]
            vals = ",".join(
                "({},{},'{}')".format(nid, "NULL" if pid is None else pid, name)
                for nid, pid, name in batch
            )
            w.simple(f"INSERT INTO bench_tree VALUES {vals}")

        for _ in range(queries):
            msgs = w.simple(QUERY)
            tag = tag_of(msgs)
            expected = f"SELECT {len(nodes)}"
            if tag != expected:
                raise RuntimeError(f"unexpected tag {tag!r}, wanted {expected!r}")
        w.close()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=180)
        except Exception:
            proc.kill()
        shutil.rmtree(data_dir, ignore_errors=True)

    result = {"nodes": len(nodes)}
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
    ap.add_argument("--fanout", type=int, default=3,
                     help="children per non-leaf node (default 3)")
    ap.add_argument("--depth", type=int, default=7,
                     help="tree levels below the root == recursive-CTE "
                          "loop iterations (default 7)")
    ap.add_argument("--queries", type=int, default=5,
                     help="rounds of the WITH RECURSIVE query (default 5)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --depth at {DEFAULT_DEPTHS} in one go "
                          "(fanout fixed at --fanout)")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    depths = DEFAULT_DEPTHS if args.sizes else [args.depth]
    for d in depths:
        r = run_one(args.tool, args.fanout, d, args.queries,
                    keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"fanout={args.fanout} depth={d} nodes={r['nodes']} "
                  f"queries={args.queries} Ir={r.get('Ir')}")
        else:
            data = json.loads(r["raw"])
            tb = sum(p.get("tb", 0) for p in data["pps"])
            tbk = sum(p.get("tbk", 0) for p in data["pps"])
            print(f"fanout={args.fanout} depth={d} nodes={r['nodes']} "
                  f"queries={args.queries} total_bytes={tb} "
                  f"total_allocations={tbk}")


if __name__ == "__main__":
    main()

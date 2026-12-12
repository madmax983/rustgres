#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for the v2.42 XMLTABLE /
XPath code path (`src/exec/xml.rs`'s XPath 1.0 lexer/parser +
`src/exec/xmltable.rs`) -- added in v2.42 and never profiled since.

Realistic workload: PG's own XMLTABLE idiom (`docs/functions-xml`:
"Table Functions") -- a one-row-per-document table joined with an
implicit-LATERAL `XMLTABLE(...)` that shreds each document's `<item>`
elements into rows. The row path (`/root/item`) and every column path
(`name`, `val`, `@id`) are fixed literals in the query text; only the
`doc` column (the PASSING document) varies per outer row, which is
exactly PG's documented usage pattern. This driver measures whether
re-lexing/re-parsing those literal, row-invariant XPath strings once
per outer row is a cost worth paying attention to, or just inherent
per-row work.

    SELECT t.id, x.* FROM bench_xml t,
      XMLTABLE('/root/item' PASSING t.doc
               COLUMNS id int PATH '@id', name text PATH 'name',
                       val int PATH 'val') AS x

run `--queries` times over `--rows` rows of the same static data.

Usage:
    cargo build
    python3 benches/profile_xmltable.py --tool callgrind --rows 2000 --queries 20
    python3 benches/profile_xmltable.py --tool callgrind --sizes
    python3 benches/profile_xmltable.py --tool dhat --rows 2000 --queries 20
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


def doc_for(j):
    # Varies per row (names/values depend on j) but keeps the same
    # shape -- two <item> elements under /root -- so every row's
    # XMLTABLE call runs the same row/column XPath literals.
    a = j % 97
    b = (j * 7 + 3) % 53
    return (
        f"<root>"
        f"<item id=\"{j}\"><name>widget{a}</name><val>{a}</val></item>"
        f"<item id=\"{j + 1}\"><name>gadget{b}</name><val>{b}</val></item>"
        f"</root>"
    )


def run_one(tool, rows, queries, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgxt_")
    log_dir = tempfile.mkdtemp(prefix="rgxt_log_")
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
        w.simple("CREATE TABLE bench_xml(id int, doc xml)")
        batch = 500
        i = 0
        while i < rows:
            n = min(batch, rows - i)
            values = []
            for j in range(i, i + n):
                values.append(f"({j}, '{doc_for(j)}')")
            w.simple(f"INSERT INTO bench_xml (id, doc) VALUES {','.join(values)}")
            i += n

        for _ in range(queries):
            w.simple(
                "SELECT t.id, x.* FROM bench_xml t, "
                "XMLTABLE('/root/item' PASSING t.doc "
                "COLUMNS xid int PATH '@id', name text PATH 'name', "
                "val int PATH 'val') AS x"
            )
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
                     help="number of rows in bench_xml (default 2000)")
    ap.add_argument("--queries", type=int, default=20,
                     help="number of repeated XMLTABLE query iterations (default 20)")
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

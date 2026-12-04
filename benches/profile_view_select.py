#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for `SELECT * FROM <view>`.

Realistic shape: reporting/analytics schemas commonly stack views
(a base view over a table, then higher-level views over that view --
e.g. a "clean" view, then a "summary" view, then a dashboard view),
and every ORM/BI tool/report that reads through those layers runs a
plain `SELECT` against the top view. `src/exec/cte.rs`'s
`run_select_inner` resolves "Column metadata first, so names/types
are identical between Describe and execution" by calling
`describe_select` (src/exec/describe.rs), which re-parses every
view's stored SQL text via `parse_statement` to type it -- then,
a few lines later, calls `build_from`/`build_source`
(src/exec/join.rs), which re-parses the *same* view text *again* to
actually run it. For a query that reads through N stacked view
layers, that is 2*N full parses of view SQL text per single query,
not N -- this harness measures whether that duplication is visible
in the profile.

`--layers` stacks that many views on top of a base table (each
`CREATE VIEW v{i} AS SELECT * FROM v{i-1} WHERE id > 0`, a filter
that is cheap to apply but still requires full statement parsing +
typing per layer). `--rounds` repeats `SELECT * FROM v{layers}`
against the static schema/data, the same multiplier trick
`profile_pgtype_scan.py` / `profile_catalog_scan.py` use.

Usage:
    cargo build
    python3 benches/profile_view_select.py --tool callgrind --layers 4 --rounds 50
    python3 benches/profile_view_select.py --tool dhat --layers 4 --rounds 50

    # several layer counts in one go, printing just the Ir totals:
    python3 benches/profile_view_select.py --tool callgrind --sizes

    # same workload against a plain table (no view) for comparison:
    python3 benches/profile_view_select.py --tool callgrind --layers 0 --rounds 50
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
DEFAULT_SIZES = [1, 2, 4, 8]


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


def run_one(tool, layers, rounds, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgview_")
    log_dir = tempfile.mkdtemp(prefix="rgview_log_")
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
        # A moderately realistic base table: an id, a couple of text
        # columns, a numeric amount and a boolean flag.
        w.simple(
            "CREATE TABLE t_vsel("
            "id int, name text, email text, amount numeric, active bool)"
        )
        for i in range(50):
            w.simple(
                f"INSERT INTO t_vsel VALUES "
                f"({i}, 'name_{i}', 'user{i}@example.com', {i}.50, true)"
            )
        # Layer 0: a view with an expression list + a WHERE filter,
        # the kind of "clean" base view a reporting schema starts with.
        if layers >= 1:
            w.simple(
                "CREATE VIEW v_vsel_0 AS "
                "SELECT id, name, email, amount * 2 AS doubled, "
                "upper(name) AS uname FROM t_vsel WHERE active = true"
            )
        # Further layers: each stacks on the previous view with its
        # own filter, like a summary/dashboard view built on a base
        # view -- a common reporting-schema pattern.
        for i in range(1, layers):
            w.simple(
                f"CREATE VIEW v_vsel_{i} AS "
                f"SELECT * FROM v_vsel_{i - 1} WHERE id >= 0"
            )
        target = f"v_vsel_{layers - 1}" if layers >= 1 else "t_vsel"

        for _ in range(rounds):
            w.simple(f"SELECT * FROM {target}")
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
    ap.add_argument("--layers", type=int, default=4,
                     help="stacked view layers (0 = plain table, default 4)")
    ap.add_argument("--rounds", type=int, default=50,
                     help="repeated SELECT * FROM <target> statements (default 50)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --layers at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.layers]
    for n in sizes:
        r = run_one(args.tool, n, args.rounds,
                     keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"layers={n} rounds={args.rounds} Ir={r.get('Ir')}")
        else:
            lines = [ln for ln in r["raw"].splitlines()
                     if "total:" in ln or "At t-end" in ln or "guest_insns" in ln]
            print(f"layers={n} rounds={args.rounds}")
            for ln in lines[:6]:
                print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

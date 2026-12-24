#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for many individual single-row
UPDATE statements issued against a chain of stacked updatable views
(`src/exec/viewdml.rs::exec_update_auto_view`) -- the realistic shape of
an OLTP client that updates rows through a view one request at a time
(one row per round trip), through a schema that layers views the way
real ones do (a tenant-scoped view, a status-filtered view on top of
that, etc.), rather than one `UPDATE ... WHERE` touching many rows in
a single statement.

Every `UPDATE bench_view_N SET ... WHERE id = $n` call goes through
`classify_view` -> `classify_view_xd`, once per view level in the
chain (each level's `base_is_view` recursion reclassifies the next
level down, and `check_view_dml_privs_x` separately re-walks the same
chain for privileges). Each one of those calls re-parses that level's
defining SQL text from scratch with `parse_statement(&v.query)`. The
SELECT-through-view path already caches this identical parse via
`Engine::cached_view_parse` (the #101/#102 fix); the view-DML
classification path does not, so a chain of N stacked views re-parses
N view bodies on *every* statement, with every parse thrown away as
soon as `classify_view_xd` returns.

`--depth N` (default 1) creates a chain of N views stacked on
`bench_t` (`bench_view_1` directly on the table, `bench_view_2` on
`bench_view_1`, ...) and issues the updates against the outermost,
`bench_view_N`. `--depth 0` issues the identical updates directly
against `bench_t` with no view in between at all -- a control with
zero `classify_view` calls, isolating the view-classification share of
the per-statement cost by subtraction (same technique as
`profile_view_checkoption.py`'s checked/plain split).

Launches its own `rustgres` server instance directly under valgrind
(same self-contained pattern as `profile_view_checkoption.py`).

Usage:
    cargo build
    python3 benches/profile_viewdml_update.py --tool callgrind --statements 300 --depth 1
    python3 benches/profile_viewdml_update.py --tool dhat --statements 300 --depth 3

    # several depths at one statement count, printing just the Ir totals:
    python3 benches/profile_viewdml_update.py --tool callgrind --statements 300 --depths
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
DEFAULT_STATEMENTS = [300, 1000]
DEFAULT_DEPTHS = [0, 1, 2, 3]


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


def run_one(tool, statements, depth, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgviewdmlprof_")
    log_dir = tempfile.mkdtemp(prefix="rgviewdmlprof_log_")
    log = os.path.join(log_dir, f"{tool}_vglog.out")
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
            "CREATE TABLE bench_t(id INT PRIMARY KEY, tenant_id INT, "
            "amount NUMERIC, status TEXT)"
        )
        w.simple(
            f"INSERT INTO bench_t SELECT g, 1, g, 'open' FROM generate_series(1, {statements}) g"
        )
        target = "bench_t"
        prev = "bench_t"
        # Each level adds a harmless always-true predicate on a
        # different column, so every row still flows all the way
        # through at every depth (we are measuring classification
        # overhead, not rejection).
        preds = ["tenant_id = 1", "status = 'open'", "amount >= 0"]
        for lvl in range(1, depth + 1):
            view_name = f"bench_view_{lvl}"
            pred = preds[(lvl - 1) % len(preds)]
            w.simple(f"CREATE VIEW {view_name} AS SELECT * FROM {prev} WHERE {pred}")
            prev = view_name
        if depth > 0:
            target = prev
        for i in range(1, statements + 1):
            w.simple(f"UPDATE {target} SET amount = amount + 1 WHERE id = {i}")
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
    ap.add_argument("--statements", type=int, default=300,
                     help="number of individual single-row UPDATE statements "
                          "issued, one per round trip (default 300)")
    ap.add_argument("--depth", type=int, default=1,
                     help="number of views stacked on bench_t; 0 updates "
                          "bench_t directly (no view, zero classify_view "
                          "calls -- the control). Default 1.")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --statements at {DEFAULT_STATEMENTS} in one go "
                          "(at --depth)")
    ap.add_argument("--depths", action="store_true",
                     help=f"run --depth at {DEFAULT_DEPTHS} in one go "
                          "(at --statements)")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_STATEMENTS if args.sizes else [args.statements]
    depths = DEFAULT_DEPTHS if args.depths else [args.depth]
    single = not args.sizes and not args.depths
    for n in sizes:
        for d in depths:
            r = run_one(args.tool, n, d,
                        keep_log=args.keep_log if single else None)
            if args.tool == "callgrind":
                print(f"depth={d} statements={n} Ir={r.get('Ir')}")
            else:
                lines = [ln for ln in r["raw"].splitlines()
                         if "total:" in ln or "At t-end" in ln or "guest_insns" in ln]
                print(f"depth={d} statements={n}")
                for ln in lines[:6]:
                    print(f"  {ln.strip()}")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for a partition-rollout
migration: a table that started life with one DEFAULT catch-all
partition, which accumulated rows, now has several explicit
partitions peeled off of it one ALTER TABLE ... ATTACH PARTITION at a
time -- the ordinary way a team backfills per-key partitions for a
table that was never partitioned by that key up front (v2.70 cluster
D3 added the revalidation this harness measures: see
src/exec/partition.rs's `attach_partition` / the default-partition-
subtree scan guarded by `!matches!(bound_def, PartBoundDef::Default)`).

Every non-DEFAULT ATTACH PARTITION on a table with an existing DEFAULT
partition re-scans the *entire* default partition's subtree (every
leaf under it) to make sure no live row there would be captured by
the new bound -- even when, as here, the new bound can never match
any existing row, and even though the default partition's contents
don't change between attaches. A real rollout does this several times
in the same migration (one ATTACH per newly-identified key value), so
the harness issues `--attaches` of them in sequence against the same
populated default partition. This path has never been profiled by a
prior Bolt harness.

Launches its own `rustgres` server instance directly under valgrind
(same self-contained pattern as `profile_fk_addconstraint.py`).

`--default-rows` (N) sizes the DEFAULT partition every ATTACH must
scan; `--attaches` (K) is how many explicit partitions get peeled off
in sequence. `--default-rows 0` is a control that keeps the exact
same statement shape (same K attaches) but gives the scan nothing to
iterate, isolating its per-row share of the totals by subtraction.

Usage:
    cargo build
    python3 benches/profile_attach_default_partition.py --tool callgrind --default-rows 2000
    python3 benches/profile_attach_default_partition.py --tool dhat --default-rows 2000

    # all three sizes in one go, printing just the Ir/bytes totals:
    python3 benches/profile_attach_default_partition.py --tool callgrind --sizes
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
ATTACHES = 20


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


def run_one(tool, default_rows, attaches=ATTACHES, keep_log=None):
    vg = find_vg()
    port = free_port()
    data_dir = tempfile.mkdtemp(prefix="rgattachprof_")
    log_dir = tempfile.mkdtemp(prefix="rgattachprof_log_")
    log = os.path.join(log_dir, f"{tool}.out")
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
        # A table partitioned by region, with one explicit partition
        # and a DEFAULT catch-all that has accumulated `default_rows`
        # rows across a spread of region values that will never
        # collide with the bounds attached below.
        w.simple(
            "CREATE TABLE bench_events(id INT, region TEXT, payload TEXT) "
            "PARTITION BY LIST (region)"
        )
        w.simple(
            "CREATE TABLE bench_events_us PARTITION OF bench_events "
            "FOR VALUES IN ('us')"
        )
        w.simple(
            "CREATE TABLE bench_events_def PARTITION OF bench_events DEFAULT"
        )
        w.simple(
            "INSERT INTO bench_events_def SELECT g, 'other' || (g % 50), "
            f"'payload_' || g FROM generate_series(1, {default_rows}) g"
        )
        # The statements under measurement: a migration peeling off K
        # brand-new, never-colliding partitions one at a time. Each
        # ATTACH forces a full scan of the DEFAULT partition's
        # subtree, which never shrinks across the loop.
        for i in range(attaches):
            w.simple(f"CREATE TABLE bench_events_p{i} (LIKE bench_events)")
            w.simple(
                f"ALTER TABLE bench_events ATTACH PARTITION bench_events_p{i} "
                f"FOR VALUES IN ('new{i}')"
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
        with open(result["path"], "rb") as f:
            txt = f.read().decode("utf8", "replace")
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
    ap.add_argument("--default-rows", type=int, default=2000,
                     help="rows already in the DEFAULT partition before "
                          "the ATTACH PARTITION sequence (default 2000); "
                          "0 is a same-shape control that skips the "
                          "per-row scan work entirely")
    ap.add_argument("--attaches", type=int, default=ATTACHES,
                     help=f"number of sequential ATTACH PARTITION "
                          f"statements run against the same DEFAULT "
                          f"partition (default {ATTACHES})")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --default-rows at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.default_rows]
    for n in sizes:
        r = run_one(args.tool, n, attaches=args.attaches,
                    keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"default_rows={n} attaches={args.attaches} Ir={r.get('Ir')}")
        else:
            import re
            m = re.search(r"Total:\s*([0-9,]+) bytes in ([0-9,]+) blocks", r["raw"])
            print(f"default_rows={n} attaches={args.attaches} {m.group(0) if m else 'dhat total not found'}")


if __name__ == "__main__":
    main()

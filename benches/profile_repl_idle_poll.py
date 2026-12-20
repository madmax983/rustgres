#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for the logical-replication
walsender's idle poll loop (`src/repl.rs::stream_loop` ->
`src/wal/writer.rs::Wal::read_frames_since`) -- never profiled before.

Realistic workload: a logical-replication consumer (a CDC tool like
Debezium, or `pg_recvlogical`-equivalent) that is caught up -- it has
nothing new to receive -- while the WAL already holds a backlog of
history from before the slot was created (a common steady state: the
backlog accumulates between checkpoints, or a consumer attaches well
after a backfill). The consumer still has to send periodic standby-
status updates, and the server still polls on each one even though
there is nothing new to send.

This drives that exact shape through the real public entry points
(`CREATE TABLE`/`INSERT`, `CREATE_REPLICATION_SLOT`, `START_REPLICATION`,
and standby-status `CopyData` messages over the wire protocol), not a
microbenchmark of `read_frames_since` in isolation:

  1. Unmeasured setup (plain, no valgrind): create a table, bulk-INSERT
     `--rows` rows in one statement (one WAL frame holding `--rows`
     `WalRow`s), then CREATE_REPLICATION_SLOT (so the slot's restart LSN
     is *after* that backlog). Shut down.
  2. Measured (same data dir, booted under valgrind): START_REPLICATION
     from the slot's own confirmed position -- so the backlog the slot
     was created after is *never sent* (streaming starts caught up) --
     then send `--ticks` standby-status messages back-to-back with no
     sleep in between, then CopyDone.

Each standby-status message is read and handled in exactly one
`stream_loop` iteration before the loop checks again, so this produces
exactly `ticks + 1` calls to `read_frames_since` deterministically (no
reliance on the 200ms poll timer): one on stream start, then one per
status message consumed. None of them have anything new to send -- the
cost under test is the wasted work of getting to that answer.

Usage:
    cargo build
    python3 benches/profile_repl_idle_poll.py --tool callgrind --rows 4000
    python3 benches/profile_repl_idle_poll.py --tool callgrind --sizes
    python3 benches/profile_repl_idle_poll.py --tool dhat --rows 4000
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
DEFAULT_SIZES = [1000, 4000, 16000]
TICKS = 10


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


def cstr(s):
    return s.encode() + b"\x00"


def msg(typ, body):
    return typ + struct.pack("!i", len(body) + 4) + body


def wait_up(port, tries=900):
    for _ in range(tries):
        try:
            socket.create_connection(("127.0.0.1", port), timeout=1).close()
            return
        except OSError:
            time.sleep(0.5)
    raise RuntimeError("server did not start")


def stop_proc(proc):
    proc.terminate()
    try:
        proc.wait(timeout=180)
    except Exception:
        proc.kill()


class Wire:
    """Minimal simple-query client (trust-mode startup + Query)."""

    def __init__(self, port, timeout=900, user="postgres"):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        body = struct.pack("!i", 196608) + b"user\x00" + user.encode() + b"\x00\x00"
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


class ReplWire:
    """Minimal replication-mode client: startup, a replication command,
    START_REPLICATION, standby-status pushes, CopyDone."""

    def __init__(self, port, timeout=900, user="postgres"):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        body = struct.pack("!i", 196608)
        body += b"user\x00" + user.encode() + b"\x00"
        body += b"replication\x00true\x00\x00"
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

    def _msg(self, timeout=None):
        if timeout is not None:
            self.s.settimeout(timeout)
        t = self._rd(1)
        ln = struct.unpack("!i", self._rd(4))[0]
        return t, self._rd(ln - 4)

    def repl_query(self, sql):
        self.s.sendall(msg(b"Q", cstr(sql)))
        rows = []
        while True:
            t, p = self._msg()
            if t == b"D":
                rows.append(p)
            if t == b"Z":
                return rows
            if t == b"E":
                raise RuntimeError(p)

    def start_replication(self, slot, lsn):
        self.s.sendall(msg(b"Q", cstr(f"START_REPLICATION SLOT {slot} LOGICAL {lsn}")))
        t, _ = self._msg(timeout=10)
        assert t == b"W", f"expected CopyBothResponse, got {t}"

    def standby_status(self, flushed_lsn=0):
        now = int((time.time() + 946684800) * 1_000_000)
        payload = b"r" + struct.pack("!qqqqB", flushed_lsn, flushed_lsn, flushed_lsn, now, 0)
        self.s.sendall(msg(b"d", payload))

    def copy_done(self):
        self.s.sendall(msg(b"c", b""))

    def wait_for_ready(self, timeout=120):
        """Block until the server has processed CopyDone and returned to
        command mode (ReadyForQuery). Needed for determinism: under
        valgrind, `stream_loop` can take far longer than any fixed
        client-side sleep to drain all pending ticks, so racing a close
        against it would nondeterministically drop ticks the profile is
        supposed to cover. The server never closes the connection on its
        own after CopyDone (it goes back to replication command mode),
        so we wait for its explicit ReadyForQuery instead of EOF."""
        while True:
            t, _ = self._msg(timeout=timeout)
            if t == b"Z":
                return

    def close(self):
        self.s.close()


def parse_lsn(s):
    hi, lo = s.split("/")
    return (int(hi, 16) << 32) | int(lo, 16)


def format_lsn(n):
    return f"{n >> 32:X}/{n & 0xFFFFFFFF:X}"


def run_one(tool, rows, ticks=TICKS, keep_log=None):
    vg = find_vg()
    data_dir = tempfile.mkdtemp(prefix="rgrp_")
    log_dir = tempfile.mkdtemp(prefix="rgrp_log_")
    try:
        # Phase 1 (unmeasured): build a WAL backlog, then create the slot
        # *after* it, so the slot starts caught up past all of it.
        port1 = free_port()
        proc1 = subprocess.Popen(
            [BIN, "--data-dir", data_dir, "--port", str(port1)],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            wait_up(port1)
            w = Wire(port1)
            w.simple("CREATE TABLE backlog(id INT PRIMARY KEY, v TEXT)")
            values = ",".join(f"({i},'row-{i}-padding-xyz')" for i in range(rows))
            w.simple(f"INSERT INTO backlog VALUES {values}")
            w.close()

            r1 = ReplWire(port1)
            slot_rows = r1.repl_query(
                "CREATE_REPLICATION_SLOT idlepoll LOGICAL rustgres_decoding")
            r1.close()
        finally:
            stop_proc(proc1)

        # Phase 2 (measured): reboot under valgrind, stream from the
        # slot's own position (nothing backlog-shaped to send), then
        # drive `ticks` idle polls deterministically via standby-status
        # messages, each handled in exactly one stream_loop iteration.
        port2 = free_port()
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
        proc2 = subprocess.Popen(
            args + [BIN, "--data-dir", data_dir, "--port", str(port2)],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            wait_up(port2, tries=1800)
            r2 = ReplWire(port2)
            r2.start_replication("idlepoll", "0/0")
            for _ in range(ticks):
                r2.standby_status(0)
            r2.copy_done()
            r2.wait_for_ready()
            r2.close()
        finally:
            stop_proc(proc2)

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
                result["raw"] = f.read()
        if keep_log:
            shutil.copy(result["path"], keep_log)
            result["kept"] = keep_log
        return result
    finally:
        shutil.rmtree(data_dir, ignore_errors=True)
        if not keep_log:
            shutil.rmtree(log_dir, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                  formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tool", choices=["callgrind", "dhat"], default="callgrind")
    ap.add_argument("--rows", type=int, default=4000,
                     help="rows of pre-slot WAL backlog (default 4000)")
    ap.add_argument("--ticks", type=int, default=TICKS,
                     help=f"idle standby-status polls to drive (default {TICKS})")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --rows at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.rows]
    for n in sizes:
        r = run_one(args.tool, n, ticks=args.ticks,
                    keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"rows={n} ticks={args.ticks} Ir={r.get('Ir')}")
        else:
            d = json.loads(r["raw"])
            tb = sum(p.get("tb", 0) for p in d["pps"])
            tbk = sum(p.get("tbk", 0) for p in d["pps"])
            print(f"rows={n} ticks={args.ticks} total_bytes={tb} total_allocations={tbk}")


if __name__ == "__main__":
    main()

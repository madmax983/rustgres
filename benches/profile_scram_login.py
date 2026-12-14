#!/usr/bin/env python3
"""Self-contained callgrind/dhat driver for SCRAM-SHA-256 connection
login (`src/crypto.rs`'s HMAC/SHA-256/PBKDF2 + `ScramExchange`,
`src/server.rs::scram_auth`) -- added in v0.11 and never profiled
since.

Realistic workload: a connection-per-request client (no pooling --
common with naive ORMs, serverless functions, or health-check
probes) authenticating against a password-protected role over and
over. Each cycle is the full wire-protocol SCRAM-SHA-256 handshake
(RFC 7677, the same mechanism psql/libpq/all real PG drivers use)
followed by one trivial query and a clean disconnect -- not a
microbenchmark of `pbkdf2_hmac_sha256` in isolation.

Two-phase boot (mirrors `tests/protocol_test11.py`): phase 1 boots the
server in trust mode to `CREATE ROLE ... LOGIN PASSWORD ...` (this
pre-computes each role's stored `ScramVerifier` once, like PG) and
shuts it down; phase 2 reboots the *same data dir* under valgrind with
`RUSTGRES_AUTH=scram-sha-256` and drives `--conns` connect/auth/query/
disconnect cycles -- only phase 2 is measured.

Usage:
    cargo build
    python3 benches/profile_scram_login.py --tool callgrind --conns 300
    python3 benches/profile_scram_login.py --tool callgrind --sizes
    python3 benches/profile_scram_login.py --tool dhat --conns 300
"""
import argparse
import base64
import hashlib
import hmac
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
DEFAULT_SIZES = [100, 200, 400]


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


# ---------------------------------------------------------------------------
# SCRAM-SHA-256 client (RFC 7677) -- mirrors tests/protocol_test11.py
# ---------------------------------------------------------------------------

def scram_login_and_query(port, user, password):
    """One full connect -> SCRAM auth -> SELECT 1 -> disconnect cycle."""
    s = socket.create_connection(("127.0.0.1", port), timeout=30)
    try:
        body = struct.pack("!i", 196608) + b"user\x00" + user.encode() + b"\x00\x00"
        s.sendall(struct.pack("!i", len(body) + 4) + body)

        def rd(n):
            d = b""
            while len(d) < n:
                c = s.recv(n - len(d))
                if not c:
                    raise RuntimeError("connection closed mid-message")
                d += c
            return d

        def read_msg():
            t = rd(1)
            (ln,) = struct.unpack("!i", rd(4))
            return t, rd(ln - 4)

        t, p = read_msg()
        assert t == b"R" and struct.unpack("!i", p[:4])[0] == 10, (t, p[:4])

        client_nonce = base64.b64encode(os.urandom(18)).decode()
        client_first_bare = f"n={user},r={client_nonce}"
        s.sendall(msg(b"p", cstr("SCRAM-SHA-256")
                      + struct.pack("!i", len("n,," + client_first_bare))
                      + ("n,," + client_first_bare).encode()))
        t, p = read_msg()
        assert t == b"R" and struct.unpack("!i", p[:4])[0] == 11, (t, p[:4])
        server_first = p[4:].decode()
        attrs = dict(a.split("=", 1) for a in server_first.split(","))
        server_nonce = attrs["r"]
        salt = base64.b64decode(attrs["s"])
        iters = int(attrs["i"])
        salted = hashlib.pbkdf2_hmac("sha256", password.encode(), salt, iters, dklen=32)
        client_key = hmac.new(salted, b"Client Key", hashlib.sha256).digest()
        stored_key = hashlib.sha256(client_key).digest()
        without_proof = f"c=biws,r={server_nonce}"
        auth_msg = f"{client_first_bare},{server_first},{without_proof}".encode()
        sig = hmac.new(stored_key, auth_msg, hashlib.sha256).digest()
        proof = bytes(a ^ b for a, b in zip(client_key, sig))
        client_final = without_proof + ",p=" + base64.b64encode(proof).decode()
        s.sendall(msg(b"p", client_final.encode()))
        t, p = read_msg()
        assert t == b"R" and struct.unpack("!i", p[:4])[0] == 12, (t, p[:4])
        t, p = read_msg()
        assert t == b"R" and struct.unpack("!i", p[:4])[0] == 0, (t, p[:4])
        while True:
            t, _ = read_msg()
            if t == b"Z":
                break

        qb = b"SELECT 1"
        s.sendall(struct.pack("!c", b"Q") + struct.pack("!i", len(qb) + 5) + qb + b"\x00")
        while True:
            t, _ = read_msg()
            if t == b"Z":
                break

        s.sendall(msg(b"X", b""))
    finally:
        s.close()


def run_one(tool, conns, keep_log=None):
    vg = find_vg()
    data_dir = tempfile.mkdtemp(prefix="rgsl_")
    log_dir = tempfile.mkdtemp(prefix="rgsl_log_")
    try:
        # Phase 1: trust mode, create the password role once (pre-computes
        # its ScramVerifier, like PG does at CREATE/ALTER ROLE time).
        port1 = free_port()
        proc1 = subprocess.Popen(
            [BIN, "--data-dir", data_dir, "--port", str(port1)],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            wait_up(port1)
            w = Wire(port1)
            w.simple("CREATE ROLE bench_user LOGIN PASSWORD 's3cret-bench-pw'")
            w.close()
        finally:
            stop_proc(proc1)

        # Phase 2: measured. Same data dir, SCRAM auth required.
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
        env = dict(os.environ, RUSTGRES_AUTH="scram-sha-256")
        proc2 = subprocess.Popen(
            args + [BIN, "--data-dir", data_dir, "--port", str(port2)],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env,
        )
        try:
            wait_up(port2, tries=1800)
            for _ in range(conns):
                scram_login_and_query(port2, "bench_user", "s3cret-bench-pw")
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
    ap.add_argument("--conns", type=int, default=200,
                     help="number of connect+SCRAM-auth+query+disconnect cycles (default 200)")
    ap.add_argument("--sizes", action="store_true",
                     help=f"run --conns at {DEFAULT_SIZES} in one go")
    ap.add_argument("--keep-log", default=None,
                     help="copy the raw profile to this path (single-run mode only)")
    args = ap.parse_args()

    sizes = DEFAULT_SIZES if args.sizes else [args.conns]
    for n in sizes:
        r = run_one(args.tool, n,
                    keep_log=args.keep_log if not args.sizes else None)
        if args.tool == "callgrind":
            print(f"conns={n} Ir={r.get('Ir')}")
        else:
            d = json.loads(r["raw"])
            tb = sum(p.get("tb", 0) for p in d["pps"])
            tbk = sum(p.get("tbk", 0) for p in d["pps"])
            print(f"conns={n} total_bytes={tb} total_allocations={tbk}")


if __name__ == "__main__":
    main()

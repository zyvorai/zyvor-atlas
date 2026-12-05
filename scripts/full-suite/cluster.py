#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""A throwaway multi-process atlas-native cluster on loopback, for the full test suite.

Separate metadata (m1..) and data (d1..) processes, as in deploy/native/smoke.sh. Importable
by the Python tests; `python3 cluster.py serve DIR` runs one until killed, for the shell tests,
and writes DIR/env with ENDPOINTS, TOKEN_FILE and the ports.

Binaries come from $BIN (default target/release).
"""
import hashlib
import json
import os
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

BIN = Path(os.environ.get("BIN", "target/release")).resolve()


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http(method, url, token=None, body=None, headers=None, timeout=70):
    """(status, bytes). Connection problems are status 0."""
    req = urllib.request.Request(url, data=body, method=method)
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()
    except (OSError, urllib.error.URLError) as e:
        return 0, str(e).encode()


def wait_for(what, fn, timeout=60, every=0.2):
    end = time.monotonic() + timeout
    last = None
    while time.monotonic() < end:
        try:
            last = fn()
        except Exception as e:  # noqa: BLE001 - polled condition
            last = None
            err = e
        else:
            err = None
        if last:
            return last
        time.sleep(every)
    raise TimeoutError(f"timed out after {timeout}s waiting for {what} ({last!r} {err!r})")


class Cluster:
    def __init__(self, root, meta=3, data=3, metadata=None, data_dirs=None, bin_dir=None):
        self.root = Path(root)
        self.root.mkdir(parents=True, exist_ok=True)
        self.bin = Path(bin_dir) if bin_dir else BIN
        self.token = secrets.token_hex(16)
        self.token_file = self.root / "token"
        self.token_file.write_text(self.token)
        os.chmod(self.token_file, 0o600)
        self.meta = [f"m{i + 1}" for i in range(meta)]
        self.data = [f"d{i + 1}" for i in range(data)]
        self.http = {n: free_port() for n in self.meta + self.data}
        self.tcp = {n: free_port() for n in self.meta + self.data}
        self.procs = {}
        self.data_dirs = {n: Path((data_dirs or {}).get(n, self.root / n)) for n in self.meta + self.data}
        data_nodes = [{"id": d, "addr": f"127.0.0.1:{self.tcp[d]}"} for d in self.data]
        for d in self.data:
            self._write(d, {"node_id": d, "data_dir": str(self.data_dirs[d]),
                            "http_listen": f"127.0.0.1:{self.http[d]}",
                            "data_node": {"listen": f"127.0.0.1:{self.tcp[d]}"}})
        for m in self.meta:
            md = {"listen": f"127.0.0.1:{self.tcp[m]}",
                  "peers": {o: f"127.0.0.1:{self.tcp[o]}" for o in self.meta if o != m},
                  "data_nodes": data_nodes, "replicas": 3, "extent_bytes": 1 << 20,
                  "repair_interval_secs": 5, "rebuild_delay_secs": 5, "gc_interval_secs": 3}
            md.update(metadata or {})
            self._write(m, {"node_id": m, "data_dir": str(self.data_dirs[m]),
                            "http_listen": f"127.0.0.1:{self.http[m]}",
                            "api_token_file": str(self.token_file), "metadata": md})

    def _write(self, name, cfg):
        (self.root / f"{name}.json").write_text(json.dumps(cfg, indent=1))

    # ---- processes ---------------------------------------------------------
    def start(self, name):
        assert not self.alive(name), f"{name} already runs"
        log = open(self.root / f"{name}.log", "ab")
        self.procs[name] = subprocess.Popen(
            [str(self.bin / "atlas-native-node"), "--config", str(self.root / f"{name}.json")],
            stdout=log, stderr=log)
        log.close()

    def alive(self, name):
        p = self.procs.get(name)
        return p is not None and p.poll() is None

    def kill(self, name, sig=signal.SIGKILL):
        p = self.procs.get(name)
        if p is not None and p.poll() is None:
            p.send_signal(sig)
            if sig in (signal.SIGKILL, signal.SIGTERM, signal.SIGINT):
                p.wait(timeout=30)

    def start_all(self, wait=True):
        for n in self.data + self.meta:
            if not self.alive(n):
                self.start(n)
        if wait:
            self.wait_ready()

    def stop_all(self, sig=signal.SIGKILL):
        # Signal everything first so that the processes die together.
        for n, p in self.procs.items():
            if p.poll() is None:
                p.send_signal(sig)
        for p in self.procs.values():
            p.wait(timeout=30)

    def wait_ready(self, names=None, timeout=60):
        for n in names or self.data + self.meta:
            wait_for(f"{n} /readyz",
                     lambda n=n: http("GET", self.url(n) + "/readyz", timeout=2)[0] == 200, timeout)
        self.wait_leader(timeout=timeout)

    # ---- API ---------------------------------------------------------------
    def url(self, name):
        return f"http://127.0.0.1:{self.http[name]}"

    @property
    def endpoints(self):
        return ",".join(self.url(m) for m in self.meta)

    def call(self, name, method, path, body=None, timeout=70):
        if isinstance(body, (dict, list)):
            body = json.dumps(body).encode()
        return http(method, self.url(name) + path, self.token, body, timeout=timeout)

    def status(self, name):
        code, body = self.call(name, "GET", "/v1/status", timeout=3)
        return json.loads(body) if code == 200 else None

    def leader(self, exclude=()):
        for m in self.meta:
            if m in exclude or not self.alive(m):
                continue
            s = self.status(m)
            if s and (s.get("metadata") or {}).get("role") == "leader":
                return m
        return None

    def wait_leader(self, exclude=(), timeout=60):
        return wait_for("a metadata leader", lambda: self.leader(exclude), timeout)

    def api(self, method, path, body=None, ok=(200, 201, 204), timeout=60):
        """A call to whichever node leads, retried through elections."""
        end = time.monotonic() + timeout
        while True:
            m = self.leader()
            if m:
                code, out = self.call(m, method, path, body)
                if code in ok:
                    return json.loads(out) if out[:1] in (b"{", b"[") else out
                if code not in (0, 421, 503):
                    raise RuntimeError(f"{method} {path} -> {code} {out[:300]!r}")
            if time.monotonic() > end:
                raise TimeoutError(f"{method} {path}: no success within {timeout}s")
            time.sleep(0.2)

    def create_fs(self, name, own=True, **kw):
        fs = self.api("POST", "/v1/fs", {"name": name, **kw})["id"]
        if own:
            self.chown_root(fs)
        return fs

    def chown_root(self, fs):
        """A new filesystem's root directory is root:root 0755; hand it to the test's user."""
        self.api("POST", f"/v1/fs/{fs}/inodes/1/attr", {"uid": os.getuid(), "gid": os.getgid()})

    # ---- mounts ------------------------------------------------------------
    def mount(self, fs, target, *extra, snapshot=None, sudo=False):
        target = Path(target)
        target.mkdir(parents=True, exist_ok=True)
        cmd = [str(self.bin / "atlas-native-mount"), "--endpoint", self.endpoints,
               "--token-file", str(self.token_file), "--fs", fs, *extra]
        if snapshot:
            cmd += ["--snapshot", snapshot]
        cmd.append(str(target))
        if sudo:
            cmd = ["sudo", *cmd]
        log_path = self.root / f"mount-{target.name}.log"
        log = open(log_path, "ab")
        p = subprocess.Popen(cmd, stdout=log, stderr=log)
        log.close()

        def mounted():
            if p.poll() is not None:
                raise RuntimeError(f"mount exited {p.returncode}: {log_path.read_text()[-2000:]}")
            with open("/proc/self/mountinfo") as f:
                return any(line.split()[4] == str(target) for line in f)

        wait_for(f"mount at {target}", mounted, 30)
        return p

    @staticmethod
    def unmount(target, proc=None, sudo=False):
        cmd = ["sudo", "umount", str(target)] if sudo else ["fusermount3", "-u", str(target)]
        for _ in range(50):
            if subprocess.run(cmd, capture_output=True).returncode == 0:
                break
            time.sleep(0.2)
        else:
            subprocess.run(["sudo", "umount", "-l", str(target)])
        if proc is not None:
            proc.wait(timeout=60)

    def tail_logs(self, lines=15):
        for f in sorted(self.root.glob("*.log")):
            text = f.read_text(errors="replace").splitlines()[-lines:]
            if text:
                print(f"----- {f.name}")
                print("\n".join(text))


class Results:
    """PASS/FAIL lines, one per check, and a non-zero exit if anything failed."""

    def __init__(self):
        self.failed = []
        self.passed = 0

    def ok(self, name, cond, detail=""):
        if cond:
            self.passed += 1
            print(f"PASS  {name}", flush=True)
        else:
            self.failed.append(name)
            print(f"FAIL  {name}  {detail}", flush=True)
        return cond

    def finish(self):
        print(f"\n{self.passed} passed, {len(self.failed)} failed")
        for n in self.failed:
            print(f"  FAILED: {n}")
        summary = os.environ.get("GITHUB_STEP_SUMMARY")
        if summary:
            with open(summary, "a") as f:
                f.write(f"`{Path(sys.argv[0]).name}`: {self.passed} passed, {len(self.failed)} failed\n\n")
                for n in self.failed:
                    f.write(f"- FAIL {n}\n")
        sys.exit(1 if self.failed else 0)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def serve(root, meta=3, data=3):
    c = Cluster(root, meta, data)
    c.start_all()
    env = {"ENDPOINTS": c.endpoints, "TOKEN_FILE": str(c.token_file),
           "LEADER_URL": c.url(c.wait_leader())}
    tmp = c.root / "env.tmp"
    tmp.write_text("".join(f"{k}={v}\n" for k, v in env.items()))
    tmp.rename(c.root / "env")
    stop = []
    signal.signal(signal.SIGTERM, lambda *_: stop.append(1))
    signal.signal(signal.SIGINT, lambda *_: stop.append(1))
    while not stop:
        time.sleep(0.5)
    c.stop_all()


if __name__ == "__main__":
    if len(sys.argv) >= 3 and sys.argv[1] == "serve":
        serve(sys.argv[2], *[int(x) for x in sys.argv[3:5]])
    else:
        sys.exit("usage: cluster.py serve DIR [meta] [data]")

#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""Fault tests on a multi-process atlas-native cluster, through a real FUSE mount.

Every file whose write, fsync, close (and rename) returned success is recorded with its SHA-256
and read back byte for byte through a fresh mount after the fault. Linux, /dev/fuse; the
full-disk scenarios mount throwaway ext4 images and need passwordless sudo.

  native_faults.py [scenario ...]      (default: all)
"""
import errno
import os
import random
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from pathlib import Path

from cluster import Cluster, Results, sha, wait_for

R = Results()
SIZES = [0, 1, 511, 4096, 65537, (1 << 20) - 1, 1 << 20, (1 << 20) + 7, 3 * (1 << 20) + 12345]


class Env:
    def __init__(self, name, meta=3, data=3, mount_args=(), **kw):
        self.dir = Path(tempfile.mkdtemp(prefix=f"atlas-{name}-"))
        self.c = Cluster(self.dir / "cluster", meta, data, **kw)
        self.c.start_all()
        self.fs = self.c.create_fs(name)
        self.mount_args = list(mount_args)
        self.mnt = self.dir / "mnt"
        self.proc = self.c.mount(self.fs, self.mnt, *self.mount_args)
        self.manifest = {}
        self.n = 0

    def write(self, rel, data):
        p = self.mnt / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        with open(p, "wb") as f:
            for i in range(0, len(data), 256 * 1024):
                f.write(data[i:i + 256 * 1024])
            f.flush()
            os.fsync(f.fileno())

    def put(self, rel, data):
        self.write(rel, data)
        self.manifest[rel] = sha(data)

    def fill(self, prefix, count, sizes=SIZES):
        for _ in range(count):
            self.n += 1
            self.put(f"{prefix}/f{self.n}", os.urandom(random.choice(sizes)))

    def remount(self):
        self.c.unmount(self.mnt, self.proc)
        self.proc = self.c.mount(self.fs, self.mnt, *self.mount_args)

    def verify(self, what):
        """Reads every acknowledged file through a fresh mount (no page cache)."""
        self.remount()
        bad = []
        for rel, want in self.manifest.items():
            try:
                got = sha((self.mnt / rel).read_bytes())
            except OSError as e:
                got = f"error {errno.errorcode.get(e.errno, e.errno)}"
            if got != want:
                bad.append((rel, got[:20]))
        return R.ok(f"{what}: {len(self.manifest)} acknowledged files read back byte for byte",
                    not bad and self.manifest, f"{len(bad)} differ, e.g. {bad[:3]}")

    def close(self, failed):
        if failed:
            self.c.tail_logs()
        try:
            self.c.unmount(self.mnt, self.proc)
        except Exception as e:  # noqa: BLE001 - cleanup
            print("unmount:", e)
        self.c.stop_all()


class Writer(threading.Thread):
    """Keeps writing new files and atomically replacing old ones until stopped."""

    def __init__(self, env):
        super().__init__(daemon=True)
        self.env, self.halt = env, threading.Event()
        self.errors, self.done, self.longest = [], 0, 0.0
        self.unknown = {}

    def run(self):
        env = self.env
        while not self.halt.is_set():
            env.n += 1
            data = os.urandom(random.choice(SIZES))
            # meta/ holds files whose links and xattrs a caller checks later: never replaced.
            old = [r for r in env.manifest if not r.startswith("meta/")]
            replace = bool(old) and random.random() < 0.25
            rel = random.choice(old) if replace else f"w/{env.n % 7}/f{env.n}"
            start = time.monotonic()
            try:
                if replace:
                    tmp = f"tmp/t{env.n}"
                    env.write(tmp, data)
                    self.unknown[rel] = sha(data)
                    os.replace(env.mnt / tmp, env.mnt / rel)
                    del self.unknown[rel]
                else:
                    env.write(rel, data)
                env.manifest[rel] = sha(data)
                self.done += 1
            except OSError as e:
                self.errors.append(f"{rel}: {errno.errorcode.get(e.errno, e.errno)} {e.strerror} "
                                  f"after {time.monotonic() - start:.1f}s")
                env.manifest.pop(rel, None)
                time.sleep(0.5)
            self.longest = max(self.longest, time.monotonic() - start)

    def finish(self):
        self.halt.set()
        self.join(timeout=180)
        if self.is_alive():
            raise RuntimeError("writer is stuck in a filesystem call")

    def progress(self, more=3, timeout=90):
        target = self.done + more
        try:
            wait_for(f"{more} more completed writes", lambda: self.done >= target, timeout)
        except TimeoutError as e:
            raise TimeoutError(f"{e}; {self.done} done, last errors: {self.errors[-3:]}") from None


def converged(c):
    def same():
        st = [c.status(m) for m in c.meta]
        if not all(st):
            return False
        idx = {(s["metadata"]["applied_index"], s["metadata"]["term"]) for s in st}
        leaders = [s for s in st if s["metadata"]["role"] == "leader"]
        return len(idx) == 1 and len(leaders) == 1
    try:
        return wait_for("metadata replicas to converge", same, 60)
    except TimeoutError:
        return False


def leader_kill(env):
    w = Writer(env)
    w.start()
    w.progress(5)
    for i in range(10):
        old = env.c.wait_leader()
        env.c.kill(old)
        env.c.wait_leader(exclude=(old,))
        w.progress(3)
        env.c.start(old)
        env.c.wait_ready([old])
        time.sleep(random.random())
    w.finish()
    R.ok(f"leader-kill: 10 SIGKILLs, {w.done} writes, no application error", not w.errors, w.errors[:5])
    R.ok("leader-kill: the three metadata replicas converge", converged(env.c))
    env.verify("leader-kill")


def hung_leader(env):
    w = Writer(env)
    w.start()
    w.progress(5)
    for _ in range(2):
        old = env.c.wait_leader()
        env.c.kill(old, signal.SIGSTOP)
        before = w.done
        time.sleep(25)
        moved = w.done - before
        env.c.kill(old, signal.SIGCONT)
        R.ok(f"hung-leader: writes went on while leader {old} was stopped 25 s ({moved} completed)", moved > 0,
             w.errors[-3:])
        w.progress(5)
    w.finish()
    R.ok(f"hung-leader: no application error (longest call {w.longest:.1f}s)", not w.errors, w.errors[:5])
    R.ok("hung-leader: replicas converge after SIGCONT", converged(env.c))
    env.verify("hung-leader")


def crash_all(env):
    w = Writer(env)
    w.start()
    w.progress(10)
    for i in range(6):
        time.sleep(random.uniform(0.2, 3))
        env.c.stop_all(signal.SIGKILL)
        time.sleep(1)
        env.c.start_all()
        w.progress(3)
    w.finish()
    R.ok(f"crash-all: 6 simultaneous SIGKILLs of all six processes, {w.done} writes, no application error",
         not w.errors, w.errors[:5])
    env.verify("crash-all")
    # Kill the mount client as well, then the cluster: only what was acknowledged is claimed.
    env.fill("last", 10)
    env.proc.kill()
    env.proc.wait()
    env.c.stop_all()
    subprocess.run(["fusermount3", "-u", "-z", str(env.mnt)], check=True)
    env.c.start_all()
    env.proc = env.c.mount(env.fs, env.mnt)
    env.verify("crash-all, mount client and cluster killed")


def rebuild_state(c):
    m = c.leader()
    s = c.status(m) if m else None
    return (s or {}).get("rebuild")


def node_loss(env):
    env.fill("before", 25)
    env.c.kill("d1")
    env.fill("degraded", 15)
    R.ok("node-loss: writes succeed with one of four data nodes gone", True)

    def repaired():
        m = env.c.leader()
        if not m:
            return False
        code, body = env.c.call(m, "POST", "/v1/repair")
        r = rebuild_state(env.c)
        return code == 200 and b'"unrecoverable":0' in body and r and r[0].get("degraded_extents") == 0

    try:
        wait_for("rebuild of d1's extents", repaired, 120, 2)
        R.ok("node-loss: lost replicas are rebuilt (degraded_extents 0)", True)
    except TimeoutError:
        R.ok("node-loss: lost replicas are rebuilt (degraded_extents 0)", False, rebuild_state(env.c))
    env.c.kill("d2")
    env.verify("node-loss, d1 and d2 gone after rebuild")
    env.c.kill("d3")
    env.verify("node-loss, only d4 left")
    for n in ("d1", "d2", "d3"):
        env.c.start(n)
    env.c.wait_ready()
    time.sleep(8)
    env.fill("after", 10)
    env.verify("node-loss, nodes returned")


def no_replicas(env):
    env.fill("before", 15)
    env.c.kill("d2")
    err = None
    try:
        env.write("refused/x", os.urandom(1 << 20))
    except OSError as e:
        err = e.errno
    R.ok("no-replicas: a write with 2 of 3 data nodes is refused, not acknowledged",
         err is not None, "write+fsync succeeded")
    print(f"      errno: {errno.errorcode.get(err, err)}")
    env.verify("no-replicas, reads with one data node down")
    env.c.start("d2")
    env.c.wait_ready(["d2"])

    def writable():
        try:
            env.write("again/x", b"x" * 4096)
            return True
        except OSError:
            return False

    R.ok("no-replicas: writes work again once the node returns", wait_for("writes", writable, 60, 2))
    env.fill("after", 5)
    env.verify("no-replicas, node returned")


def wiped_disk(env):
    env.fill("before", 25)
    env.c.kill("d2")
    shutil.rmtree(env.c.data_dirs["d2"])
    env.c.start("d2")
    env.c.wait_ready(["d2"])
    env.fill("wiped", 10)
    R.ok("wiped-disk: writes succeed with an empty replacement disk in d2 (spare node d4)", True)

    def rejoin():
        m = env.c.leader()
        code, body = env.c.call(m, "POST", "/v1/data-nodes/d2/devices/0/rejoin")
        print("      rejoin:", code, body[:300])
        return code == 200 and (code, body)

    try:
        _, body = wait_for("rejoin", rejoin, 30, 2)
        R.ok("wiped-disk: rejoin accepted and nothing unrecoverable",
             b'"unrecoverable":0' in body, body[:300])
    except TimeoutError as e:
        R.ok("wiped-disk: rejoin accepted", False, e)
    m = env.c.wait_leader()
    env.c.call(m, "POST", "/v1/repair", timeout=120)
    env.c.kill("d1")
    env.c.kill("d3")
    env.verify("wiped-disk, after rejoin with d1 and d3 gone")


def corrupt_replica(env):
    env.fill("data", 20, sizes=[65536, 1 << 20])
    env.c.kill("d1")
    files = [p for p in env.c.data_dirs["d1"].rglob("*.data") if p.stat().st_size]
    assert files, "no device file on d1"
    size = files[0].stat().st_size
    with open(files[0], "r+b") as f:
        for off in range(100, size, 40000):
            f.seek(off)
            b = f.read(1)
            f.seek(off)
            f.write(bytes([b[0] ^ 0xFF]))
    env.c.start("d1")
    env.c.wait_ready(["d1"])
    env.verify("corrupt-replica, one of three copies damaged on disk")
    m = env.c.wait_leader()
    code, body = env.c.call(m, "POST", "/v1/repair", timeout=120)
    R.ok("corrupt-replica: repair finds the damage and loses nothing",
         code == 200 and b'"unrecoverable":0' in body, (code, body[:300]))
    print("      repair:", body[:300])
    env.c.kill("d2")
    env.c.kill("d3")
    env.verify("corrupt-replica, only the repaired copy left")


# ---- full disks ------------------------------------------------------------

class Loops:
    """One small ext4 image per node, so a node's disk can really fill."""

    def __init__(self, names, mib):
        self.dir = Path(tempfile.mkdtemp(prefix="atlas-loops-"))
        self.dirs = {}
        for n in names:
            img, mnt = self.dir / f"{n}.img", self.dir / n
            subprocess.run(["truncate", "-s", f"{mib}M", str(img)], check=True)
            subprocess.run(["mkfs.ext4", "-q", "-F", "-m", "0", str(img)], check=True)
            mnt.mkdir()
            subprocess.run(["sudo", "mount", "-o", "loop", str(img), str(mnt)], check=True)
            subprocess.run(["sudo", "chown", f"{os.getuid()}:{os.getgid()}", str(mnt)], check=True)
            self.dirs[n] = mnt / "node"

    def ballast(self, name, leave=0):
        path = self.dirs[name].parent / "ballast"
        free = os.statvfs(path.parent)
        size = free.f_bavail * free.f_frsize - leave
        # ext4 keeps some "available" blocks back from fallocate: ask for less until it fits.
        while size > 1 << 20 and subprocess.run(["fallocate", "-l", str(size), str(path)],
                                                capture_output=True).returncode:
            size = size * 9 // 10
        # Whatever is still left, to the last block.
        with open(path, "ab", buffering=0) as f:
            try:
                while True:
                    f.write(b"\0" * 4096)
            except OSError:
                pass

    def free(self, name):
        (self.dirs[name].parent / "ballast").unlink(missing_ok=True)

    def close(self):
        for n in self.dirs:
            subprocess.run(["sudo", "umount", "-l", str(self.dirs[n].parent)])


def fill_until_error(env, prefix, limit=400, size=4 << 20):
    for i in range(limit):
        try:
            env.put(f"{prefix}/f{i}", os.urandom(size))
        except OSError as e:
            return i, e.errno
    return limit, None


def write_errno(env, rel, size=1 << 20):
    try:
        env.write(rel, os.urandom(size))
        return None
    except OSError as e:
        return e.errno


def name_of(e):
    return errno.errorcode.get(e, e)


def become_writable(env, rel, timeout=90):
    try:
        wait_for("writes to succeed again", lambda: write_errno(env, rel) is None, timeout, 3)
        return True
    except TimeoutError:
        return False


def full_data():
    loops = Loops(["d1", "d2", "d3"], 192)
    env = None
    before = len(R.failed)
    try:
        env = Env("full-data", data_dirs=loops.dirs)
        n, e = fill_until_error(env, "fill")
        R.ok(f"full-data: filling the data disks ends in ENOSPC (after {n} 4 MiB files)", e == errno.ENOSPC,
             f"got {name_of(e)}")
        env.verify("full-data, while full")
        follower = next(m for m in env.c.meta if m != env.c.wait_leader())
        env.c.kill(follower)
        got = [name_of(write_errno(env, f"down/{i}", 4 << 20)) for i in range(8)]
        R.ok("full-data: with one metadata follower down a full cluster still says ENOSPC",
             all(g == "ENOSPC" for g in got), got)
        env.c.start(follower)
        env.c.wait_ready([follower])
        got = [name_of(write_errno(env, f"up/{i}", 4 << 20)) for i in range(16)]
        R.ok("full-data: repeated writes to the full cluster all say ENOSPC",
             all(g == "ENOSPC" for g in got), got)
        env.c.stop_all()
        env.c.start_all()
        env.verify("full-data, whole cluster restarted while full")
        victims = list(env.manifest)[::2]
        failed = []
        for rel in victims:
            try:
                os.unlink(env.mnt / rel)
                del env.manifest[rel]
            except OSError as ex:
                failed.append((rel, name_of(ex.errno)))
        R.ok(f"full-data: deleting {len(victims)} files works on a full cluster", not failed, failed[:5])
        R.ok("full-data: writes succeed again after deletes", become_writable(env, "freed/x"))
        n, e = fill_until_error(env, "refill")
        R.ok(f"full-data: the freed space is usable again ({n} files) and ends in ENOSPC",
             n >= len(victims) // 2 and e == errno.ENOSPC, f"{n} files, {name_of(e)}")
        env.verify("full-data, refilled")
    finally:
        if env:
            env.close(len(R.failed) > before)
        loops.close()


def full_metadata():
    loops = Loops(["m1", "m2", "m3"], 128)
    env = None
    before = len(R.failed)
    try:
        env = Env("full-meta", data_dirs=loops.dirs)
        env.fill("before", 20)
        follower = next(m for m in env.c.meta if m != env.c.wait_leader())
        loops.ballast(follower)
        got = [name_of(write_errno(env, f"one/{i}")) for i in range(60)]
        R.ok(f"full-metadata: one full follower ({follower}) does not stop writes",
             all(g is None for g in got), [g for g in got if g][:5])
        old = env.c.wait_leader()
        loops.ballast(old)
        got = [name_of(write_errno(env, f"leader/{i}")) for i in range(40)]
        R.ok("full-metadata: a full leader and one full follower give ENOSPC or success, never another error",
             all(g in (None, "ENOSPC") for g in got), sorted({str(g) for g in got}))
        for m in env.c.meta:
            loops.ballast(m)
        got = [name_of(write_errno(env, f"all/{i}")) for i in range(12)]
        R.ok("full-metadata: with every metadata disk full, writes end in ENOSPC",
             got[-6:] == ["ENOSPC"] * 6, got)
        alive = {m: env.c.alive(m) for m in env.c.meta}
        print("      metadata processes alive:", alive)
        for m in env.c.meta:
            loops.free(m)
        for m in env.c.meta:
            env.c.kill(m)
            env.c.start(m)
        env.c.wait_ready()
        R.ok("full-metadata: after freeing space and restarting, writes succeed", become_writable(env, "freed/x"))
        env.fill("after", 10)
        R.ok("full-metadata: replicas converge", converged(env.c))
        env.verify("full-metadata")
        env.c.stop_all()
        env.c.start_all()
        env.verify("full-metadata, cold restart")
    finally:
        if env:
            env.close(len(R.failed) > before)
        loops.close()


def simple(fn, **kw):
    def run():
        before = len(R.failed)
        env = Env(fn.__name__.replace("_", "-"), **kw)
        failed = True
        try:
            fn(env)
            failed = len(R.failed) > before
        finally:
            env.close(failed)
    return run


SCENARIOS = {
    "leader-kill": simple(leader_kill),
    "hung-leader": simple(hung_leader),
    "crash-all": simple(crash_all),
    "node-loss": simple(node_loss, data=4),
    "no-replicas": simple(no_replicas, mount_args=("--retry-secs", "10")),
    "wiped-disk": simple(wiped_disk, data=4),
    "corrupt-replica": simple(corrupt_replica),
    "full-data": full_data,
    "full-metadata": full_metadata,
}

if __name__ == "__main__":
    for name in sys.argv[1:] or SCENARIOS:
        print(f"\n===== {name}", flush=True)
        try:
            SCENARIOS[name]()
        except Exception:  # noqa: BLE001 - one scenario must not hide the others
            traceback.print_exc()
            R.ok(f"{name}: scenario ran to the end", False, "exception above")
    R.finish()

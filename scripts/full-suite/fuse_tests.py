#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""FUSE mounts of an atlas-native filesystem: pjdfstest (as root), git clone + fsck,
snapshot and clone isolation, fio data verification, random operations against a shadow copy,
and close-to-open consistency between two mounts. $PJDFSTEST is a built pjdfstest checkout."""
import errno
import os
import random
import re
import shutil
import subprocess
import tempfile
import traceback
from pathlib import Path

from cluster import Cluster, Results, sha

R = Results()
SUITES = ["unlink", "mkdir", "rmdir", "rename", "link", "symlink", "mknod", "mkfifo", "truncate",
          "chmod", "chown", "open"]
REPO = Path(__file__).resolve().parents[2]


def sh(*args, **kw):
    p = subprocess.run(args, capture_output=True, text=True, **kw)
    if p.returncode:
        raise RuntimeError(f"{' '.join(map(str, args))} -> {p.returncode}\n{p.stdout[-2000:]}\n{p.stderr[-2000:]}")
    return p.stdout


def pjdfstest(c, root):
    suite_dir = Path(os.environ["PJDFSTEST"]).resolve()
    fs = c.create_fs("pjd", own=False)
    mnt = root / "pjd"
    p = c.mount(fs, mnt, "--allow-other", sudo=True)
    try:
        subprocess.run(["sudo", "chmod", "755", str(mnt)], check=True)

        def prove(names):
            dirs = [str(suite_dir / "tests" / n) for n in names]
            r = subprocess.run(["sudo", "prove", "-r", *dirs], cwd=mnt, capture_output=True, text=True,
                               timeout=3600)
            m = re.search(r"Tests=(\d+)", r.stdout)
            return r, int(m.group(1)) if m else 0

        r, n = prove(SUITES)
        R.ok(f"pjdfstest, the 12 documented suites: {n} tests all pass", r.returncode == 0 and n >= 8000,
             r.stdout[-3000:])
        others = sorted(d.name for d in (suite_dir / "tests").iterdir() if d.is_dir() and d.name not in SUITES)
        for name in others:
            r, n = prove([name])
            R.ok(f"pjdfstest, suite not in the docs' list: {name} ({n} tests)", r.returncode == 0,
                 r.stdout[-1500:])
    finally:
        c.unmount(mnt, p, sudo=True)


def git_clone(c, root):
    fs = c.create_fs("git")
    mnt = root / "git"
    p = c.mount(fs, mnt)
    try:
        sh("git", "clone", "-q", "--no-local", str(REPO), str(mnt / "repo"), timeout=900)
        sh("git", "-C", str(mnt / "repo"), "fsck", "--full", "--strict", timeout=900)
        R.ok("git clone onto the mount and git fsck --full --strict", True)
        c.unmount(mnt, p)
        p = c.mount(fs, mnt)
        sh("git", "-C", str(mnt / "repo"), "fsck", "--full", "--strict", timeout=900)
        dirty = sh("git", "-C", str(mnt / "repo"), "status", "--porcelain", timeout=900)
        R.ok("after a remount: fsck passes and the work tree is clean", not dirty.strip(), dirty[:1000])
        sh("git", "-C", str(mnt / "repo"), "gc", "-q", "--aggressive", "--prune=now", timeout=900)
        sh("git", "-C", str(mnt / "repo"), "fsck", "--full", "--strict", timeout=900)
        R.ok("git gc (repack, rename, unlink) and fsck again", True)
        shutil.rmtree(mnt / "repo")
        R.ok("rm -rf of the clone leaves the mount empty", not os.listdir(mnt), os.listdir(mnt))
    finally:
        c.unmount(mnt, p)


def tree(path):
    out = {}
    for f in sorted(Path(path).rglob("*")):
        rel = str(f.relative_to(path))
        if f.is_symlink():
            out[rel] = "-> " + os.readlink(f)
        elif f.is_file():
            out[rel] = sha(f.read_bytes())
        else:
            out[rel] = "dir"
    return out


def isolation(c, root):
    fs = c.create_fs("iso")
    mnt, snap, clone = root / "iso", root / "iso-snap", root / "iso-clone"
    p = c.mount(fs, mnt)
    (mnt / "d" / "e").mkdir(parents=True)
    for i, size in enumerate([0, 10, 4096, 1 << 20, (3 << 20) + 5]):
        (mnt / "d" / f"f{i}").write_bytes(os.urandom(size))
    os.symlink("d/f1", mnt / "ln")
    before = tree(mnt)
    c.unmount(mnt, p)
    sid = c.api("POST", f"/v1/fs/{fs}/snapshots", {"name": "s1"})["id"]
    p = c.mount(fs, mnt)
    ps = c.mount(fs, snap, snapshot=sid)
    with open(mnt / "d" / "f4", "r+b") as f:
        f.seek(1 << 20)
        f.write(os.urandom(100))
    os.truncate(mnt / "d" / "f3", 17)
    with open(mnt / "d" / "f2", "ab") as f:
        f.write(b"more" * 1000)
    (mnt / "d" / "f1").unlink()
    (mnt / "d" / "new").write_bytes(b"new")
    R.ok("the snapshot mount is unchanged while the source is overwritten, truncated and extended",
         tree(snap) == before, set(tree(snap).items()) ^ set(before.items()))
    refused = []
    for op in (lambda: (snap / "x").write_bytes(b"x"), lambda: (snap / "d" / "f4").unlink(),
               lambda: os.truncate(snap / "d" / "f4", 0), lambda: (snap / "d" / "z").mkdir()):
        try:
            op()
            refused.append("succeeded")
        except OSError as e:
            refused.append(errno.errorcode.get(e.errno))
    R.ok("writes to the snapshot mount fail with EROFS", set(refused) == {"EROFS"}, refused)
    changed = tree(mnt)
    cid = c.api("POST", f"/v1/fs-snapshots/{sid}/clone", {"name": "c1"})["id"]
    pc = c.mount(cid, clone)
    R.ok("a clone starts as the snapshot", tree(clone) == before)
    (clone / "d" / "f4").write_bytes(b"clone only")
    (clone / "d" / "f0").unlink()
    R.ok("writes to the clone reach neither the source nor the snapshot",
         tree(mnt) == changed and tree(snap) == before)
    c.unmount(snap, ps)
    c.unmount(mnt, p)
    c.api("DELETE", f"/v1/fs/{fs}")
    c.api("DELETE", f"/v1/fs-snapshots/{sid}")
    c.api("POST", "/v1/gc")
    c.unmount(clone, pc)
    pc = c.mount(cid, clone)
    R.ok("the clone survives deleting the source and the snapshot, then GC",
         (clone / "d" / "f3").stat().st_size == 1 << 20 and sha((clone / "d" / "f3").read_bytes()) == before["d/f3"])
    c.unmount(clone, pc)


def fio(c, root, label, *mount_args):
    fs = c.create_fs("fio-" + label)
    mnt = root / ("fio-" + label)
    p = c.mount(fs, mnt, *mount_args)
    try:
        base = ["fio", f"--directory={mnt}", "--verify=sha256", "--verify_fatal=1", "--group_reporting",
                "--end_fsync=1", "--ioengine=psync"]
        for name, extra in [("randwrite-mixed", ["--rw=randwrite", "--bsrange=512-2m", "--size=64m", "--numjobs=4"]),
                            ("randrw", ["--rw=randrw", "--bs=4k", "--size=8m", "--numjobs=4", "--verify_backlog=64"]),
                            ("write-fsync", ["--rw=write", "--bs=128k", "--size=64m", "--fsync=16", "--numjobs=2"])]:
            r = subprocess.run([*base, f"--name={name}", *extra], capture_output=True, text=True, timeout=1800)
            R.ok(f"fio {name} with sha256 verify ({label})", r.returncode == 0,
                 (r.stderr or r.stdout)[-1500:])
        # Read the writers' data again through a fresh mount.
        c.unmount(mnt, p)
        p = c.mount(fs, mnt, *mount_args)
        r = subprocess.run([*base, "--name=write-fsync", "--rw=write", "--bs=128k", "--size=64m", "--numjobs=2",
                            "--verify_only=1"], capture_output=True, text=True, timeout=1800)
        R.ok(f"fio verify again after a remount ({label})", r.returncode == 0, (r.stderr or r.stdout)[-1500:])
    finally:
        c.unmount(mnt, p)


def shadow(c, root, label, *mount_args, ops=4000):
    seed = random.randrange(1 << 30)
    rng = random.Random(seed)
    fs = c.create_fs("shadow-" + label)
    mnt, ref = root / ("shadow-" + label), root / ("ref-" + label)
    ref.mkdir()
    p = c.mount(fs, mnt, *mount_args)
    names = [f"f{i}" for i in range(6)]
    history = []
    bad = None
    try:
        for i in range(ops):
            n = rng.choice(names)
            a, b = mnt / n, ref / n
            op = rng.choice(["write", "write", "write", "read", "read", "truncate", "rename", "unlink",
                             "stat", "append", "reopen"])
            off, ln = rng.randrange(0, 5 << 20), rng.choice([1, 100, 4096, 70000, 1 << 20])
            history.append((i, op, n, off, ln))
            if op in ("write", "append"):
                data = rng.randbytes(ln)
                for t in (a, b):
                    fd = os.open(t, os.O_WRONLY | os.O_CREAT | (os.O_APPEND if op == "append" else 0), 0o644)
                    os.write(fd, data) if op == "append" else os.pwrite(fd, data, off)
                    os.close(fd)
            elif not b.exists():
                continue
            elif op == "read":
                got = []
                for t in (a, b):
                    fd = os.open(t, os.O_RDONLY)
                    got.append(os.pread(fd, ln, off))
                    os.close(fd)
                if got[0] != got[1]:
                    bad = f"read differs at op {i}"
                    break
            elif op == "truncate":
                os.truncate(a, off)
                os.truncate(b, off)
            elif op == "rename":
                m = rng.choice(names)
                os.replace(a, mnt / m)
                os.replace(b, ref / m)
            elif op == "unlink":
                a.unlink()
                b.unlink()
            elif op == "stat" and a.stat().st_size != b.stat().st_size:
                bad = f"size differs at op {i}: {a.stat().st_size} != {b.stat().st_size}"
                break
            elif op == "reopen" and rng.random() < 0.05:
                c.unmount(mnt, p)
                p = c.mount(fs, mnt, *mount_args)
        if not bad:
            c.unmount(mnt, p)
            p = c.mount(fs, mnt, *mount_args)
            if tree(mnt) != tree(ref):
                bad = f"final trees differ: {set(tree(mnt).items()) ^ set(tree(ref).items())}"
        R.ok(f"{ops} random file operations match a local shadow copy ({label}, seed {seed})", not bad,
             f"{bad}; last ops {history[-8:]}")
    finally:
        c.unmount(mnt, p)


def two_mounts(c, root, label, *mount_args):
    fs = c.create_fs("two-" + label)
    a, b = root / ("a-" + label), root / ("b-" + label)
    pa, pb = c.mount(fs, a, *mount_args), c.mount(fs, b, *mount_args)
    stale = []

    def check(path, want, i):
        try:
            if path.read_bytes() != want:
                stale.append((i, path.name, "old content"))
        except OSError as e:
            stale.append((i, path.name, errno.errorcode.get(e.errno, e.errno)))

    try:
        for i in range(150):
            w, r = (a, b) if i % 2 else (b, a)
            data = os.urandom(random.choice([1, 5000, 1 << 20]))
            (w / "shared").write_bytes(data)
            check(r / "shared", data, i)
            tmp = w / "t"
            tmp.write_bytes(data[::-1])
            os.replace(tmp, w / "renamed")
            check(r / "renamed", data[::-1], i)
        R.ok(f"close-to-open consistency between two mounts, 150 rounds ({label})", not stale, stale[:10])
    finally:
        c.unmount(a, pa)
        c.unmount(b, pb)


def main(root):
    c = Cluster(root / "cluster")
    c.start_all()
    before = 0
    try:
        for name, fn in [("pjdfstest", lambda: pjdfstest(c, root)),
                         ("git", lambda: git_clone(c, root)),
                         ("isolation", lambda: isolation(c, root)),
                         ("fio", lambda: fio(c, root, "default")),
                         ("fio-direct", lambda: fio(c, root, "direct-reads", "--direct-reads")),
                         ("shadow", lambda: shadow(c, root, "default")),
                         ("shadow-leases", lambda: shadow(c, root, "cache-leases", "--cache-leases")),
                         ("shadow-keep", lambda: shadow(c, root, "keep-cache", "--keep-cache")),
                         ("two", lambda: two_mounts(c, root, "default")),
                         ("two-leases", lambda: two_mounts(c, root, "cache-leases", "--cache-leases"))]:
            print(f"\n===== {name}", flush=True)
            try:
                fn()
            except Exception:  # noqa: BLE001
                traceback.print_exc()
                R.ok(f"{name}: ran to the end", False, "exception above")
        before = len(R.failed)
    finally:
        if before:
            c.tail_logs()
        c.stop_all()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="atlas-fuse-", ignore_cleanup_errors=True) as d:
        os.chmod(d, 0o755)
        main(Path(d))
    R.finish()

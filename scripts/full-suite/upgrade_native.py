#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""Rolling upgrade and rolling downgrade of an atlas-native cluster with data on it, under a
live FUSE mount. $OLD_BIN holds the release's atlas-native-node and atlas-native-mount."""
import os
import shutil
import signal
import tempfile
import traceback
from pathlib import Path

from cluster import BIN, sha
from native_faults import R, Env, Writer, converged

OLD = Path(os.environ["OLD_BIN"]).resolve()


def roll(c, bin_dir, writer, what):
    order = list(c.data) + sorted(c.meta, key=lambda m: m == c.leader())
    for n in order:
        c.kill(n, signal.SIGTERM)
        c.bin = bin_dir
        try:
            c.start(n)
            c.wait_ready([n], timeout=60)
        except Exception as e:  # noqa: BLE001
            R.ok(f"{what}: {n} starts on the other build", False, e)
            raise
        writer.progress(3)
    R.ok(f"{what}: every node restarted on the other build, writes going on", True)


def block_volume(c):
    vid = c.api("POST", "/v1/volumes", {"name": "blk", "size_bytes": 8 << 20})["id"]
    payload = os.urandom((2 << 20) + 99)
    c.api("PUT", f"/v1/volumes/{vid}/data?offset=777", payload)
    sid = c.api("POST", f"/v1/volumes/{vid}/snapshots", {"name": "blk-snap"})["id"]
    return vid, sid, payload


def check_extras(env, what, extras):
    vid, sid, payload, fs_snap, frozen = extras
    c = env.c
    got = c.api("GET", f"/v1/volumes/{vid}/data?offset=777&len={len(payload)}")
    snap = c.api("GET", f"/v1/snapshots/{sid}/data?offset=777&len={len(payload)}")
    R.ok(f"{what}: block volume and its snapshot read back", got == payload and snap == payload)
    mnt = env.dir / "snap"
    p = c.mount(env.fs, mnt, snapshot=fs_snap)
    try:
        bad = [rel for rel, want in frozen.items() if sha((mnt / rel).read_bytes()) != want]
        R.ok(f"{what}: the filesystem snapshot holds its {len(frozen)} files", not bad, bad[:3])
    finally:
        c.unmount(mnt, p)
    R.ok(f"{what}: symlink, hard link and xattr survive",
         os.readlink(env.mnt / "meta" / "sym") == "target" and (env.mnt / "meta" / "hard").stat().st_nlink == 2
         and os.getxattr(env.mnt / "meta" / "target", "user.k") == b"v")


def main():
    env = None
    try:
        # The release builds start the cluster and the mount.
        os.environ["PATH"] = f"{OLD}:{os.environ['PATH']}"
        import cluster
        cluster.BIN = OLD
        env = Env("upgrade-native")
        env.fill("old", 40)
        env.write("meta/target", b"hello")
        os.symlink("target", env.mnt / "meta" / "sym")
        os.link(env.mnt / "meta" / "target", env.mnt / "meta" / "hard")
        os.setxattr(env.mnt / "meta" / "target", "user.k", b"v")
        env.manifest["meta/target"] = sha(b"hello")
        frozen = dict(env.manifest)
        fs_snap = env.c.api("POST", f"/v1/fs/{env.fs}/snapshots", {"name": "old-snap"})["id"]
        extras = (*block_volume(env.c), fs_snap, frozen)
        env.verify("release cluster, release mount")
        check_extras(env, "release", extras)

        w = Writer(env)
        w.start()
        roll(env.c, BIN, w, "upgrade")
        w.finish()
        R.ok(f"upgrade: no application error during the rolling upgrade ({w.done} writes)", not w.errors, w.errors[:5])
        env.verify("upgraded cluster, old mount")
        env.c.bin = BIN
        env.remount()
        env.fill("new", 20)
        env.verify("upgraded cluster, new mount")
        check_extras(env, "upgraded", extras)
        R.ok("upgrade: replicas converge", converged(env.c))
        env.c.stop_all()
        env.c.start_all()
        env.verify("upgraded cluster after a cold restart")

        w = Writer(env)
        w.start()
        roll(env.c, OLD, w, "rollback")
        w.finish()
        R.ok(f"rollback: no application error during the rolling downgrade ({w.done} writes)", not w.errors, w.errors[:5])
        env.c.bin = OLD
        env.remount()
        env.verify("rolled-back cluster, release mount, files written by both builds")
        check_extras(env, "rolled back", extras)
        env.c.stop_all()
        env.c.start_all()
        env.verify("rolled-back cluster after a cold restart")
        R.ok("rollback: replicas converge", converged(env.c))
    except Exception:  # noqa: BLE001
        traceback.print_exc()
        R.ok("native upgrade/rollback ran to the end", False, "exception above")
    finally:
        if env:
            env.close(bool(R.failed))


if __name__ == "__main__":
    main()
    R.finish()

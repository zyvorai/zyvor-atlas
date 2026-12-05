#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""End to end with real binaries: atlasctl -> atlas-gateway (auth on, native driver in real mode)
-> a 3+3 atlas-native cluster -> atlas-native-mount. $DATABASE_URL selects Postgres."""
import json
import os
import subprocess
import tempfile
import traceback
from pathlib import Path

from cluster import BIN, Cluster, Results, wait_for
from gateway import Auth, Gateway

R = Results()


def ctl(g, *args, expect=0):
    env = {**os.environ, "ATLAS_TOKEN": g.token, "ATLAS_BASE_URL": g.base}
    p = subprocess.run([str(BIN / "atlasctl"), *args], env=env, capture_output=True, text=True, timeout=120)
    if expect is not None and p.returncode != expect:
        raise RuntimeError(f"atlasctl {' '.join(args)} -> {p.returncode}\n{p.stdout[:600]}\n{p.stderr[:600]}")
    try:
        return json.loads(p.stdout)
    except ValueError:
        return p.stdout


def data(g, vid, offset, length):
    code, out = g.raw("GET", f"/volumes/{vid}/data?offset={offset}&len={length}")
    assert code == 200, (code, out)
    return out if isinstance(out, bytes) else json.dumps(out).encode()


def main(root):
    c = Cluster(root / "cluster")
    c.start_all()
    auth = Auth()
    g = Gateway(root / "gw", auth, binary=BIN / "atlas-gateway", database_url=os.environ.get("DATABASE_URL"),
                env={"ATLAS_NATIVE_ENABLE": "1", "ATLAS_NATIVE_DRIVER_MODE": "real",
                     "ATLAS_NATIVE_ENDPOINTS": c.endpoints, "ATLAS_NATIVE_TOKEN_FILE": str(c.token_file),
                     "ATLAS_MONITOR_INTERVAL_SECS": "5"})
    try:
        g.start()
        run(c, g, root)
    except Exception:
        traceback.print_exc()
        R.ok("gateway-native ran to the end", False, "exception above")
        print(g.logs()[-4000:])
        c.tail_logs()
    finally:
        g.stop()
        c.stop_all()


def run(c, g, root):
    code, _ = g.raw("GET", "/volumes", token="")
    R.ok("an unauthenticated list is refused (401)", code == 401, code)
    code, _ = g.raw("POST", "/auth/login", {"username": "admin", "password": "not-the-password"}, token="")
    R.ok("a wrong password is refused (401)", code == 401, code)
    backends = ctl(g, "backends")
    R.ok("atlasctl lists bkd_native", "bkd_native" in json.dumps(backends), backends)
    health = ctl(g, "native-health")
    R.ok("atlasctl native-health answers", isinstance(health, dict), health)

    # -- block volume
    vid = ctl(g, "create-volume", "e2e-block", "--size-gib", "1", "--backend", "bkd_native")["volume_id"]
    payload = os.urandom(3 * (1 << 20) + 321)
    code, out = g.raw("PUT", f"/volumes/{vid}/data?offset=4090", payload)
    R.ok("write 3 MiB through the gateway data route", code == 204, (code, out))
    R.ok("read it back byte for byte", data(g, vid, 4090, len(payload)) == payload)
    nid = vid[len("vol_native_"):]
    R.ok("the node serves the same bytes",
         c.api("GET", f"/v1/volumes/{nid}/data?offset=4090&len={len(payload)}") == payload)
    sid = ctl(g, "snapshot-volume", vid, "--name", "before")["snapshot_id"]
    g.req("PUT", f"/volumes/{vid}/data?offset=4090", os.urandom(len(payload)))
    clone = ctl(g, "clone-snapshot", sid, "--name", "e2e-clone")["volume_id"]
    R.ok("a clone of the snapshot has the original bytes", data(g, clone, 4090, len(payload)) == payload)
    restored = ctl(g, "restore-snapshot", sid, "--name", "e2e-restored")["volume_id"]
    R.ok("a restore of the snapshot has the original bytes", data(g, restored, 4090, len(payload)) == payload)
    R.ok("the source keeps its new bytes", data(g, vid, 4090, len(payload)) != payload)
    code, out = g.raw("POST", f"/volumes/{vid}/expand", {"new_size_bytes": 2 << 30})
    size = g.req("GET", f"/volumes/{vid}")["size_bytes"]
    R.ok("expand to 2 GiB", code == 200 and size == 2 << 30, (code, out, size))
    ctl(g, "delete-snapshot", sid, expect=1)
    R.ok("a snapshot with dependents is not deleted without --force", True)
    ctl(g, "delete-volume", vid, "--yes", expect=1)
    R.ok("a volume with snapshots is not deleted", True)
    ctl(g, "lock-snapshot", sid, "--retain-secs", "25")
    ctl(g, "delete-snapshot", sid, "--force", expect=1)
    R.ok("a retention-locked snapshot survives delete --force", True)

    # -- filesystem volume through FUSE
    fsv = ctl(g, "create-volume", "e2e-fs", "--kind", "filesystem", "--backend", "bkd_native")["volume_id"]
    fsid = fsv[len("vol_native_fs_"):]
    c.chown_root(fsid)
    mnt = root / "mnt"
    p = c.mount(fsid, mnt)
    original = os.urandom(2 << 20)
    (mnt / "dir").mkdir()
    (mnt / "dir" / "a.bin").write_bytes(original)
    os.symlink("dir/a.bin", mnt / "link")
    c.unmount(mnt, p)
    fsnap = ctl(g, "snapshot-volume", fsv, "--name", "fs-before")["snapshot_id"]
    p = c.mount(fsid, mnt)
    (mnt / "dir" / "a.bin").write_bytes(b"changed")
    c.unmount(mnt, p)
    fclone = ctl(g, "clone-snapshot", fsnap, "--name", "e2e-fs-clone")["volume_id"]
    p = c.mount(fclone[len("vol_native_fs_"):], mnt)
    R.ok("a filesystem clone has the snapshot's files",
         (mnt / "dir" / "a.bin").read_bytes() == original and os.readlink(mnt / "link") == "dir/a.bin")
    c.unmount(mnt, p)

    # -- tenants
    g.req("POST", "/volumes", {"tenant_id": "acme", "name": "acme-only", "size_bytes": 1 << 20,
                               "kubernetes": {"backend_id": "bkd_native"}})
    other = g.mint("other", "operator", "globex")
    code, vols = g.raw("GET", "/volumes", token=other)
    R.ok("another tenant's token sees none of acme's or the default tenant's volumes",
         code == 200 and "acme-only" not in json.dumps(vols) and vid not in json.dumps(vols), (code, vols))
    code, _ = g.raw("GET", f"/volumes/{vid}/data?offset=0&len=16", token=other)
    R.ok("another tenant cannot read volume data", code in (403, 404), code)
    viewer = g.mint("ro", "viewer")
    code, _ = g.raw("POST", "/volumes", {"tenant_id": "acme", "name": "nope", "size_bytes": 1 << 20,
                                         "kubernetes": {"backend_id": "bkd_native"}}, token=viewer)
    R.ok("a viewer cannot create a volume (403)", code == 403, code)
    audit = g.req("GET", "/audit")
    R.ok("the audit log records the volume writes", "volume" in json.dumps(audit))

    # -- failures under the gateway
    leader = c.wait_leader()
    c.kill(leader)
    after = ctl(g, "create-volume", "after-failover", "--size-gib", "1", "--backend", "bkd_native")
    R.ok("create works right after the metadata leader is killed", "volume_id" in after, after)
    R.ok("data reads work after the leader is killed", data(g, clone, 4090, len(payload)) == payload)
    c.start(leader)
    c.wait_ready([leader])
    c.stop_all()
    code, out = g.raw("POST", "/volumes", {"tenant_id": "acme", "name": "while-down", "size_bytes": 1 << 20,
                                           "kubernetes": {"backend_id": "bkd_native"}}, timeout=120)
    R.ok("create with the whole cluster down is an error, not a success", code >= 500, (code, out))
    code, vols = g.raw("GET", "/volumes")
    R.ok("and leaves no phantom volume", "while-down" not in json.dumps(vols), vols)
    R.ok("the gateway stays healthy", g.raw("GET", "/health")[0] == 200)
    c.start_all()
    g.stop()
    g.start()
    R.ok("data survives a cluster and gateway restart", data(g, restored, 4090, len(payload)) == payload)

    # -- teardown through the API
    import time
    time.sleep(26)  # the retention lock
    for v in (clone, restored):
        ctl(g, "delete-volume", v, "--yes")
    ctl(g, "delete-snapshot", sid, "--force")
    ctl(g, "delete-volume", fclone, "--yes")
    ctl(g, "delete-snapshot", fsnap, "--force")
    ctl(g, "delete-volume", vid, "--yes")
    ctl(g, "delete-volume", fsv, "--yes")
    ctl(g, "delete-volume", after["volume_id"], "--yes")
    left = [v for v in g.req("GET", "/volumes") if v["id"].startswith("vol_native_") and "acme" not in v["name"]]
    R.ok("everything created is gone from the gateway", not left, [v["id"] for v in left])
    nodes = (c.api("GET", "/v1/volumes"), c.api("GET", "/v1/fs"), c.api("GET", "/v1/fs-snapshots"))
    R.ok("and from the nodes", "e2e-" not in str(nodes), nodes)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="atlas-gwn-") as d:
        main(Path(d))
    R.finish()

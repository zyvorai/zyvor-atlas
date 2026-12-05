#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""Upgrade and rollback of the gateway database: a published release image writes state, this
tree's gateway opens it, then the release image is started again (rollback).

  upgrade_gateway.py <old image> sqlite|postgres
  (postgres: $PG_ADMIN_URL, an admin connection; a fresh database is created on it)
"""
import os
import shutil
import subprocess
import sys
import tempfile
import traceback
import uuid
from pathlib import Path

from cluster import BIN, Results
from gateway import Auth, Gateway

R = Results()
USER, USER_PASSWORD = "upgrade-operator", "Upgrade-" + uuid.uuid4().hex[:16]

# Listings compared before and after: path -> fields that identify a record and must not change.
LISTINGS = {
    "/volumes": ("id", "name", "size_bytes", "kind", "tenant_id"),
    "/snapshots": ("id", "name", "volume_id"),
    "/auth/users": ("username", "role", "tenant_id"),
    "/databridge/sources": ("id", "name", "kind"),
    "/databridge/plans": ("id", "name", "source_id"),
    "/dr/peers": ("id", "name"),
    "/tenants": ("id", "name"),
    "/policies": ("id", "name"),
    "/backends": ("id", "backend_type"),
    "/jobs": ("id", "state"),
}


def rows(body):
    if isinstance(body, dict):
        body = next((v for v in body.values() if isinstance(v, list)), [])
    return body if isinstance(body, list) else []


def snapshot_state(g):
    state = {}
    for path, fields in LISTINGS.items():
        code, body = g.raw("GET", path)
        if code == 200:
            state[path] = sorted(tuple(str(r.get(f)) for f in fields) for r in rows(body) if isinstance(r, dict))
    code, audit = g.raw("GET", "/audit")
    state["audit"] = sorted(str(r.get("id")) for r in rows(audit)) if code == 200 else []
    return state


def missing(before, after):
    return {k: sorted(set(v) - set(after.get(k, [])))[:4] for k, v in before.items()
            if k != "audit" and set(v) - set(after.get(k, []))}


def attempt(g, seeded, what, method, path, body=None):
    code, out = g.raw(method, path, body)
    if code in (200, 201, 202, 204):
        seeded.append(what)
        if isinstance(out, dict) and out.get("job_id"):
            g.wait_job(out["job_id"])
        return out
    print(f"      not seeded: {what} ({code} {str(out)[:160]})")
    return None


def seed(g):
    done = []
    attempt(g, done, "console user", "POST", "/auth/users",
            {"username": USER, "password": USER_PASSWORD, "role": "operator"})
    src = attempt(g, done, "databridge source", "POST", "/databridge/sources",
                  {"name": "up-pg", "kind": "postgres", "cloud": "rds", "driver_mode": "fake"})
    if src and src.get("id"):
        attempt(g, done, "databridge discover job", "POST", f"/databridge/sources/{src['id']}/discover", {})
        plan = attempt(g, done, "databridge plan", "POST", "/databridge/plans",
                       {"name": "up-plan", "source_id": src["id"]})
        if plan and plan.get("id"):
            attempt(g, done, "databridge assess", "POST", f"/databridge/plans/{plan['id']}/assess", {})
    attempt(g, done, "dr peer", "POST", "/dr/peers",
            {"name": "up-peer", "cluster_fsid": "up-fsid", "direction": "rx-tx", "secret_ref": "up-secret"})
    vol = attempt(g, done, "native volume", "POST", "/volumes",
                  {"tenant_id": "acme", "name": "up-vol", "size_bytes": 1 << 20,
                   "kubernetes": {"backend_id": "bkd_native"}})
    if vol and vol.get("volume_id"):
        attempt(g, done, "native snapshot", "POST", f"/volumes/{vol['volume_id']}/snapshots", {"name": "up-snap"})
        attempt(g, done, "volume label", "PUT", f"/volumes/{vol['volume_id']}/labels", {"app": "upgrade"})
    attempt(g, done, "rbd image", "POST", "/rbd-images", {"name": "up-img", "size_bytes": 1 << 30})
    attempt(g, done, "alert evaluation", "POST", "/alerts/evaluate", {})
    return done, vol and vol.get("volume_id")


def pg_tool(root, *args):
    """pg_dump/pg_restore of the server's own major version: a newer client writes settings an
    older server refuses."""
    subprocess.run(["docker", "run", "--rm", "--network", "host", "-v", f"{root}:/work",
                    "postgres:16-alpine", *args], check=True)


def main(old_image, db, root):
    auth = Auth()
    url = None
    if db == "postgres":
        admin = os.environ["PG_ADMIN_URL"]
        name = "up_" + uuid.uuid4().hex[:10]
        subprocess.run(["psql", admin, "-qc", f"CREATE DATABASE {name}"], check=True)
        url = admin.rsplit("/", 1)[0] + "/" + name
    extra = {"ATLAS_NATIVE_ENABLE": "1", "ATLAS_NATIVE_DRIVER_MODE": "fake"}
    old = Gateway(root / "state", auth, image=old_image, database_url=url, env=extra)
    new = Gateway(root / "state", auth, binary=BIN / "atlas-gateway", database_url=url, env=extra)
    label = f"{old_image.rsplit(':', 1)[1]} -> this tree ({db})"
    try:
        old.start()
        print("      old version:", old.raw("GET", "/version")[1])
        seeded, vid = seed(old)
        print("      seeded:", ", ".join(seeded))
        R.ok(f"{label}: the release image starts and takes writes", "console user" in seeded, seeded)
        service = old.mint("upgrade-service", "operator")
        revoked = old.req("POST", "/auth/tokens", {"subject": "to-revoke", "role": "viewer", "ttl_secs": 3600})
        old.req("POST", f"/auth/tokens/{revoked['jti']}/revoke", {})
        _, login = old.raw("POST", "/auth/login", {"username": USER, "password": USER_PASSWORD}, token="")
        session = login.get("token") if isinstance(login, dict) else None
        before = snapshot_state(old)
        old.stop()
        backup = root / "backup"
        if db == "sqlite":
            shutil.copytree(root / "state" / "data", backup)
        else:
            pg_tool(root, "pg_dump", url, "-Fc", "-f", "/work/backup.dump")

        # ---- upgrade
        try:
            new.start()
        except Exception as e:  # noqa: BLE001
            R.ok(f"{label}: the new gateway starts on the old database", False, str(e)[-1500:])
            return
        R.ok(f"{label}: the new gateway starts on the old database", True)
        after = snapshot_state(new)
        R.ok(f"{label}: every record listed before is listed after", not missing(before, after),
             missing(before, after))
        lost = set(before["audit"]) - set(after["audit"])
        R.ok(f"{label}: the audit log keeps its entries", not lost, len(lost))
        code, _ = new.raw("POST", "/auth/login", {"username": USER, "password": USER_PASSWORD}, token="")
        R.ok(f"{label}: the console user can still log in", code == 200, code)
        R.ok(f"{label}: a service token minted before still works", new.raw("GET", "/volumes", token=service)[0] == 200)
        R.ok(f"{label}: a token revoked before stays revoked",
             new.raw("GET", "/volumes", token=revoked["token"])[0] == 401)
        if session:
            code = new.raw("GET", "/volumes", token=session)[0]
            R.ok(f"{label}: a console session from before is accepted (as the changelog says)", code == 200, code)
        writes, _ = seed_after(new)
        R.ok(f"{label}: writes work after the upgrade", writes == 3, writes)
        new.stop()
        new.start()
        R.ok(f"{label}: the upgraded database opens a second time", not missing(before, snapshot_state(new)))
        new.stop()

        # ---- rollback: start the previous release on the upgraded database
        try:
            old.start()
            R.ok(f"{label}: ROLLBACK to the release on the upgraded database starts", True)
            R.ok(f"{label}: ROLLBACK keeps the records", not missing(before, snapshot_state(old)),
                 missing(before, snapshot_state(old)))
        except Exception as e:  # noqa: BLE001
            lines = [ln for ln in str(e).splitlines() if "migration" in ln.lower() or "error" in ln.lower()]
            R.ok(f"{label}: ROLLBACK to the release on the upgraded database starts", False,
                 " | ".join(lines[-3:])[-600:])
        old.stop()

        # ---- rollback with the pre-upgrade backup restored
        if db == "sqlite":
            shutil.rmtree(root / "state" / "data")
            shutil.copytree(backup, root / "state" / "data")
            for f in (root / "state" / "data").iterdir():
                os.chmod(f, 0o666)
        else:
            admin, name = os.environ["PG_ADMIN_URL"], url.rsplit("/", 1)[1]
            subprocess.run(["psql", admin, "-qc", f"DROP DATABASE {name} WITH (FORCE)"], check=True)
            subprocess.run(["psql", admin, "-qc", f"CREATE DATABASE {name}"], check=True)
            pg_tool(root, "pg_restore", "--no-owner", "--exit-on-error", "-d", url, "/work/backup.dump")
        old.start()
        R.ok(f"{label}: ROLLBACK with the pre-upgrade backup restored works",
             not missing(before, snapshot_state(old)), missing(before, snapshot_state(old)))
    finally:
        for g in (old, new):
            if g.proc or g.container:
                g.stop()


def seed_after(g):
    done = []
    attempt(g, done, "user", "POST", "/auth/users",
            {"username": "after-upgrade", "password": USER_PASSWORD, "role": "viewer"})
    vol = attempt(g, done, "volume", "POST", "/volumes",
                  {"tenant_id": "acme", "name": "post-vol", "size_bytes": 1 << 20,
                   "kubernetes": {"backend_id": "bkd_native"}})
    if vol:
        attempt(g, done, "snapshot", "POST", f"/volumes/{vol['volume_id']}/snapshots", {"name": "post-snap"})
    return len(done), done


if __name__ == "__main__":
    image, db = sys.argv[1], sys.argv[2]
    subprocess.run(["docker", "pull", "-q", image], check=True)
    root = Path(tempfile.mkdtemp(prefix="atlas-upgrade-"))
    try:
        main(image, db, root)
    except Exception:  # noqa: BLE001
        traceback.print_exc()
        R.ok(f"{image} {db}: upgrade scenario ran to the end", False, "exception above")
    R.finish()

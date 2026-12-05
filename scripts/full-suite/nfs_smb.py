#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""The NFS and SMB gateway images (Dockerfile.native-nfs / -smb, as docker containers on the host
network) over a 3+3 cluster, driven by the Linux kernel NFS and CIFS clients and smbclient, and
cross-checked against a native FUSE mount. Needs passwordless sudo.

  nfs_smb.py nfs <image> | smb <image>
"""
import errno
import fcntl
import json
import os
import secrets
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path

from cluster import Cluster, Results, sha, wait_for

R = Results()
REPO = Path(__file__).resolve().parents[2]


def run(*args, timeout=600, **kw):
    return subprocess.run(args, capture_output=True, text=True, timeout=timeout, **kw)


def must(*args, **kw):
    p = run(*args, **kw)
    if p.returncode:
        raise RuntimeError(f"{' '.join(args)} -> {p.returncode} {p.stdout[-800:]} {p.stderr[-800:]}")
    return p.stdout


def chattr(c, fs, **attr):
    c.api("POST", f"/v1/fs/{fs}/inodes/1/attr", attr)


class Container:
    def __init__(self, image, root, c, cfg, args):
        self.name = "atlas-gw-" + secrets.token_hex(3)
        (cfg / "token").write_text(c.token)
        must("docker", "run", "-d", "--name", self.name, "--privileged", "--network", "host",
             "--device", "/dev/fuse", "--stop-timeout", "90", "-v", f"{cfg}:/cfg:ro", image,
             "--endpoint", c.endpoints, "--token-file", "/cfg/token", *args)

    def logs(self):
        p = run("docker", "logs", "--tail", "80", self.name)
        return p.stdout + p.stderr

    def running(self):
        return run("docker", "inspect", "-f", "{{.State.Running}}", self.name).stdout.strip() == "true"

    def listening(self, port):
        def up():
            if not self.running():
                raise RuntimeError(self.logs())
            return run("bash", "-c", f"</dev/tcp/127.0.0.1/{port}").returncode == 0
        wait_for(f"port {port}", up, 90, 1)

    def remove(self):
        run("docker", "rm", "-f", self.name)


def mnt(spec, target, kind, opts):
    target.mkdir(parents=True, exist_ok=True)
    return run("sudo", "mount", "-t", kind, "-o", opts, spec, str(target), timeout=120)


def umount(target):
    run("sudo", "umount", "-f", "-l", str(target))


def files(share, native, label):
    """Common POSIX checks through a gateway mount, compared with a native mount."""
    big = os.urandom((64 << 20) + 3)
    (share / "big").write_bytes(big)
    R.ok(f"{label}: 64 MiB written through the gateway reads back on the native mount",
         sha((native / "big").read_bytes()) == sha(big))
    (native / "from-native").write_bytes(b"native")
    R.ok(f"{label}: a file made on the native mount is visible at once",
         (share / "from-native").read_bytes() == b"native")
    (native / "from-native").write_bytes(b"rewritten natively")
    R.ok(f"{label}: and so is its rewrite", (share / "from-native").read_bytes() == b"rewritten natively",
         (share / "from-native").read_bytes())
    d = share / "dir" / "sub"
    d.mkdir(parents=True)
    for i in range(300):
        (d / f"f{i}").write_text(str(i))
    R.ok(f"{label}: 300 files listed", len(os.listdir(d)) == 300 and len(os.listdir(native / "dir" / "sub")) == 300)
    os.replace(d / "f1", d / "f2")
    R.ok(f"{label}: rename over an existing file", (native / "dir" / "sub" / "f2").read_text() == "1")
    must("rm", "-rf", str(share / "dir"))
    R.ok(f"{label}: rm -rf", not (native / "dir").exists())


def git_fsck(share, label):
    must("git", "clone", "-q", "--no-local", str(REPO), str(share / "repo"), timeout=900)
    p = run("git", "-C", str(share / "repo"), "fsck", "--full", "--strict", timeout=900)
    R.ok(f"{label}: git clone and fsck", p.returncode == 0, p.stderr[-800:])
    must("rm", "-rf", str(share / "repo"), timeout=900)


def flocks(share, native, label):
    for holder, other, who in ((share, native, "gateway"), (native, share, "native")):
        with open(holder / "lockfile", "a+") as a:
            fcntl.lockf(a, fcntl.LOCK_EX)
            code = (f"import fcntl,sys\nf=open({str(other / 'lockfile')!r},'a+')\n"
                    "try:\n fcntl.lockf(f,fcntl.LOCK_EX|fcntl.LOCK_NB)\nexcept OSError as e:\n print(e.errno); sys.exit(3)\n")
            p = run("python3", "-c", code, timeout=60)
            R.ok(f"{label}: a lock held through the {who} side refuses the other side", p.returncode == 3,
                 (p.returncode, p.stdout, p.stderr[-300:]))
            fcntl.lockf(a, fcntl.LOCK_UN)
        p = run("python3", "-c", code, timeout=60)
        R.ok(f"{label}: and it is free again after release ({who})", p.returncode == 0, (p.stdout, p.stderr[-300:]))


def nfs(image, root, c, containers):
    team, ro, private = (c.create_fs(n) for n in ("team", "ro", "private"))
    chattr(c, team, mode=0o777)
    chattr(c, ro, mode=0o777)
    chattr(c, private, mode=0o777)
    cfg = root / "cfg"
    cfg.mkdir()
    (cfg / "exports.json").write_text(json.dumps([
        {"fs": team, "pseudo": "/team", "clients": ["127.0.0.1"], "squash": "none"},
        {"fs": ro, "pseudo": "/ro", "clients": ["127.0.0.1"], "access": "ro"},
        {"fs": private, "pseudo": "/private", "clients": ["10.99.99.99"]}]))
    run("sudo", "systemctl", "stop", "rpcbind.socket", "rpcbind.service")
    gw = Container(image, root, c, cfg, ["--exports-file", "/cfg/exports.json", "--nfs-v3",
                                         "--mount-arg=--cache-leases"])
    containers.append(gw)
    gw.listening(2049)
    native = root / "native"
    np = c.mount(team, native)
    try:
        for vers in ("4.2", "4.1", "3"):
            share = root / f"nfs{vers}"
            opts = f"vers={vers},soft,timeo=600" + (",mountproto=tcp,nolock" if vers == "3" else "")
            p = mnt("127.0.0.1:/team", share, "nfs", opts)
            if not R.ok(f"NFS {vers}: mount", p.returncode == 0, p.stderr + gw.logs()[-2000:]):
                continue
            files(share, native, f"NFS {vers}")
            os.symlink("big", share / f"sym{vers}")
            os.link(share / "big", share / f"hard{vers}")
            R.ok(f"NFS {vers}: symlink and hard link", os.readlink(native / f"sym{vers}") == "big"
                 and (native / "big").stat().st_ino == (native / f"hard{vers}").stat().st_ino)
            (share / f"secret{vers}").mkdir(mode=0o700)
            p = run("sudo", "-u", "nobody", "ls", str(share / f"secret{vers}"))
            R.ok(f"NFS {vers}: a 0700 directory refuses another uid", p.returncode != 0, p.stdout)
            if vers == "4.2":
                git_fsck(share, "NFS 4.2")
                flocks(share, native, "NFS 4.2")
                # A hard mount, as the chart README's: a soft one may give up by itself.
                held = root / "nfshard"
                p = mnt("127.0.0.1:/team", held, "nfs", "vers=4.2,hard")
                if R.ok("NFS: second, hard mount", p.returncode == 0, p.stderr):
                    code = ("import os,subprocess\n"
                            f"f=open({str(held / 'held')!r},'w')\n"
                            "f.write('before restart;'); f.flush(); os.fsync(f.fileno())\n"
                            f"subprocess.run(['docker','restart','-t','90',{gw.name!r}],check=True,capture_output=True)\n"
                            "f.write('after restart'); f.flush(); os.fsync(f.fileno()); f.close()\n")
                    try:
                        r = run("python3", "-c", code, timeout=300)
                        detail = r.stderr[-600:]
                    except subprocess.TimeoutExpired:
                        r, detail = None, "still blocked after 300 s"
                    gw.listening(2049)
                    R.ok("NFS: an open file survives a gateway restart (docs/NATIVE_NFS.md)",
                         r is not None and r.returncode == 0
                         and (native / "held").read_text() == "before restart;after restart",
                         (detail, (native / "held").read_text() if (native / "held").exists() else None))
                    umount(held)
                old = c.wait_leader()
                c.kill(old)
                (share / "during-failover").write_bytes(b"f" * (4 << 20))
                R.ok("NFS: writes survive a metadata leader kill",
                     (native / "during-failover").stat().st_size == 4 << 20)
                c.start(old)
                c.wait_ready([old])
            umount(share)
        share = root / "nfsro"
        p = mnt("127.0.0.1:/ro", share, "nfs", "vers=4.2,soft")
        if R.ok("NFS: mount the read-only export", p.returncode == 0, p.stderr):
            try:
                (share / "x").write_text("x")
                R.ok("NFS: read-only export refuses writes", False, "write succeeded")
            except OSError as e:
                R.ok("NFS: read-only export refuses writes", e.errno in (errno.EROFS, errno.EACCES, errno.EPERM), e)
            umount(share)
        p = mnt("127.0.0.1:/private", root / "nfspriv", "nfs", "vers=4.2,soft,retry=0")
        R.ok("NFS: an export for another client address cannot be mounted", p.returncode != 0, "mounted")
        umount(root / "nfspriv")
    finally:
        for t in root.glob("nfs*"):
            umount(t)
        must("docker", "stop", "-t", "90", gw.name, timeout=200)
        code = run("docker", "inspect", "-f", "{{.State.ExitCode}}", gw.name).stdout.strip()
        R.ok("NFS: the gateway container stops cleanly on SIGTERM", code == "0", (code, gw.logs()[-1500:]))
        c.unmount(native, np)


def smb(image, root, c, containers):
    team = c.create_fs("team")
    chattr(c, team, gid=2000, mode=0o775)
    pw = {u: secrets.token_urlsafe(14) for u in ("alice", "bob", "eve")}
    if os.environ.get("GITHUB_ACTIONS"):
        for v in pw.values():
            print(f"::add-mask::{v}")
    cfg = root / "cfg"
    cfg.mkdir()
    (cfg / "users.json").write_text(json.dumps([
        {"user": "alice", "password": pw["alice"], "uid": 2001, "gid": 2000},
        {"user": "bob", "password": pw["bob"], "uid": 2002, "gid": 2000},
        {"user": "eve", "password": pw["eve"], "uid": 2003, "gid": 2003}]))
    (cfg / "shares.json").write_text(json.dumps([
        {"name": "team", "fs": team, "users": ["alice", "bob"], "read_only_users": ["bob"]},
        {"name": "archive", "fs": team, "access": "ro", "users": ["alice"]},
        {"name": "faraway", "fs": team, "clients": ["10.99.99.99"]}]))
    gw = Container(image, root, c, cfg, ["--shares-file", "/cfg/shares.json", "--users-file",
                                         "/cfg/users.json", "--mount-arg=--cache-leases"])
    containers.append(gw)
    gw.listening(445)
    native = root / "native"
    np = c.mount(team, native)
    auth = {}
    for u in pw:
        auth[u] = root / f"{u}.auth"
        auth[u].write_text(f"username={u}\npassword={pw[u]}\n")
        os.chmod(auth[u], 0o600)

    def client(user, share, cmd, *extra, authfile=None):
        return run("smbclient", f"//127.0.0.1/{share}", "-A", str(authfile or auth.get(user)), *extra, "-c", cmd)

    try:
        data = os.urandom(64 << 20)
        (root / "up").write_bytes(data)
        p = client("alice", "team", f"put {root / 'up'} big")
        R.ok("SMB: alice puts 64 MiB", p.returncode == 0, p.stdout + p.stderr + gw.logs()[-1500:])
        p = client("bob", "team", f"get big {root / 'down'}")
        R.ok("SMB: bob gets it byte for byte", p.returncode == 0 and sha((root / "down").read_bytes()) == sha(data), p.stderr)
        R.ok("SMB: and the native mount sees it, owned by alice's uid",
             sha((native / "big").read_bytes()) == sha(data) and (native / "big").stat().st_uid == 2001)
        p = client("bob", "team", f"put {root / 'up'} nope")
        R.ok("SMB: a read-only user cannot write", "NT_STATUS_ACCESS_DENIED" in p.stdout + p.stderr, p.stdout)
        p = client("eve", "team", "ls")
        R.ok("SMB: a user not on the share is refused", p.returncode != 0, p.stdout)
        p = client("alice", "archive", f"put {root / 'up'} nope")
        R.ok("SMB: a read-only share refuses writes", "NT_STATUS" in p.stdout + p.stderr and not (native / "nope").exists(), p.stdout)
        p = client("alice", "faraway", "ls")
        R.ok("SMB: a share limited to another client address is refused", p.returncode != 0, p.stdout)
        bad = root / "bad.auth"
        bad.write_text("username=alice\npassword=wrong-password\n")
        p = client("alice", "team", "ls", authfile=bad)
        R.ok("SMB: a wrong password is refused", "NT_STATUS_LOGON_FAILURE" in p.stdout + p.stderr, p.stdout + p.stderr)
        p = run("smbclient", "//127.0.0.1/team", "-N", "-c", "ls")
        R.ok("SMB: anonymous is refused", p.returncode != 0, p.stdout)
        p = client("alice", "team", "ls", "--option=client min protocol=NT1", "--option=client max protocol=NT1")
        R.ok("SMB: SMB1 is refused", p.returncode != 0, p.stdout)
        p = client("alice", "team", "ls", "--client-protection=encrypt")
        R.ok("SMB: an encrypted session works", p.returncode == 0, p.stdout + p.stderr)
        p = client("alice", "team", f"put {root / 'up'} .atlas_hidden")
        R.ok("SMB: .atlas_ names are vetoed", not (native / ".atlas_hidden").exists(), p.stdout)

        share = root / "cifs"
        run("sudo", "modprobe", "cifs")
        opts = (f"credentials={auth['alice']},vers=3.1.1,uid={os.getuid()},gid={os.getgid()},"
                "forceuid,forcegid,noperm,soft")
        p = mnt("//127.0.0.1/team", share, "cifs", opts)
        if R.ok("SMB: kernel mount.cifs 3.1.1", p.returncode == 0, p.stderr):
            work = share / "cifs-work"
            # Both sides write here: alice's uid through CIFS, this user on the native mount.
            (native / "cifs-work").mkdir()
            os.chmod(native / "cifs-work", 0o777)
            (native / "cifs-work" / "lockfile").touch()
            os.chmod(native / "cifs-work" / "lockfile", 0o666)
            files(work, native / "cifs-work", "CIFS")
            git_fsck(work, "CIFS")
            flocks(work, native / "cifs-work", "CIFS")
            old = c.wait_leader()
            c.kill(old)
            (work / "during-failover").write_bytes(b"f" * (4 << 20))
            R.ok("CIFS: writes survive a metadata leader kill",
                 (native / "cifs-work" / "during-failover").stat().st_size == 4 << 20)
            c.start(old)
            umount(share)
    finally:
        umount(root / "cifs")
        must("docker", "stop", "-t", "90", gw.name, timeout=200)
        code = run("docker", "inspect", "-f", "{{.State.ExitCode}}", gw.name).stdout.strip()
        R.ok("SMB: the gateway container stops cleanly on SIGTERM", code == "0", (code, gw.logs()[-1500:]))
        logs = gw.logs()
        R.ok("SMB: no password appears in the gateway log", not any(v in logs for v in pw.values()))
        c.unmount(native, np)


def main(kind, image, root):
    c = Cluster(root / "cluster")
    c.start_all()
    containers = []
    try:
        {"nfs": nfs, "smb": smb}[kind](image, root, c, containers)
    except Exception:  # noqa: BLE001
        traceback.print_exc()
        R.ok(f"{kind}: ran to the end", False, "exception above")
        for g in containers:
            print(g.logs())
    finally:
        for g in containers:
            g.remove()
        if R.failed:
            c.tail_logs()
        c.stop_all()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="atlas-gw-", ignore_cleanup_errors=True) as d:
        os.chmod(d, 0o755)
        main(sys.argv[1], sys.argv[2], Path(d))
    R.finish()

#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""atlas-native-s3 against a 3+3 cluster, driven by aws-cli, cross-checked through a FUSE mount.
Also runs deploy/native/s3-conditional-check.sh (two gateway replicas) and s3-pattern-probe.py."""
import base64
import hashlib
import json
import os
import secrets
import subprocess
import tempfile
import threading
import time
import traceback
from pathlib import Path

from cluster import BIN, Cluster, Results, free_port, http, sha, wait_for

R = Results()
REPO = Path(__file__).resolve().parents[2]


class S3:
    def __init__(self, root, c):
        self.root, self.c = root, c
        self.keys = {n: (n + "key", secrets.token_hex(20)) for n in ("admin", "reader", "other")}
        self.procs, self.urls = [], []
        self.fs = c.create_fs("s3data")
        self.fs2 = c.create_fs("s3private")
        m = c.mount(self.fs, root / "seed")
        (root / "seed" / "from-mount.txt").write_text("written through fuse")
        c.unmount(root / "seed", m)
        self.snap = c.api("POST", f"/v1/fs/{self.fs}/snapshots", {"name": "s"})["id"]
        (root / "buckets.json").write_text(json.dumps([
            {"bucket": "data", "fs": self.fs}, {"bucket": "private", "fs": self.fs2},
            {"bucket": "data-snap", "fs": self.fs, "snapshot": self.snap}]))
        (root / "creds.json").write_text(json.dumps([
            {"access_key": self.keys["admin"][0], "secret_key": self.keys["admin"][1]},
            {"access_key": self.keys["reader"][0], "secret_key": self.keys["reader"][1], "read_only": True},
            {"access_key": self.keys["other"][0], "secret_key": self.keys["other"][1], "buckets": ["private"]}]))
        for i in range(2):
            self.start()

    def start(self):
        port = free_port()
        log = open(self.root / f"s3-{port}.log", "ab")
        self.procs.append(subprocess.Popen(
            [str(BIN / "atlas-native-s3"), "--endpoint", self.c.endpoints, "--token-file", str(self.c.token_file),
             "--buckets-file", str(self.root / "buckets.json"), "--credentials-file",
             str(self.root / "creds.json"), "--listen", f"127.0.0.1:{port}"], stdout=log, stderr=log))
        url = f"http://127.0.0.1:{port}"
        wait_for("the S3 gateway", lambda: http("GET", url + "/", timeout=2)[0] != 0, 30)
        self.urls.append(url)

    def env(self, who="admin", secret=None):
        ak, sk = self.keys[who]
        return {**os.environ, "AWS_ACCESS_KEY_ID": ak, "AWS_SECRET_ACCESS_KEY": secret or sk,
                "AWS_DEFAULT_REGION": "us-east-1", "AWS_PAGER": "", "AWS_EC2_METADATA_DISABLED": "true",
                "AWS_MAX_ATTEMPTS": "3"}

    def aws(self, *args, who="admin", url=0, secret=None, timeout=900):
        return subprocess.run(["aws", "--endpoint-url", self.urls[url], *args], env=self.env(who, secret),
                              capture_output=True, text=True, timeout=timeout)

    def ok(self, name, *args, **kw):
        p = self.aws(*args, **kw)
        R.ok(name, p.returncode == 0, (p.stderr or p.stdout)[-800:])
        return p.stdout

    def refused(self, name, code, *args, **kw):
        p = self.aws(*args, **kw)
        R.ok(name, p.returncode != 0 and code in p.stderr, f"rc={p.returncode} {p.stderr[-500:]}")

    def stop(self):
        for p in self.procs:
            p.terminate()
        for p in self.procs:
            try:
                p.wait(timeout=60)
            except subprocess.TimeoutExpired:
                p.kill()


def md5_etag(data, chunk=None):
    if chunk is None:
        return hashlib.md5(data).hexdigest()
    parts = [hashlib.md5(data[i:i + chunk]).digest() for i in range(0, len(data), chunk)]
    return f"{hashlib.md5(b''.join(parts)).hexdigest()}-{len(parts)}"


def basics(s, root):
    out = s.ok("aws s3 ls lists the buckets", "s3", "ls")
    R.ok("all three configured buckets are listed", all(b in out for b in ("data", "private", "data-snap")), out)
    s.ok("an object written through a mount is readable", "s3", "cp", "s3://data/from-mount.txt", str(root / "fm"))
    R.ok("with the same content", (root / "fm").read_text() == "written through fuse")
    for name, size in [("empty", 0), ("one", 1), ("small", 100_000), ("big", 200 * (1 << 20) + 12345)]:
        data = os.urandom(size)
        (root / name).write_bytes(data)
        s.ok(f"upload {name} ({size} bytes)", "s3", "cp", "--only-show-errors", str(root / name), f"s3://data/up/{name}")
        s.ok(f"download {name} through the other replica", "s3", "cp", "--only-show-errors", f"s3://data/up/{name}",
             str(root / (name + ".back")), url=1)
        back = (root / (name + ".back"))
        R.ok(f"{name}: byte for byte", back.exists() and sha(back.read_bytes()) == sha(data))
        head = json.loads(s.ok(f"head-object {name}", "s3api", "head-object", "--bucket", "data", "--key", f"up/{name}") or "{}")
        want = md5_etag(data, 8 << 20 if size > 8 << 20 else None)
        R.ok(f"{name}: ContentLength and ETag match AWS's rules",
             head.get("ContentLength") == size and head.get("ETag", "").strip('"') == want, (head, want))
    big = (root / "big").read_bytes()
    s.ok("ranged get", "s3api", "get-object", "--bucket", "data", "--key", "up/big", "--range",
         "bytes=8388600-8388699", str(root / "range"))
    R.ok("ranged get returns exactly that range", (root / "range").read_bytes() == big[8388600:8388700])
    s.ok("suffix range", "s3api", "get-object", "--bucket", "data", "--key", "up/big", "--range", "bytes=-100", str(root / "range"))
    R.ok("suffix range returns the tail", (root / "range").read_bytes() == big[-100:])
    for algo in ("CRC32", "CRC32C", "SHA1", "SHA256", "CRC64NVME"):
        s.ok(f"put-object with --checksum-algorithm {algo}", "s3api", "put-object", "--bucket", "data", "--key",
             f"sum/{algo}", "--body", str(root / "small"), "--checksum-algorithm", algo)
    wrong = base64.b64encode(hashlib.md5(b"other").digest()).decode()
    s.refused("a wrong Content-MD5 is refused", "BadDigest", "s3api", "put-object", "--bucket", "data", "--key",
              "bad-md5", "--body", str(root / "small"), "--content-md5", wrong)
    s.refused("and leaves no object", "404", "s3api", "head-object", "--bucket", "data", "--key", "bad-md5")


def trees(s, root):
    src = root / "tree"
    names = []
    for i in range(1500):
        names.append(f"d{i % 13}/sub{i % 5}/file-{i}.txt")
    names += ["with space.txt", "plus+sign.txt", "percent%25.txt", "uni-ü-ख.txt", "q?mark&amp=1.txt", "hash#.txt"]
    for i, n in enumerate(names):
        (src / n).parent.mkdir(parents=True, exist_ok=True)
        (src / n).write_text(f"content {i} {n}")
    s.ok(f"aws s3 sync of {len(names)} files", "s3", "sync", "--only-show-errors", str(src), "s3://data/tree/")
    out = s.ok("recursive listing (paged)", "s3", "ls", "--recursive", "s3://data/tree/")
    R.ok(f"the listing has all {len(names)} keys", len(out.strip().splitlines()) == len(names), len(out.splitlines()))
    paged = json.loads(s.ok("list-objects-v2 with 7 keys a page", "s3api", "list-objects-v2", "--bucket", "data",
                            "--prefix", "tree/", "--page-size", "7", "--query", "Contents[].Key", "--output", "json") or "[]")
    R.ok("pages of 7 give every key once, in UTF-8 order",
         paged == sorted(("tree/" + n for n in names), key=lambda k: k.encode()), (len(paged), paged[:5]))
    p = json.loads(s.ok("delimiter listing", "s3api", "list-objects-v2", "--bucket", "data", "--prefix", "tree/",
                        "--delimiter", "/") or "{}")
    R.ok("13 common prefixes and 6 files at the top",
         len(p.get("CommonPrefixes", [])) == 13 and len(p.get("Contents", [])) == 6, p.get("CommonPrefixes"))
    again = s.ok("a second sync", "s3", "sync", str(src), "s3://data/tree/")
    R.ok("uploads nothing", "upload:" not in again, again[:500])
    s.ok("sync back down", "s3", "sync", "--only-show-errors", "s3://data/tree/", str(root / "down"), url=1)
    d = subprocess.run(["diff", "-r", str(src), str(root / "down")], capture_output=True, text=True)
    R.ok("downloaded tree equals the source (awkward names included)", d.returncode == 0, d.stdout[:800])
    m = s.c.mount(s.fs, root / "look")
    d = subprocess.run(["diff", "-r", str(src), str(root / "look" / "tree")], capture_output=True, text=True)
    R.ok("the same tree is on the FUSE mount", d.returncode == 0, d.stdout[:800])
    s.c.unmount(root / "look", m)
    s.ok("aws s3 rm --recursive", "s3", "rm", "--only-show-errors", "--recursive", "s3://data/tree/")
    left = s.aws("s3", "ls", "--recursive", "s3://data/tree/")
    R.ok("nothing is left under the prefix", not left.stdout.strip(), left.stdout[:300])


def features(s, root):
    s.ok("metadata and content type", "s3", "cp", "--only-show-errors", str(root / "small"), "s3://data/meta",
         "--content-type", "application/x-atlas", "--metadata", "owner=ml,stage=raw", "--cache-control", "max-age=9")
    s.ok("copy-object within and across buckets", "s3", "cp", "--only-show-errors", "s3://data/meta", "s3://private/meta-copy")
    h = json.loads(s.ok("head the copy", "s3api", "head-object", "--bucket", "private", "--key", "meta-copy") or "{}")
    R.ok("copy keeps content type, metadata and cache control",
         h.get("ContentType") == "application/x-atlas" and h.get("Metadata") == {"owner": "ml", "stage": "raw"}
         and h.get("CacheControl") == "max-age=9", h)
    url = s.ok("presign", "s3", "presign", "s3://data/meta", "--expires-in", "60").strip()
    code, body = http("GET", url)
    R.ok("the presigned URL serves the object without credentials", code == 200 and body == (root / "small").read_bytes(), code)
    R.ok("a tampered presigned URL is refused", http("GET", url[:-4] + "0000")[0] == 403)
    R.ok("an unsigned request is refused", http("GET", s.urls[0] + "/data/meta")[0] == 403)
    keys = json.dumps({"Objects": [{"Key": f"sum/{a}"} for a in ("CRC32", "CRC32C", "SHA1")]})
    s.ok("delete-objects", "s3api", "delete-objects", "--bucket", "data", "--delete", keys)
    s.refused("the deleted key is gone", "404", "s3api", "head-object", "--bucket", "data", "--key", "sum/CRC32")
    s.refused("a wrong secret is refused", "SignatureDoesNotMatch", "s3api", "list-objects-v2", "--bucket", "data", secret="x" * 40)
    s.ok("a read-only key reads", "s3api", "head-object", "--bucket", "data", "--key", "meta", who="reader")
    s.refused("a read-only key cannot write", "AccessDenied", "s3api", "put-object", "--bucket", "data", "--key", "r", who="reader")
    s.refused("a read-only key cannot delete", "AccessDenied", "s3api", "delete-object", "--bucket", "data", "--key", "meta", who="reader")
    s.ok("a bucket-limited key uses its bucket", "s3api", "put-object", "--bucket", "private", "--key", "mine", who="other")
    s.refused("and no other", "AccessDenied", "s3api", "list-objects-v2", "--bucket", "data", who="other")
    s.refused("copying from a bucket the key lacks is refused", "AccessDenied", "s3api", "copy-object", "--bucket",
              "private", "--key", "stolen", "--copy-source", "data/meta", who="other")
    s.ok("the snapshot bucket serves the old state", "s3", "cp", "--only-show-errors", "s3://data-snap/from-mount.txt", str(root / "snapf"))
    s.refused("the snapshot bucket refuses writes", "AccessDenied", "s3api", "put-object", "--bucket", "data-snap", "--key", "w")
    s.refused("no object from after the snapshot", "404", "s3api", "head-object", "--bucket", "data-snap", "--key", "meta")
    for key in ("a/../b", "a//b", ".atlas_s3_uploads/x"):
        s.refused(f"key {key!r} is refused", "InvalidArgument", "s3api", "put-object", "--bucket", "data", "--key", key)
    s.refused("an unknown bucket", "NoSuchBucket", "s3api", "list-objects-v2", "--bucket", "nope")
    s.refused("bucket creation is NotImplemented", "NotImplemented", "s3api", "create-bucket", "--bucket", "newb")
    uid = json.loads(s.ok("create-multipart-upload", "s3api", "create-multipart-upload", "--bucket", "data", "--key", "abandoned") or "{}").get("UploadId")
    s.ok("upload-part", "s3api", "upload-part", "--bucket", "data", "--key", "abandoned", "--upload-id", uid, "--part-number", "1", "--body", str(root / "small"))
    out = s.ok("list-multipart-uploads", "s3api", "list-multipart-uploads", "--bucket", "data")
    R.ok("lists the open upload", uid in out, out[:300])
    s.ok("abort-multipart-upload", "s3api", "abort-multipart-upload", "--bucket", "data", "--key", "abandoned", "--upload-id", uid)
    s.refused("the aborted upload left no object", "404", "s3api", "head-object", "--bucket", "data", "--key", "abandoned")


def failover(s, root):
    results = []

    def upload():
        results.append(s.aws("s3", "cp", "--only-show-errors", str(root / "big"), "s3://data/during-failover"))

    t = threading.Thread(target=upload)
    t.start()
    for _ in range(3):
        time.sleep(1)
        old = s.c.wait_leader()
        s.c.kill(old)
        time.sleep(1)
        s.c.start(old)
        s.c.wait_ready([old])
    t.join()
    R.ok("a 200 MiB upload survives three metadata leader kills", results and results[0].returncode == 0,
         results and results[0].stderr[-500:])
    s.ok("download it", "s3", "cp", "--only-show-errors", "s3://data/during-failover", str(root / "df"))
    R.ok("byte for byte", sha((root / "df").read_bytes()) == sha((root / "big").read_bytes()))


def existing_scripts(s, root):
    p = subprocess.run(["bash", str(REPO / "deploy/native/s3-conditional-check.sh"), "data", *s.urls[:2]],
                       env=s.env(), capture_output=True, text=True, timeout=900)
    print(p.stdout[-6000:])
    R.ok("deploy/native/s3-conditional-check.sh", p.returncode == 0, p.stdout[-800:])
    env = {**s.env(), "S3_ACCESS_KEY": s.keys["admin"][0], "S3_SECRET_KEY": s.keys["admin"][1]}
    p = subprocess.run(["python3", str(REPO / "deploy/native/s3-pattern-probe.py"), "s3", "--endpoint", s.urls[0],
                        "--bucket", "data"], env=env, capture_output=True, text=True, timeout=900)
    print(p.stdout[-4000:], p.stderr[-2000:])
    R.ok("deploy/native/s3-pattern-probe.py (LMCache request shapes)", p.returncode == 0, p.stdout[-800:] + p.stderr[-500:])


def main(root):
    c = Cluster(root / "cluster")
    c.start_all()
    s = None
    try:
        s = S3(root, c)
        print(subprocess.run(["aws", "--version"], capture_output=True, text=True).stdout)
        for fn in (basics, trees, features, failover, existing_scripts):
            print(f"\n===== {fn.__name__}", flush=True)
            try:
                fn(s, root)
            except Exception:  # noqa: BLE001
                traceback.print_exc()
                R.ok(f"{fn.__name__}: ran to the end", False, "exception above")
        R.ok("both gateway processes are still running", all(p.poll() is None for p in s.procs))
        s.stop()
        R.ok("the gateways stop cleanly on SIGTERM", all(p.returncode in (0, -15) for p in s.procs),
             [p.returncode for p in s.procs])
    finally:
        if s:
            s.stop()
        if R.failed:
            c.tail_logs()
        c.stop_all()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="atlas-s3-", ignore_cleanup_errors=True) as d:
        main(Path(d))
    R.finish()

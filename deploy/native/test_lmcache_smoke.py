# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""Tests for lmcache-smoke.py: python3 -m unittest deploy/native/test_lmcache_smoke.py

No GPU. All but one test run against a stand-in `lmcache` executable that prints the lines LMCache 0.5.9's
L2 benchmark prints, so they test our script and say nothing about LMCache. `RealLMCache` runs the real tool
against a local temporary directory when `lmcache` is on PATH, and is skipped otherwise.
"""
import contextlib
import importlib.util
import io
import json
import os
import shutil
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("smoke", os.path.join(HERE, "lmcache-smoke.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)

STUB = """#!%s
import json, os, sys
mode = os.environ.get("STUB_MODE", "ok")
argv = sys.argv[1:]
opt = lambda name: int(argv[argv.index(name) + 1])
keys, size = opt("--num-keys"), opt("--data-size-kb") * 1024
raw = os.environ["L2_ADAPTER_JSON"]
adapter = json.loads(raw)
with open(os.environ["STUB_SEEN"], "w") as f:
    json.dump({"argv": argv, "adapter": adapter}, f)
stored = keys - 1 if mode == "partial-store" else keys
for r in (1, 2):
    print("  [Store] Round %%d: 1.50 ms, success_keys=%%d/%%d" %% (r, stored, keys))
    if adapter["type"] == "fs":
        for i in range(keys):
            with open(os.path.join(adapter["base_path"], "bench-%%d-%%d.data" %% (r, i)), "wb") as f:
                f.write(b"x" * size)
for r in (1, 2):
    print("  [Lookup] Round %%d: 0.20 ms, found=%%d/%%d" %% (r, keys, keys))
for r in (1, 2):
    if mode == "timeout" and r == 2:
        print("  [Load] Round 2: TIMEOUT (0/1 tasks completed, loaded=0/%%d)" %% keys)
    else:
        print("  [Load] Round %%d: 1.00 ms, loaded=%%d/%%d" %% (r, keys, keys))
if mode == "buffered":
    print("WARNING O_DIRECT write of x refused (EINVAL), using buffered I/O.", file=sys.stderr)
if mode == "mismatch":
    print("  [Verify] 1/%%d keys have data mismatches!" %% keys)
else:
    print("  [Verify] All %%d keys data verified OK." %% keys)
print("L2 adapter JSON: " + raw)
print("stray " + raw, file=sys.stderr)
sys.exit(1 if mode == "mismatch" else 0)
"""


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.target = os.path.join(self.tmp, "mount")
        os.mkdir(self.target)
        self.stub = os.path.join(self.tmp, "lmcache")
        with open(self.stub, "w") as f:
            f.write(STUB % sys.executable)
        os.chmod(self.stub, 0o755)
        self.seen = os.path.join(self.tmp, "seen.json")

    def run_smoke(self, *argv, mode="ok", env=None):
        out = io.StringIO()
        env = dict(env or {}, STUB_MODE=mode, STUB_SEEN=self.seen)
        with mock.patch.dict(os.environ, env), contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            rc = smoke.main(list(argv))
        return rc, out.getvalue()

    def fs(self, *extra, **kw):
        return self.run_smoke("--fs", self.target, "--lmcache", self.stub, "--num-keys", "4", "--data-size-kb", "8", *extra, **kw)


class FsSmoke(Base):
    def test_clean_run_passes_and_cleans_up(self):
        rc, out = self.fs()
        self.assertEqual(rc, 0, out)
        self.assertIn("ALL CHECKS PASSED", out)
        self.assertEqual(os.listdir(self.target), [])
        with open(self.seen) as f:
            seen = json.load(f)
        # a fresh subdirectory, so files from an earlier run cannot satisfy a load
        self.assertEqual(os.path.dirname(seen["adapter"]["base_path"]), self.target)
        self.assertNotIn("use_odirect", seen["adapter"])
        self.assertIn("--no-skip-verify", seen["argv"])
        self.assertEqual(seen["argv"][seen["argv"].index("--lookup-max-hit-rate") + 1], "1.0")

    def test_partial_store_fails_although_the_tool_exits_zero(self):
        rc, out = self.fs(mode="partial-store")
        self.assertEqual(rc, 1, out)
        self.assertIn("FAIL  store: every key in every round (3/4, 3/4)", out)

    def test_timeout_and_mismatch_fail(self):
        for mode, line in (("timeout", "FAIL  load:"), ("mismatch", "FAIL  loaded bytes equal stored bytes")):
            rc, out = self.fs(mode=mode)
            self.assertEqual(rc, 1, out)
            self.assertIn(line, out)

    def test_odirect_fallback_is_a_failure(self):
        rc, out = self.fs("--odirect", mode="buffered")
        self.assertEqual(rc, 1, out)
        self.assertIn("FAIL  no O_DIRECT fallback", out)
        with open(self.seen) as f:
            seen = json.load(f)
        self.assertTrue(seen["adapter"]["use_odirect"])
        self.assertIn("--l1-align-bytes", seen["argv"])
        self.assertEqual(self.fs("--odirect")[0], 0)

    def test_missing_lmcache_is_not_a_pass(self):
        rc, out = self.run_smoke("--fs", self.target, "--lmcache", os.path.join(self.tmp, "absent"))
        self.assertEqual(rc, 2)
        self.assertIn("nothing was checked", out)


class S3Smoke(Base):
    KEYS = {"S3_ACCESS_KEY": "AKIDEXAMPLE-ACCESS", "S3_SECRET_KEY": "very-secret-key-value"}

    def s3(self, **kw):
        return self.run_smoke("--s3", "s3://kvfs.s3.lab.test:9000", "--plaintext", "--lmcache", self.stub,
                              "--num-keys", "4", "--data-size-kb", "8", env=self.KEYS, **kw)

    def test_spec_and_secrets(self):
        for mode, want in (("ok", 0), ("mismatch", 1)):
            rc, out = self.s3(mode=mode)
            self.assertEqual(rc, want, out)
            for secret in self.KEYS.values():
                self.assertNotIn(secret, out)
        with open(self.seen) as f:
            seen = json.load(f)
        self.assertEqual(seen["adapter"], {"type": "s3", "s3_endpoint": "kvfs.s3.lab.test:9000", "s3_region": "us-east-1",
                                          "aws_access_key_id": self.KEYS["S3_ACCESS_KEY"],
                                          "aws_secret_access_key": self.KEYS["S3_SECRET_KEY"], "disable_tls": True})
        self.assertNotIn(self.KEYS["S3_SECRET_KEY"], " ".join(seen["argv"]))

    def test_path_style_endpoints_are_refused(self):
        for endpoint in ("http://gw:9000/kvfs", "gw:9000", "10.0.0.1:9000", "kvfs.lab/x"):
            with self.assertRaises(ValueError, msg=endpoint):
                smoke.s3_spec(endpoint, "us-east-1", False, "a", "b")

    def test_print_config_never_prints_real_keys(self):
        rc, out = self.run_smoke("--s3", "kvfs.s3.lab.test", "--print-config", env=self.KEYS)
        self.assertEqual(rc, 0)
        self.assertIn("<secret key>", out)
        self.assertNotIn(self.KEYS["S3_SECRET_KEY"], out)
        self.assertIn("LMCacheMPConnector", out)


@unittest.skipUnless(shutil.which("lmcache"), "lmcache not installed")
class RealLMCache(unittest.TestCase):
    def test_fs_adapter_on_a_local_directory(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertEqual(smoke.main(["--fs", d, "--num-keys", "4", "--data-size-kb", "64"]), 0)


if __name__ == "__main__":
    unittest.main()

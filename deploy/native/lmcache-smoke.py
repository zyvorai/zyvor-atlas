#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""Check an LMCache L2 adapter against Atlas storage with LMCache's own benchmark tool.

No adapter code of our own: this builds the `--l2-adapter` JSON for LMCache's `fs` or `s3` adapter, runs
`lmcache bench l2` (store, lookup, load, round-trip verify; no vLLM, no model) and judges its output.
It is needed because that tool exits 0 when stores fail, as long as the last round reads back.

  lmcache-smoke.py --fs /mnt/kv-cache                      a directory on an atlas-native mount, NFS or CSI volume
  lmcache-smoke.py --s3 kvfs.s3.example.com[:port]         the Atlas S3 gateway, virtual-hosted; S3_ACCESS_KEY,
                   [--region us-east-1] [--plaintext]      S3_SECRET_KEY from the environment
  lmcache-smoke.py --fs /mnt/kv-cache --print-config       print the adapter spec and server commands, run nothing

`--fs` works in a new subdirectory and removes it (so no earlier run's files can satisfy a load).
`--s3` writes objects under `bench-model@...` and leaves them: use a bucket you can empty.
It reports no throughput. Exit status: 0 all checks passed, 1 a check failed, 2 it could not run.
"""
import argparse
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

WARMUP, ROUNDS = 1, 1
ALIGN = 4096


def fs_spec(base_path, odirect):
    spec = {"type": "fs", "base_path": base_path}
    if odirect:
        spec["use_odirect"] = True
    return spec


def s3_spec(endpoint, region, plaintext, access_key, secret_key):
    host = endpoint[len("s3://"):] if endpoint.startswith("s3://") else endpoint
    if not re.fullmatch(r"[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)+(:\d+)?", host) or re.match(r"[\d.]+(:\d+)?$", host):
        raise ValueError("--s3 takes <bucket>.<domain>[:port]: LMCache's S3 adapter is virtual-hosted only")
    spec = {"type": "s3", "s3_endpoint": host, "s3_region": region,
            "aws_access_key_id": access_key, "aws_secret_access_key": secret_key}
    if plaintext:
        spec["disable_tls"] = True
    return spec


def bench_args(lmcache, num_keys, data_size_kb, odirect):
    """The command line. The adapter spec is not on it: it goes in L2_ADAPTER_JSON, out of `ps`."""
    args = [lmcache, "bench", "l2", "--num-keys", str(num_keys), "--data-size-kb", str(data_size_kb),
            "--warmup-rounds", str(WARMUP), "--rounds", str(ROUNDS),
            "--lookup-max-hit-rate", "1.0", "--no-skip-verify"]
    if odirect:
        args += ["--l1-align-bytes", str(ALIGN)]
    return args


def judge(returncode, output, num_keys, odirect):
    """[(ok, check name)] from the text `lmcache bench l2` prints."""
    checks = [(returncode == 0, "lmcache bench l2 exits 0 (got %d)" % returncode)]
    for op, field in (("Store", "success_keys"), ("Lookup", "found"), ("Load", "loaded")):
        counts = re.findall(r"\[%s\] Round \d+: [\d.]+ ms, %s=(\d+)/(\d+)" % (op, field), output)
        ok = len(counts) == WARMUP + ROUNDS and all(int(a) == int(b) == num_keys for a, b in counts)
        seen = ", ".join("%s/%s" % c for c in counts) or "no completed round"
        checks.append((ok, "%s: every key in every round (%s)" % (op.lower(), seen)))
    checks.append(("All %d keys data verified OK" % num_keys in output, "loaded bytes equal stored bytes"))
    if odirect:
        # The fs adapter falls back to buffered I/O and only logs a warning, so a clean run alone proves nothing.
        fell_back = "using buffered I/O" in output
        checks.append((not fell_back, "no O_DIRECT fallback to buffered I/O was logged"))
    return checks


def landed(directory, num_keys, data_size):
    """[(ok, check name)] for the files the fs adapter should have left in `directory`."""
    names = os.listdir(directory)
    data = [n for n in names if n.endswith(".data")]
    want = (WARMUP + ROUNDS) * num_keys
    sizes = {os.path.getsize(os.path.join(directory, n)) for n in data}
    return [(len(data) == want and sizes == {data_size},
             "%d files of %d bytes under the directory (found %d, sizes %s)" % (want, data_size, len(data), sorted(sizes))),
            (not any(n.endswith(".tmp") for n in names), "no temporary files left")]


def redact(text, secrets):
    lines = [l for l in text.splitlines() if "L2 adapter JSON" not in l and "aws_" not in l]
    text = "\n".join(lines)
    for secret in secrets:
        if secret:
            text = text.replace(secret, "<redacted>")
    return text


def print_config(spec):
    quoted = shlex.quote(json.dumps(spec))
    print(json.dumps(spec))
    print("\n# cache server (add your usual size and eviction flags)")
    print("lmcache server --l1-size-gb 20 --eviction-policy LRU --l2-adapter " + quoted)
    print("# engine")
    print("vllm serve <model> --kv-transfer-config " +
          shlex.quote(json.dumps({"kv_connector": "LMCacheMPConnector", "kv_role": "kv_both"})))


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    target = ap.add_mutually_exclusive_group(required=True)
    target.add_argument("--fs", metavar="DIR")
    target.add_argument("--s3", metavar="BUCKET.DOMAIN[:PORT]")
    ap.add_argument("--region", default="us-east-1")
    ap.add_argument("--plaintext", action="store_true", help="S3 over plain HTTP (disable_tls)")
    ap.add_argument("--odirect", action="store_true", help="use_odirect for --fs")
    ap.add_argument("--num-keys", type=int, default=32)
    ap.add_argument("--data-size-kb", type=int, default=2048)
    ap.add_argument("--lmcache", default="lmcache", help="the lmcache executable")
    ap.add_argument("--timeout", type=int, default=900, help="seconds for the whole benchmark")
    ap.add_argument("--print-config", action="store_true")
    args = ap.parse_args(argv)
    if args.num_keys < 1 or args.data_size_kb < 1:
        ap.error("--num-keys and --data-size-kb must be positive")
    if args.odirect and (not args.fs or args.data_size_kb * 1024 % ALIGN):
        ap.error("--odirect needs --fs and a --data-size-kb that is a multiple of 4")

    secrets = []
    try:
        if args.s3:
            if args.print_config:
                access, secret = "<access key>", "<secret key>"
            else:
                access, secret = os.environ.get("S3_ACCESS_KEY", ""), os.environ.get("S3_SECRET_KEY", "")
                secrets = [access, secret]
                if not access or not secret:
                    print("set S3_ACCESS_KEY and S3_SECRET_KEY", file=sys.stderr)
                    return 2
            spec = s3_spec(args.s3, args.region, args.plaintext, access, secret)
    except ValueError as err:
        print(err, file=sys.stderr)
        return 2
    if args.print_config:
        print_config(spec if args.s3 else fs_spec(args.fs, args.odirect))
        return 0

    exe = shutil.which(args.lmcache)
    if not exe:
        print("SKIP  %s not found: install LMCache (Linux) or pass --lmcache; nothing was checked" % args.lmcache)
        return 2
    work = None
    try:
        if args.fs:
            if not os.path.isdir(args.fs):
                print("not a directory: %s" % args.fs, file=sys.stderr)
                return 2
            work = tempfile.mkdtemp(prefix=".lmcache-smoke.", dir=os.path.abspath(args.fs))
            spec = fs_spec(work, args.odirect)
        env = dict(os.environ, L2_ADAPTER_JSON=json.dumps(spec))
        cmd = bench_args(exe, args.num_keys, args.data_size_kb, args.odirect)
        try:
            run = subprocess.run(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                 universal_newlines=True, errors="replace", timeout=args.timeout)
        except subprocess.TimeoutExpired:
            print("FAIL  lmcache bench l2 did not finish in %d s" % args.timeout)
            return 1
        checks = judge(run.returncode, run.stdout, args.num_keys, args.odirect)
        if work:
            checks += landed(work, args.num_keys, args.data_size_kb * 1024)
        failed = [name for ok, name in checks if not ok]
        for ok, name in checks:
            print("%-5s %s" % ("PASS" if ok else "FAIL", name))
        if failed:
            print("--- last lines of lmcache output ---")
            print("\n".join(redact(run.stdout, secrets).splitlines()[-40:]))
        print("%d CHECK(S) FAILED" % len(failed) if failed else "ALL CHECKS PASSED")
        return 1 if failed else 0
    except OSError as err:
        print("FAIL  %s" % redact(str(err), secrets))
        return 1
    finally:
        if work:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())

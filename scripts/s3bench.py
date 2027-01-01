#!/usr/bin/env python3
# Copyright (c) 2027 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""PUT and GET benchmark of the atlas-native S3 gateway on a throwaway local cluster (docs/NATIVE_HWBENCH.md).

Compare gateway configurations on the same cluster, in the same run:

  s3bench.py --variant leader= --variant "direct=--direct-reads --direct-writes"

or pass the same extra arguments to the gateway of every variant with --gateway-arg=--direct-reads.
python3 standard library only, Linux or macOS. It builds nothing.
"""

import argparse
import hashlib
import hmac
import http.client
import json
import multiprocessing
import os
import platform
import queue
import secrets
import shlex
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import hwbench  # noqa: E402  (cluster configuration, filesystem creation, prerequisite errors)

BUCKET, ACCESS_KEY = "hwbench", "s3bench"
GIB = 1 << 30
UNITS = {"K": 1 << 10, "M": 1 << 20, "G": 1 << 30}
# Below this much CPU time the OS counters (10 ms steps) are too coarse to quote.
MIN_CPU_S = 0.2
# A p99 of fewer samples than this is only the maximum under another name.
MIN_P99_OPS = 100
REPLICAS = 3
GATEWAY_START_S = 120


# ---- arguments -----------------------------------------------------------------------------------


def size_bytes(text):
    t = text.strip().upper()
    try:
        n = int(t[:-1]) * UNITS[t[-1]] if t[-1:] in UNITS else int(t)
    except ValueError:
        n = 0
    if n <= 0:
        raise argparse.ArgumentTypeError("size is a positive number, optionally followed by K, M or G: %r" % text)
    return n


def size_name(n):
    for unit in "GMK":
        if n % UNITS[unit] == 0:
            return "%d%s" % (n // UNITS[unit], unit)
    return str(n)


def variant(text):
    name, eq, rest = text.partition("=")
    if not eq or not name or not all(c.isalnum() or c in "-_" for c in name):
        raise argparse.ArgumentTypeError("--variant is NAME=GATEWAY ARGS (NAME of letters, digits, - and _): %r" % text)
    return name, shlex.split(rest)


def parse(argv):
    target = Path(os.environ.get("CARGO_TARGET_DIR") or hwbench.REPO / "target") / "release"
    p = argparse.ArgumentParser(
        prog="s3bench.py", description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
        allow_abbrev=False,
    )
    p.add_argument("--node-bin", default=str(target / "atlas-native-node"), help="default %(default)s")
    p.add_argument("--gateway-bin", default=str(target / "atlas-native-s3"), help="default %(default)s")
    p.add_argument("--variant", action="append", type=variant, metavar="NAME=ARGS",
                   help="a gateway configuration to measure; repeatable, the first is the baseline")
    p.add_argument("--gateway-arg", action="append", default=[], metavar="ARG",
                   help="extra gateway argument for every variant; repeatable, write --gateway-arg=--flag")
    p.add_argument("--label", default="leader", help="variant name when --variant is not given (default %(default)s)")
    p.add_argument("--sizes", default="4K,1M,16M,64M", help="object sizes (default %(default)s)")
    p.add_argument("--concurrency", default="1,8", help="client processes per cell (default %(default)s)")
    p.add_argument("--duration", type=float, default=10.0, help="seconds per PUT and per GET cell (default 10)")
    p.add_argument("--repeat", type=int, default=1, help="run everything this often; tables show medians")
    p.add_argument("--keys", type=int, default=2, help="objects each client cycles through (default 2)")
    p.add_argument("--max-put-mib", type=int, default=2048, help="bytes one PUT cell may upload (default 2048)")
    p.add_argument("--min-free-gib", type=float, default=4.0, help="stop when --dir has less free (default 4)")
    p.add_argument("--dir", help="where the cluster keeps its data (default: the system temporary directory)")
    p.add_argument("--base-port", type=int, default=27600, help="first of the loopback ports used (default %(default)s)")
    p.add_argument("--backend", choices=("file", "io_uring"), default="file")
    p.add_argument("--out", help="report directory (default ./s3bench-<UTC time>)")
    a = p.parse_args(argv)
    try:
        a.sizes = [size_bytes(s) for s in a.sizes.split(",") if s]
        a.concurrency = [int(c) for c in a.concurrency.split(",") if c]
    except (argparse.ArgumentTypeError, ValueError) as e:
        p.error(str(e))
    if not a.sizes or not a.concurrency or min(a.concurrency) < 1:
        p.error("--sizes and --concurrency need at least one positive value")
    if a.duration <= 0 or a.repeat < 1 or a.keys < 1 or a.max_put_mib < 1 or a.min_free_gib < 0:
        p.error("--duration, --repeat, --keys and --max-put-mib must be positive")
    variants = a.variant or [(a.label, [])]
    a.variant = [(name, a.gateway_arg + args) for name, args in variants]
    if len({name for name, _ in a.variant}) != len(a.variant):
        p.error("--variant names must be different")
    return a


# ---- S3 client -----------------------------------------------------------------------------------


def sign(method, path, headers, secret, access_key, amz_date, region="us-east-1"):
    """AWS Signature Version 4 of a request without a query string. `headers` are all signed."""
    lower = {k.lower(): v.strip() for k, v in headers.items()}
    names = ";".join(sorted(lower))
    canonical = "\n".join(
        [method, path, ""]
        + ["%s:%s" % (k, lower[k]) for k in sorted(lower)]
        + ["", names, lower["x-amz-content-sha256"]]
    )
    scope = "%s/%s/s3/aws4_request" % (amz_date[:8], region)
    to_sign = "\n".join(["AWS4-HMAC-SHA256", amz_date, scope, hashlib.sha256(canonical.encode()).hexdigest()])
    key = ("AWS4" + secret).encode()
    for part in (amz_date[:8], region, "s3", "aws4_request"):
        key = hmac.new(key, part.encode(), hashlib.sha256).digest()
    signature = hmac.new(key, to_sign.encode(), hashlib.sha256).hexdigest()
    return "AWS4-HMAC-SHA256 Credential=%s/%s,SignedHeaders=%s,Signature=%s" % (access_key, scope, names, signature)


class S3:
    """One keep-alive connection. Payloads are not signed, so the client does not hash them."""

    def __init__(self, port, secret):
        self.port, self.secret = port, secret
        self.conn = None
        self.sink = memoryview(bytearray(1 << 20))

    def request(self, method, key, body=None, into=None):
        """(status, body bytes read). `into` (a bytearray) receives a GET's body if it fits."""
        path = "/%s/%s" % (BUCKET, urllib.parse.quote(key))
        amz_date = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
        headers = {
            "Host": "127.0.0.1:%d" % self.port,
            "x-amz-content-sha256": "UNSIGNED-PAYLOAD",
            "x-amz-date": amz_date,
        }
        headers["Authorization"] = sign(method, path, headers, self.secret, ACCESS_KEY, amz_date)
        if self.conn is None:
            self.conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=120)
        try:
            self.conn.request(method, path, body=body, headers=headers)
            r = self.conn.getresponse()
            got = 0
            view = memoryview(into) if into is not None else None
            while True:
                room = view[got:] if view is not None and got < len(view) else self.sink
                n = r.readinto(room)
                if not n:
                    break
                got += n
            if r.length:
                raise http.client.IncompleteRead(b"", r.length)
            return r.status, got
        except (OSError, http.client.HTTPException):
            self.conn.close()
            self.conn = None
            raise


def object_key(prefix, worker, n):
    return "%s/w%d-%d" % (prefix, worker, n)


def client(spec, ready, go, stop, results):
    """One load process: prepare its objects, then PUT or GET them until told or out of time."""
    out = {"latencies": [], "bytes": 0, "errors": [], "start": 0.0, "end": 0.0, "cpu": 0.0}
    try:
        s3 = S3(spec["port"], spec["secret"])
        data = os.urandom(spec["size"])
        back = bytearray(spec["size"])
        keys = [object_key(spec["prefix"], spec["worker"], n) for n in range(spec["keys"])]
        for k in keys:
            status, _ = s3.request("PUT", k, body=data)
            if status != 200:
                raise RuntimeError("preparing PUT %s: HTTP %d" % (k, status))
        status, got = s3.request("GET", keys[0], into=back)
        if status != 200 or got != len(data) or back != data:
            raise RuntimeError("GET %s did not return what was PUT (HTTP %d, %d bytes)" % (keys[0], status, got))
        ready.put(None)
        go.wait()
        cpu = time.process_time()
        out["start"] = time.monotonic()
        deadline = out["start"] + spec["duration"]
        n = 0
        while n < spec["max_ops"] and not stop.is_set() and (n == 0 or time.monotonic() < deadline):
            key = keys[n % len(keys)]
            t = time.monotonic()
            try:
                if spec["op"] == "put":
                    status, got = s3.request("PUT", key, body=data)
                    good = status == 200
                else:
                    status, got = s3.request("GET", key)
                    good = status == 200 and got == len(data)
                if not good:
                    raise RuntimeError("HTTP %d, %d body bytes" % (status, got))
                out["latencies"].append(time.monotonic() - t)
                out["bytes"] += len(data)
            except (OSError, http.client.HTTPException, RuntimeError) as e:
                out["errors"].append("%s %s: %s" % (spec["op"], key, e))
                if len(out["errors"]) >= 5:
                    break
            n += 1
        out["end"] = time.monotonic()
        out["cpu"] = time.process_time() - cpu
    except BaseException as e:  # the parent must hear of every failure
        out["errors"].append(repr(e))
        ready.put(repr(e))
    results.put(out)


# ---- measurement ---------------------------------------------------------------------------------


def parse_ps_time(text):
    """Seconds from ps's [[dd-]hh:]mm:ss[.cc]."""
    days, _, rest = text.strip().rpartition("-")
    seconds = 0.0
    for part in rest.split(":"):
        seconds = seconds * 60 + float(part)
    return seconds + 86400 * int(days or 0)


def cpu_seconds(pid):
    """User plus system CPU time a process has used so far."""
    try:
        with open("/proc/%d/stat" % pid) as f:
            fields = f.read().rsplit(")", 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    except FileNotFoundError:
        out = subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True, check=True)
        return parse_ps_time(out.stdout)


def metric(text, name):
    """Sum of a Prometheus metric over its label sets."""
    total = 0.0
    for line in text.splitlines():
        if line.startswith(name) and line[len(name):len(name) + 1] in (" ", "{"):
            total += float(line.rsplit(" ", 1)[1])
    return total


def leader_read_bytes(url):
    """File bytes the metadata node has returned itself; a direct read adds nothing."""
    with urllib.request.urlopen(url + "/metrics", timeout=10) as r:
        return metric(r.read().decode(), "atlas_native_read_bytes_total")


def percentile(values, q):
    """Nearest rank."""
    ordered = sorted(values)
    rank = -(-q * len(ordered) // 100)
    return ordered[max(int(rank) - 1, 0)]


def summarize(outs, cpu):
    """One cell from its load processes' results and the CPU seconds of the server processes."""
    lat = [t for o in outs for t in o["latencies"]]
    total = sum(o["bytes"] for o in outs)
    errors = [e for o in outs for e in o["errors"]]
    timed = [o for o in outs if o["end"]]
    wall = max(o["end"] for o in timed) - min(o["start"] for o in timed) if timed else 0.0
    row = {"ops": len(lat), "bytes": total, "seconds": wall, "errors": errors}
    if not lat or wall <= 0:
        return row
    gib = total / GIB
    row.update(
        mib_per_s=total / UNITS["M"] / wall,
        ops_per_s=len(lat) / wall,
        p50_ms=percentile(lat, 50) * 1000,
        p99_ms=percentile(lat, 99) * 1000 if len(lat) >= MIN_P99_OPS else None,
        max_ms=max(lat) * 1000,
        client_cores=sum(o["cpu"] for o in outs) / wall,
    )
    for name, seconds in cpu.items():
        row[name + "_cpu_s"] = seconds
        row[name + "_cpu_s_per_gib"] = seconds / gib
    return row


def free_gib(path):
    return shutil.disk_usage(path).free / GIB


def need_gib(a, size, conc):
    """Worst case a cell adds on disk: its objects, plus a PUT cell's overwritten copies before GC."""
    live = size * conc * a.keys
    garbage = max(a.max_put_mib * UNITS["M"], size * conc)
    return (live + garbage) * REPLICAS / GIB


def run_clients(a, spec, conc, pids, meta_url, work):
    ctx = multiprocessing.get_context("spawn")
    ready, results, go, stop = ctx.Queue(), ctx.Queue(), ctx.Event(), ctx.Event()
    procs = [ctx.Process(target=client, args=(dict(spec, worker=i), ready, go, stop, results), daemon=True)
             for i in range(conc)]

    def take(q):
        while True:
            try:
                return q.get(timeout=1)
            except queue.Empty:
                if free_gib(work) < a.min_free_gib:
                    stop.set()
                    go.set()
                if any(p.exitcode not in (None, 0) for p in procs):
                    raise hwbench.Refused("a load process died")

    try:
        for p in procs:
            p.start()
        problems = [e for e in [take(ready) for _ in procs] if e]
        if problems:
            raise hwbench.Refused(problems[0])
        before = {k: sum(cpu_seconds(p) for p in v) for k, v in pids.items()}
        read_before = leader_read_bytes(meta_url)
        go.set()
        outs = [take(results) for _ in procs]
        cpu = {k: sum(cpu_seconds(p) for p in v) - before[k] for k, v in pids.items()}
        row = summarize(outs, cpu)
        if spec["op"] == "get" and row["bytes"]:
            row["leader_read_share"] = (leader_read_bytes(meta_url) - read_before) / row["bytes"]
        if stop.is_set():
            row["errors"].append("stopped early: less than %g GiB free" % a.min_free_gib)
        for p in procs:
            p.join(timeout=30)
        return row
    finally:
        stop.set()
        go.set()
        for p in procs:
            if p.is_alive():
                p.terminate()


# ---- processes -----------------------------------------------------------------------------------


def ports(base):
    """Data, data HTTP, raft, metadata HTTP (the layout of hwbench.cluster_configs) and gateway."""
    return [base + n for n in (1, 2, 3, 101, 102, 103, 201, 301, 401)]


def busy_ports(base):
    busy = []
    for port in ports(base):
        with socket.socket() as s:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                s.bind(("127.0.0.1", port))
            except OSError:
                busy.append(port)
    return busy


def tail(path, lines=15):
    try:
        return "\n".join(Path(path).read_text(errors="replace").splitlines()[-lines:])
    except OSError:
        return ""


def stop_process(p):
    if p.poll() is None:
        p.terminate()
        try:
            p.wait(timeout=60)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()


def start_gateway(a, extra, endpoint, work, log):
    port = a.base_port + 401
    argv = [
        a.gateway_bin, "--endpoint", endpoint, "--token-file", str(work / "token"),
        "--buckets-file", str(work / "buckets.json"), "--credentials-file", str(work / "creds.json"),
        "--listen", "127.0.0.1:%d" % port,
    ] + extra
    with open(log, "a") as f:
        start = f.tell()
        proc = subprocess.Popen(argv, stdout=f, stderr=f)
    deadline = time.monotonic() + GATEWAY_START_S  # a loaded host can take far longer than an idle one
    while proc.poll() is None and time.monotonic() < deadline:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=1).close()
            return proc, port
        except OSError:
            time.sleep(0.05)
    code = proc.poll()
    stop_process(proc)
    with open(log, errors="replace") as f:
        f.seek(start)
        said = "\n".join(f.read().splitlines()[-15:])
    why = ("was not listening after %d s" % GATEWAY_START_S if code is None else
           "exited with status %d (does this build have these arguments?)" % code)
    raise hwbench.Refused("the gateway with arguments %s %s:\n%s" % (extra, why, said))


def start_cluster(a, work, out, token, procs):
    cfg_args = argparse.Namespace(listen_ip="127.0.0.1", base_port=a.base_port, backend=a.backend)
    grant = work / "grant.key"
    grant.write_text(secrets.token_hex(32))
    for name, cfg in hwbench.cluster_configs(cfg_args, work, work / "token", grant).items():
        if "metadata" in cfg:
            cfg["metadata"]["gc_interval_secs"] = 2  # reclaim overwritten objects between cells
        (work / (name + ".json")).write_text(json.dumps(cfg))
        with open(out / (name + ".log"), "w") as log:
            procs[name] = subprocess.Popen(
                [a.node_bin, "--config", str(work / (name + ".json"))], stdout=log, stderr=log
            )
    endpoint = "http://127.0.0.1:%d" % (a.base_port + 301)
    last = None
    for _ in range(150):
        if any(p.poll() is not None for p in procs.values()):
            break
        try:
            hwbench.create_fs(endpoint, token)
            return endpoint
        except (OSError, ValueError, KeyError) as e:
            last = e
            time.sleep(0.2)
    logs = "\n".join("--- %s\n%s" % (n, tail(out / (n + ".log"), 5)) for n in procs)
    raise hwbench.Refused("cluster did not start (%s):\n%s" % (last, logs))


# ---- report --------------------------------------------------------------------------------------


def cells(rows):
    """Rows of the same (op, size, concurrency, variant) as one row of medians, in run order."""
    groups = {}
    for r in rows:
        groups.setdefault((r["op"], r["size"], r["concurrency"], r["variant"]), []).append(r)
    out = {}
    for key, group in groups.items():
        merged = {}
        for field in set().union(*group) - {"op", "size", "concurrency", "variant", "errors", "repeat"}:
            values = [r[field] for r in group if r.get(field) is not None]
            if values:
                merged[field] = statistics.median(values)
        out[key] = merged
    return out


def number(row, field, digits=1):
    v = row.get(field)
    return "-" if v is None else "%.*f" % (digits, v)


def cpu_cell(row, name):
    """CPU seconds per GiB, marked when the time behind it is too short to quote."""
    text = number(row, name + "_cpu_s_per_gib", 2)
    return text + " (coarse)" if text != "-" and row[name + "_cpu_s"] < MIN_CPU_S else text


def markdown(env, variants, rows, failures):
    merged = cells(rows)
    all_errors = failures + ["%s %s c%d %s: %s" % (r["op"], size_name(r["size"]), r["concurrency"], r["variant"], e)
                             for r in rows for e in r["errors"]]
    lines = [
        "# Atlas S3 gateway benchmark",
        "",
        "Unreviewed output of `scripts/s3bench.py`. Client, gateway and a whole three-replica cluster shared "
        "one host over loopback. It compares configurations on this host; it is not a performance claim.",
        "",
        "Status: **%s**" % ("INCOMPLETE, see failures" if all_errors else "all cells ran"),
        "",
        "## Environment",
        "",
    ]
    lines += ["- %s: %s" % kv for kv in env.items()]
    lines += ["", "## Variants", ""]
    lines += ["- `%s`: %s" % (n, "`%s`" % " ".join(args) if args else "no extra arguments") for n, args in variants]
    lines += ["", "## Failures", ""] + (["- " + f.replace("\n", "\n  ") for f in all_errors] or ["None recorded."])
    lines += [
        "",
        "## Results",
        "",
        "CPU columns are seconds of CPU per GiB of object data. `leader read share` is the part of the GET "
        "bytes the metadata node returned itself (about 1 on the leader path, about 0 when reads go direct).",
        "",
        "| op | size | conc | variant | ops | MiB/s | ops/s | p50 ms | p99 ms | max ms | gateway CPU s/GiB "
        "| metadata CPU s/GiB | data nodes CPU s/GiB | client cores | leader read share |",
        "|" + "---|" * 15,
    ]
    for (op, size, conc, name), r in merged.items():
        lines.append("| " + " | ".join(
            [op.upper(), size_name(size), str(conc), name, number(r, "ops", 0), number(r, "mib_per_s", 2),
             number(r, "ops_per_s"), number(r, "p50_ms", 2), number(r, "p99_ms", 2), number(r, "max_ms", 2),
             cpu_cell(r, "gateway"), cpu_cell(r, "metadata"), cpu_cell(r, "data"), number(r, "client_cores", 2),
             number(r, "leader_read_share", 2)]) + " |")
    base = variants[0][0]
    if len(variants) > 1:
        lines += [
            "",
            "## Against `%s`" % base,
            "",
            "Ratios to the first variant: MiB/s above 1 is faster; p50 and CPU per GiB below 1 are better.",
            "",
            "| op | size | conc | variant | MiB/s | p50 | gateway CPU s/GiB | metadata CPU s/GiB |",
            "|" + "---|" * 8,
        ]
        for (op, size, conc, name), r in merged.items():
            b = merged.get((op, size, conc, base))
            if name == base or not b:
                continue
            ratios = ["%.2f" % (r[f] / b[f]) if r.get(f) is not None and b.get(f) else "-"
                      for f in ("mib_per_s", "p50_ms", "gateway_cpu_s_per_gib", "metadata_cpu_s_per_gib")]
            lines.append("| %s | %s | %d | %s | %s |" % (op.upper(), size_name(size), conc, name, " | ".join(ratios)))
    return "\n".join(lines) + "\n"


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def environment(a, data_dir):
    host = hwbench.Host()

    def cmd(*argv):
        return (host.output(list(argv)) or "").strip()

    cpu = cmd("sysctl", "-n", "machdep.cpu.brand_string") or next(
        (line.split(":", 1)[1].strip() for line in (host.read("/proc/cpuinfo") or "").splitlines()
         if line.startswith("model name")), platform.machine())
    return {
        "date (UTC)": time.strftime("%Y-%m-%d %H:%M:%S", time.gmtime()),
        "commit of this checkout": cmd("git", "-C", str(hwbench.REPO), "rev-parse", "HEAD") or "unknown",
        "uncommitted changes": "yes" if cmd("git", "-C", str(hwbench.REPO), "status", "--porcelain") else "no",
        "system": "%s %s %s" % (platform.system(), platform.release(), platform.machine()),
        "CPU": "%s, %d logical" % (cpu, os.cpu_count()),
        "load average at start": "%.2f %.2f %.2f" % os.getloadavg(),
        "node binary sha256": sha256_file(a.node_bin),
        "gateway binary sha256": sha256_file(a.gateway_bin),
        "data directory": data_dir,
        "arguments": json.dumps({k: v for k, v in vars(a).items() if k != "variant"}, sort_keys=True),
    }


# ---- run -----------------------------------------------------------------------------------------


def run(a):
    for flag, path in (("--node-bin", a.node_bin), ("--gateway-bin", a.gateway_bin)):
        if not os.path.isfile(path) or not os.access(path, os.X_OK):
            raise hwbench.Refused("%s must name a built binary (got %s); this script builds nothing" % (flag, path))
    if busy_ports(a.base_port):
        raise hwbench.Refused("ports %s are in use (--base-port)" % busy_ports(a.base_port))
    data_dir = os.path.realpath(a.dir or tempfile.gettempdir())
    if not os.path.isdir(data_dir) or free_gib(data_dir) < a.min_free_gib:
        raise hwbench.Refused("--dir %s must exist with at least %g GiB free" % (data_dir, a.min_free_gib))
    out = Path(a.out or "s3bench-" + time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())).resolve()
    out.mkdir(parents=True, exist_ok=False)
    env = environment(a, data_dir)
    rows, failures, procs = [], [], {}

    def save():
        (out / "results.json").write_text(json.dumps(
            {"environment": env, "variants": a.variant, "rows": rows, "failures": failures}, indent=2))
        (out / "report.md").write_text(markdown(env, a.variant, rows, failures))

    with tempfile.TemporaryDirectory(prefix="atlas-s3bench-", dir=data_dir) as tmp:
        work = Path(tmp)
        token, secret = secrets.token_hex(32), secrets.token_hex(24)
        for name, text in (
            ("token", token),
            ("buckets.json", json.dumps([{"bucket": BUCKET, "fs": "hwbench"}])),
            ("creds.json", json.dumps([{"access_key": ACCESS_KEY, "secret_key": secret}])),
        ):
            with os.fdopen(os.open(work / name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
                f.write(text)
        try:
            endpoint = start_cluster(a, work, out, token, procs)
            # Fail on a rejected gateway argument before measuring anything.
            for name, extra in a.variant:
                proc, _ = start_gateway(a, extra, endpoint, work, out / ("gateway-%s.log" % name))
                stop_process(proc)
            matrix = [(r, s, c) for r in range(a.repeat) for s in a.sizes for c in a.concurrency]
            for index, (repeat, size, conc) in enumerate(matrix):
                # Alternate the order so that no variant always runs on the fuller, warmer cluster.
                for name, extra in (a.variant if index % 2 == 0 else a.variant[::-1]):
                    cell = "%s c%d %s" % (size_name(size), conc, name)
                    want = a.min_free_gib + need_gib(a, size, conc)
                    for _ in range(30):  # give GC a moment before judging the disk
                        if free_gib(work) >= want:
                            break
                        time.sleep(1)
                    else:
                        failures.append("%s skipped: needs %.1f GiB free, %.1f GiB are" % (cell, want, free_gib(work)))
                        continue
                    proc, port = start_gateway(a, extra, endpoint, work, out / ("gateway-%s.log" % name))
                    try:
                        pids = {
                            "gateway": [proc.pid],
                            "metadata": [procs["m1"].pid],
                            "data": [procs[n].pid for n in ("d1", "d2", "d3")],
                        }
                        prefix = "%s-%d/%s-c%d" % (name, repeat, size_name(size), conc)
                        for op in ("put", "get"):
                            print("==> %s %s" % (op.upper(), cell), file=sys.stderr)
                            max_ops = sys.maxsize
                            if op == "put":
                                max_ops = max(1, a.max_put_mib * UNITS["M"] // (size * conc))
                            spec = {"port": port, "secret": secret, "size": size, "keys": a.keys, "op": op,
                                    "prefix": prefix, "duration": a.duration, "max_ops": max_ops}
                            row = run_clients(a, spec, conc, pids, endpoint, work)
                            rows.append(dict(row, op=op, size=size, concurrency=conc, variant=name, repeat=repeat))
                        s3 = S3(port, secret)
                        for w in range(conc):
                            for n in range(a.keys):
                                status, _ = s3.request("DELETE", object_key(prefix, w, n))
                                if status != 204:
                                    failures.append("%s: DELETE returned HTTP %d" % (cell, status))
                    finally:
                        stop_process(proc)
                    save()
                    dead = [n for n, p in procs.items() if p.poll() is not None]
                    if dead:
                        raise hwbench.Refused("node(s) %s exited; see the logs" % ", ".join(dead))
        except (OSError, hwbench.Refused, subprocess.SubprocessError, http.client.HTTPException) as e:
            failures.append(str(e))
        except BaseException as e:
            failures.append("interrupted: %r" % e)
            raise
        finally:
            for p in procs.values():
                stop_process(p)
            save()
            print("report: %s" % (out / "report.md"), file=sys.stderr)
    for f in failures:
        print("failed: %s" % f, file=sys.stderr)
    return hwbench.EXIT_FAILED if failures or any(r["errors"] for r in rows) else 0


def main(argv=None):
    a = parse(argv)

    def interrupt(*_):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, interrupt)
    try:
        return run(a)
    except (hwbench.Refused, FileExistsError) as e:
        print("refusing: %s" % e, file=sys.stderr)
        return hwbench.EXIT_PREREQ


if __name__ == "__main__":
    sys.exit(main())

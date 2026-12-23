#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""Hardware benchmarks for NVMe, RDMA and GPUDirect Storage hosts (docs/NATIVE_HWBENCH.md).

  hwbench.py check  ...   test the prerequisites only
  hwbench.py serve  ...   storage host: a throwaway atlas-native cluster for the rdma stage
  hwbench.py run    ...   run the stages and write <out>/report.md

Linux only, python3 standard library only. It never formats anything. It opens a block device only
when --device names it, and writes to it only with --write-device and a confirmation typed at a
terminal.
"""

import argparse
import datetime
import hashlib
import json
import os
import platform
import resource
import secrets
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
STAGES = ("nvme", "backends", "rdma", "gds")
EXIT_FAILED, EXIT_USAGE, EXIT_PREREQ = 1, 2, 3
MIN_MEMLOCK = 64 << 20
# A run "used RDMA" if the HCA port counters moved by at least this share of the bytes fio moved.
RDMA_SHARE = 0.5


class Refused(Exception):
    """A prerequisite or safety rule is not met; nothing further is done."""


class Host:
    """Everything read from or run on this machine, so the tests can replace it."""

    def __init__(self, root="/"):
        self.root = Path(root)

    def path(self, p):
        return self.root / str(p).lstrip("/")

    def read(self, p):
        try:
            return self.path(p).read_text().strip()
        except (OSError, UnicodeDecodeError):
            return None

    def listdir(self, p):
        try:
            return sorted(os.listdir(self.path(p)))
        except OSError:
            return []

    def which(self, name):
        return shutil.which(name)

    def output(self, argv):
        """Standard output of a command, or None if it is missing or fails."""
        try:
            r = subprocess.run(argv, capture_output=True, text=True, timeout=120)
        except (OSError, subprocess.SubprocessError):
            return None
        return r.stdout if r.returncode == 0 else None

    def is_block(self, p):
        try:
            return stat.S_ISBLK(os.stat(p).st_mode)
        except OSError:
            return False

    def is_dir(self, p):
        return os.path.isdir(p)

    def is_executable(self, p):
        return os.path.isfile(p) and os.access(p, os.X_OK)

    def memlock(self):
        soft = resource.getrlimit(resource.RLIMIT_MEMLOCK)[0]
        return None if soft == resource.RLIM_INFINITY else soft

    def system(self):
        return platform.system()


def parser():
    p = argparse.ArgumentParser(
        prog="hwbench.py",
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        allow_abbrev=False,
    )
    sub = p.add_subparsers(dest="command", required=True)
    for name in ("check", "run", "serve"):
        s = sub.add_parser(name, allow_abbrev=False)
        s.add_argument("--dir", help="directory on an NVMe filesystem for benchmark files")
        s.add_argument("--rdma-dev", help="RDMA device, e.g. mlx5_0")
        s.add_argument("--rdma-port", type=int, default=1)
        s.add_argument("--gid-index", type=int, default=1)
        s.add_argument("--node-bin", help="atlas-native-node built with --features io-uring,rdma")
        s.add_argument("--out", help="report directory (default ./hwbench-<UTC time>)")
        if name == "serve":
            s.add_argument("--listen-ip", help="IPv4 address of the RDMA interface")
            s.add_argument("--base-port", type=int, default=17100)
            s.add_argument("--backend", choices=("file", "io_uring"), default="io_uring")
            continue
        s.add_argument("--stages", default=",".join(STAGES), help="comma-separated: %(default)s")
        s.add_argument("--device", help="NVMe block device for raw fio, e.g. /dev/nvme1n1")
        s.add_argument(
            "--write-device",
            action="store_true",
            help="also WRITE to --device, destroying its data (asks for a typed confirmation)",
        )
        s.add_argument("--size", default="4G", help="fio file or device region (default 4G)")
        s.add_argument("--runtime", type=int, default=30, help="seconds per timed fio job")
        s.add_argument("--bench-mib", type=int, default=1024, help="BENCH_MIB for bench.sh")
        s.add_argument("--mount-bin", help="atlas-native-mount built with --features fuse,rdma")
        s.add_argument("--endpoint", help="metadata HTTP URL of the cluster under test")
        s.add_argument("--fs", help="filesystem id on that cluster")
        s.add_argument("--token-file", help="bearer token file for that cluster")
        s.add_argument("--gds-tools", default="/usr/local/cuda/gds/tools")
        s.add_argument("--gpu", type=int, default=0)
    return p


def parse(argv):
    p = parser()
    a = p.parse_args(argv)
    if a.command == "serve":
        for need in ("dir", "node_bin", "listen_ip", "rdma_dev"):
            if not getattr(a, need):
                p.error("serve needs --%s" % need.replace("_", "-"))
        a.stages, a.device, a.write_device = [], None, False
        return a
    a.stages = [s for s in a.stages.split(",") if s]
    bad = [s for s in a.stages if s not in STAGES]
    if bad or not a.stages:
        p.error("--stages takes %s (got %r)" % (",".join(STAGES), ",".join(bad)))
    if a.write_device and not a.device:
        p.error("--write-device needs --device")
    if a.device and "nvme" not in a.stages:
        p.error("--device is only used by the nvme stage")
    if a.runtime <= 0 or a.bench_mib <= 0:
        p.error("--runtime and --bench-mib must be positive")
    if not (a.size[-1:] in "MG" and a.size[:-1].isdigit() and int(a.size[:-1]) > 0):
        p.error("--size is a number followed by M or G")
    return a


# ---- prerequisites -------------------------------------------------------------------------------


def lsblk(host, device, inverse=False):
    argv = ["lsblk", "-J", "-o", "NAME,PATH,TYPE,TRAN,FSTYPE,MOUNTPOINT,MODEL"]
    if inverse:
        argv.append("-s")
    out = host.output(argv + [device])
    try:
        return json.loads(out)["blockdevices"]
    except (TypeError, ValueError, KeyError):
        return None


def walk(nodes):
    for n in nodes or []:
        yield n
        yield from walk(n.get("children"))


def dir_problems(host, d):
    if not d:
        return ["--dir is required (a directory on an NVMe filesystem)"]
    real = os.path.realpath(d)
    if not host.is_dir(real) or real == "/" or real.startswith("/dev/") or ":" in real:
        return ["--dir %s must be an existing directory, not /, not under /dev, without ':'" % d]
    src = (host.output(["findmnt", "-n", "-o", "SOURCE", "-T", real]) or "").strip()
    src = src.split("[")[0]
    if not src.startswith("/dev/"):
        return ["--dir %s is not on a local block device (source %r)" % (d, src or "unknown")]
    disks = [n for n in walk(lsblk(host, src, inverse=True)) if n.get("type") == "disk"]
    if not disks or any(not n["name"].startswith("nvme") for n in disks):
        names = ", ".join(n["name"] for n in disks) or "unknown"
        return ["--dir %s is not backed only by NVMe disks (found: %s)" % (d, names)]
    return []


def device_problems(host, device, write):
    real = os.path.realpath(device)
    if not host.is_block(real):
        return ["--device %s is not a block device" % device]
    nodes = lsblk(host, real)
    if not nodes:
        return ["cannot inspect --device %s with lsblk" % device]
    top = nodes[0]
    problems = []
    if not top.get("name", "").startswith("nvme") or top.get("type") not in ("disk", "part"):
        problems.append("--device %s is not an NVMe disk or partition" % device)
    if not write:
        return problems
    everything = list(walk(nodes))
    if any(n.get("mountpoint") for n in everything):
        problems.append("--device %s is mounted or used as swap; refusing to write" % device)
    if any(n.get("fstype") for n in everything):
        problems.append("--device %s holds a filesystem or volume signature; refusing to write" % device)
    if len(everything) > 1:
        problems.append("--device %s has partitions or is part of another device; refusing to write" % device)
    for n in everything:
        if host.listdir("/sys/class/block/%s/holders" % n.get("name")):
            problems.append("--device %s is held by another device; refusing to write" % device)
    return problems


def rdma_problems(host, a):
    devs = host.listdir("/sys/class/infiniband")
    if not devs:
        return ["no RDMA device (/sys/class/infiniband is empty)"]
    if not a.rdma_dev:
        return ["--rdma-dev is required (found: %s)" % ", ".join(devs)]
    if a.rdma_dev not in devs:
        return ["--rdma-dev %s not found (found: %s)" % (a.rdma_dev, ", ".join(devs))]
    problems = []
    if a.rdma_dev.startswith(("rxe", "siw")):
        problems.append("%s is software RDMA; this benchmark needs a hardware adapter" % a.rdma_dev)
    base = "/sys/class/infiniband/%s/ports/%d" % (a.rdma_dev, a.rdma_port)
    state = host.read(base + "/state") or ""
    if "ACTIVE" not in state:
        problems.append("%s port %d is not ACTIVE (%r)" % (a.rdma_dev, a.rdma_port, state))
    gid = host.read("%s/gids/%d" % (base, a.gid_index)) or ""
    if not gid.replace(":", "").strip("0"):
        problems.append("GID index %d of %s is empty (see show_gids)" % (a.gid_index, a.rdma_dev))
    # Atlas has no device option: both ends open the first device libibverbs lists.
    if a.rdma_port != 1:
        problems.append("Atlas uses port 1 only (--rdma-port %d)" % a.rdma_port)
    if len(devs) > 1:
        listed = (host.output(["ibv_devices"]) or "").splitlines()[2:]
        first = listed[0].split()[0] if listed and listed[0].split() else None
        if first != a.rdma_dev:
            problems.append(
                "Atlas opens the first device of ibv_devices (%s), not %s" % (first or "unknown", a.rdma_dev)
            )
    limit = host.memlock()
    if limit is not None and limit < MIN_MEMLOCK:
        problems.append(
            "RLIMIT_MEMLOCK is %d KiB; RDMA falls back to TCP below 64 MiB (ulimit -l unlimited)" % (limit >> 10)
        )
    return problems


def binary_problems(host, value, flag):
    if value and host.is_executable(value):
        return []
    return ["%s must name a built, executable binary (got %r); this script builds nothing" % (flag, value)]


def io_uring_problems(host):
    if (host.read("/proc/sys/kernel/io_uring_disabled") or "0") != "0":
        return ["io_uring is restricted (sysctl kernel.io_uring_disabled)"]
    if "io_uring" not in (host.output(["fio", "--enghelp"]) or "").split():
        return ["this fio has no io_uring engine"]
    return []


def check(host, a):
    """Every unmet prerequisite of the selected command, as readable lines."""
    if host.system() != "Linux":
        return ["Linux is required (this is %s)" % host.system()]
    if a.command == "serve":
        return (
            dir_problems(host, a.dir)
            + rdma_problems(host, a)
            + binary_problems(host, a.node_bin, "--node-bin")
            + ([] if a.listen_ip.count(".") == 3 and not a.listen_ip.startswith(("127.", "0.")) else
               ["--listen-ip must be the IPv4 address of the RDMA interface"])
        )
    out = []
    need_fio = set(a.stages) & {"nvme", "backends", "rdma"}
    if need_fio and not host.which("fio"):
        out.append("fio is not installed")
    if set(a.stages) & {"nvme", "backends", "gds"}:
        out += dir_problems(host, a.dir)
    if need_fio and host.which("fio"):
        out += io_uring_problems(host)
    if a.device:
        out += device_problems(host, a.device, a.write_device)
    if "backends" in a.stages and not (os.environ.get("BENCH_CARGO") or host.which("cargo")):
        out.append("backends needs cargo (or BENCH_CARGO) for deploy/native/bench.sh")
    if "rdma" in a.stages:
        out += rdma_problems(host, a)
        out += binary_problems(host, a.mount_bin, "--mount-bin")
        if not host.path("/dev/fuse").exists() or not host.which("fusermount3"):
            out.append("FUSE is missing (/dev/fuse and fusermount3)")
        url = urllib.parse.urlparse(a.endpoint or "")
        if url.scheme not in ("http", "https") or not url.hostname:
            out.append("--endpoint (http://IP:PORT of the cluster; see `serve`) is required")
        elif url.hostname == "localhost" or url.hostname.startswith("127."):
            out.append("--endpoint is loopback; RDMA needs the adapter's address")
        if not a.fs:
            out.append("--fs is required")
        if not a.token_file or not os.path.isfile(a.token_file):
            out.append("--token-file is required")
    if "gds" in a.stages:
        if not any(n.startswith("nvidia") and n[6:].isdigit() for n in host.listdir("/dev")):
            out.append("no NVIDIA GPU (/dev/nvidia<N>)")
        modules = [line.split(" ")[0] for line in (host.read("/proc/modules") or "").splitlines()]
        if "nvidia_fs" not in modules:
            out.append("the nvidia_fs kernel module is not loaded")
        for tool in ("gdsio", "gdscheck"):
            if not host.is_executable(os.path.join(a.gds_tools, tool)):
                out.append("%s not found in %s (--gds-tools)" % (tool, a.gds_tools))
    return out


def confirm_device_write(host, a, stdin=None, stdout=None):
    """The one gate before any write to a block device. There is no flag or variable to skip it."""
    stdin, stdout = stdin or sys.stdin, stdout or sys.stdout
    if not stdin.isatty():
        raise Refused("--write-device needs a terminal to type the confirmation; nothing was written")
    real = os.path.realpath(a.device)
    model = ((lsblk(host, real) or [{}])[0].get("model") or "unknown model").strip()
    phrase = "destroy %s" % real
    stdout.write(
        "\nfio will OVERWRITE the first %s of %s (%s). Data there is lost.\n"
        "Type exactly '%s' to continue: " % (a.size, real, model, phrase)
    )
    stdout.flush()
    if stdin.readline().rstrip("\n") != phrase:
        raise Refused("confirmation did not match; nothing was written")
    problems = device_problems(host, real, True)
    if problems:
        raise Refused("; ".join(problems))


# ---- fio -----------------------------------------------------------------------------------------


def fio_argv(a, name, target, rw, bs, engine, depth, timed=True, readonly=False):
    argv = [
        "fio", "--name=" + name, "--filename=" + str(target), "--rw=" + rw, "--bs=" + bs,
        "--ioengine=" + engine, "--iodepth=%d" % depth, "--direct=1", "--size=" + a.size,
        "--numjobs=1", "--output-format=json",
    ]
    if timed:
        argv += ["--time_based", "--runtime=%d" % a.runtime]
    if readonly:
        argv.append("--readonly")
    return argv


ENGINES = (("psync", 1), ("io_uring", 1), ("io_uring", 32))


def nvme_jobs(a, target, writes, device):
    """(name, argv) for one target. On a device with writes off, every job carries --readonly."""
    ro = device and not writes
    jobs = []
    if writes:
        jobs.append(("prepare", fio_argv(a, "prepare", target, "write", "1m", "psync", 1, timed=False)))
    for engine, depth in ENGINES:
        for rw, bs in (("write", "1m"), ("read", "1m"), ("randwrite", "4k"), ("randread", "4k")):
            if "write" in rw and not writes:
                continue
            name = "%s-%s-%s-qd%d" % (rw, bs, engine, depth)
            jobs.append((name, fio_argv(a, name, target, rw, bs, engine, depth, readonly=ro)))
    return jobs


def fio_summary(doc):
    job = doc["jobs"][0]
    out = []
    for direction in ("write", "read"):
        s = job.get(direction) or {}
        if not s.get("io_bytes"):
            continue
        pc = (s.get("clat_ns") or {}).get("percentile") or {}

        def ms(key):
            return round(pc[key] / 1e6, 3) if key in pc else None

        out.append(
            {
                "direction": direction, "bytes": s["io_bytes"], "mib_per_s": round(s["bw_bytes"] / 1048576, 2),
                "iops": round(s["iops"], 1), "p50_ms": ms("50.000000"), "p99_ms": ms("99.000000"),
                "p99_9_ms": ms("99.900000"),
            }
        )
    return out


def run_fio(report, stage, label, name, argv):
    print("==> %s %s %s" % (stage, label, name), file=sys.stderr)
    r = subprocess.run(argv, capture_output=True, text=True)
    (report.raw / ("%s-%s-%s.json" % (stage, label, name))).write_text(r.stdout or r.stderr)
    row = {"stage": stage, "target": label, "job": name, "command": argv}
    try:
        if r.returncode != 0:
            raise ValueError(r.stderr.strip()[-500:])
        row["results"] = fio_summary(json.loads(r.stdout[r.stdout.find("{"):]))
        if not row["results"]:
            raise ValueError("fio moved no data")
    except (ValueError, KeyError, IndexError) as e:
        row["error"] = str(e) or "unreadable fio output"
    report.rows.append(row)
    return row


# ---- report --------------------------------------------------------------------------------------


class Report:
    def __init__(self, out):
        self.out = Path(out).resolve()
        self.raw = self.out / "raw"
        self.raw.mkdir(parents=True, exist_ok=False)
        self.rows, self.notes, self.blocks, self.failures = [], [], [], []
        self.env = {}

    def failed(self):
        return bool(self.failures) or any("error" in r for r in self.rows)

    def markdown(self):
        lines = [
            "# Atlas hardware benchmark",
            "",
            "Unreviewed output of `scripts/hwbench.py`. Do not publish a number without its environment and notes.",
            "",
            "Status: **%s**" % ("INCOMPLETE, see failures and errors" if self.failed() else "all selected jobs ran"),
            "",
            "## Environment",
            "",
        ]
        for k, v in self.env.items():
            lines += ["### " + k, "", "```", str(v).rstrip() or "(unavailable)", "```", ""]
        lines += ["## Failures", ""] + (["- " + f for f in self.failures] or ["None recorded."]) + [""]
        lines += ["## Notes", ""] + (["- " + n for n in self.notes] or ["None."]) + [""]
        lines += [
            "## fio",
            "",
            "| stage | target | job | dir | MiB/s | IOPS | p50 ms | p99 ms | p99.9 ms | note |",
            "|---|---|---|---|---|---|---|---|---|---|",
        ]
        for row in self.rows:
            head = "| %s | %s | %s |" % (row["stage"], row["target"], row["job"])
            if "error" in row:
                lines.append(head + " | | | | | | ERROR: %s |" % row["error"].replace("\n", " ").replace("|", "/"))
                continue
            for r in row["results"]:
                cells = [r[k] for k in ("direction", "mib_per_s", "iops", "p50_ms", "p99_ms", "p99_9_ms")]
                lines.append(head + " %s | %s |" % (" | ".join(str(c) for c in cells), row.get("note", "")))
        for title, text in self.blocks:
            lines += ["", "## " + title, "", "```", text.rstrip(), "```"]
        lines += ["", "## Commands", "", "```"]
        lines += [" ".join(row["command"]) for row in self.rows]
        lines += ["```", ""]
        return "\n".join(lines)

    def write(self):
        (self.out / "report.md").write_text(self.markdown())


def environment(host, a):
    def cmd(*argv):
        return (host.output(list(argv)) or "").strip()

    env = {
        "date (UTC)": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "arguments": json.dumps(vars(a), sort_keys=True),
        "commit": cmd("git", "-C", str(REPO), "rev-parse", "HEAD"),
        "uncommitted changes": cmd("git", "-C", str(REPO), "status", "--porcelain") or "none reported",
        "kernel": cmd("uname", "-srvm"),
        "os": host.read("/etc/os-release"),
        "cpu": cmd("lscpu"),
        "memory": "\n".join((host.read("/proc/meminfo") or "").splitlines()[:3]),
        "load average": host.read("/proc/loadavg"),
        "cpu governor": host.read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        "block devices": cmd("lsblk", "-o", "NAME,TYPE,TRAN,ROTA,SIZE,MODEL,FSTYPE,MOUNTPOINT"),
        "NVMe PCIe links": "\n".join(
            "%s %s x%s" % (
                n,
                host.read("/sys/class/nvme/%s/device/current_link_speed" % n),
                host.read("/sys/class/nvme/%s/device/current_link_width" % n),
            )
            for n in host.listdir("/sys/class/nvme")
        ),
        "RDMA devices": cmd("ibv_devinfo"),
        "GPUs": cmd("nvidia-smi", "--query-gpu=name,driver_version", "--format=csv"),
        "fio": cmd("fio", "--version"),
    }
    if a.dir:
        env["--dir filesystem"] = cmd("findmnt", "-T", os.path.realpath(a.dir), "-o", "TARGET,SOURCE,FSTYPE,OPTIONS")
    for flag in ("node_bin", "mount_bin"):
        p = getattr(a, flag, None)
        if p and os.path.isfile(p):
            digest = hashlib.sha256()
            with open(p, "rb") as f:
                for chunk in iter(lambda: f.read(1 << 20), b""):
                    digest.update(chunk)
            env[flag + " sha256"] = digest.hexdigest()
    return env


# ---- stages --------------------------------------------------------------------------------------


def stage_nvme(host, a, report, work):
    target = work / "fio.data"
    for name, argv in nvme_jobs(a, target, writes=True, device=False):
        run_fio(report, "nvme", "file", name, argv)
    if target.exists():
        target.unlink()
    if a.device:
        real = os.path.realpath(a.device)
        if a.write_device:
            problems = device_problems(host, real, True)
            if problems:
                raise Refused("; ".join(problems))
        else:
            report.notes.append(
                "%s was only read. Reads of never-written or trimmed blocks do not reach the flash." % real
            )
        for name, argv in nvme_jobs(a, real, writes=a.write_device, device=True):
            run_fio(report, "nvme", "device", name, argv)


def stage_backends(host, a, report, work):
    d = work / "backends"
    d.mkdir()
    out = report.raw / "bench.json"
    env = dict(
        os.environ, BENCH_DIR=str(d), OUT=str(out), BENCH_MIB=str(a.bench_mib),
        ATLAS_BENCH_BACKEND="all", CARGO_FEATURES="io-uring",
    )
    env.pop("FIO_SIZE", None)
    r = subprocess.run(["bash", str(REPO / "deploy/native/bench.sh")], env=env, cwd=str(REPO))
    if r.returncode != 0 or not out.exists():
        report.failures.append("deploy/native/bench.sh failed (exit %d)" % r.returncode)
        return
    text = out.read_text()
    doc = json.loads(text)
    got = {b.get("backend") for b in doc.get("atlas", []) if "skipped" not in b}
    for name in ("file", "aligned", "io_uring"):
        if name not in got:
            report.failures.append("backends: no result for the %s backend" % name)
    if not doc.get("fio"):
        report.failures.append("backends: bench.sh recorded no fio baseline")
    report.blocks.append(("Atlas file, aligned and io_uring backends (deploy/native/bench.sh)", text))


def rdma_counters(host, a):
    """(transmitted, received) payload bytes of the port; the files count 4-byte words."""
    base = "/sys/class/infiniband/%s/ports/%d/counters/" % (a.rdma_dev, a.rdma_port)
    values = [host.read(base + n) for n in ("port_xmit_data", "port_rcv_data")]
    if not all(v and v.isdigit() for v in values):
        return None
    return tuple(int(v) * 4 for v in values)


def wire_share(before, after, results):
    """Port bytes moved per byte fio moved, in the direction of the data; None if unknown."""
    if before is None or after is None:
        return None
    payload = sum(r["bytes"] for r in results)
    moved = sum(
        after[0 if r["direction"] == "write" else 1] - before[0 if r["direction"] == "write" else 1]
        for r in results
    )
    return moved / payload if payload else None


def rdma_verdict(tcp_share, rdma_share):
    """Whether the counters show that the --rdma run used RDMA and the other did not."""
    if rdma_share is None or tcp_share is None:
        return "UNVERIFIED: no port counters"
    if rdma_share < RDMA_SHARE:
        return "NOT RDMA: the --rdma run fell back to TCP or bypassed the adapter"
    if tcp_share >= RDMA_SHARE:
        return "UNVERIFIED: the counters also move for TCP on this adapter"
    return "verified by port counters"


def local_addresses(host):
    out = host.output(["ip", "-o", "addr"]) or ""
    return {f[3].split("/")[0] for f in (line.split() for line in out.splitlines()) if len(f) > 3}


def mount_argv(a, mountpoint, rdma):
    argv = [
        a.mount_bin, "--endpoint", a.endpoint, "--fs", a.fs, "--token-file", a.token_file,
        "--direct-reads", "--direct-writes",
    ]
    if rdma:
        argv += ["--rdma", "--rdma-gid-index", str(a.gid_index)]
    return argv + [str(mountpoint)]


def rdma_jobs(a, target):
    return [
        ("write-4m-qd1", fio_argv(a, "write", target, "write", "4m", "psync", 1, timed=False)),
        ("read-4m-qd1", fio_argv(a, "read", target, "read", "4m", "psync", 1)),
        ("read-4m-qd8", fio_argv(a, "read8", target, "read", "4m", "io_uring", 8)),
        ("randread-64k-qd8", fio_argv(a, "rand", target, "randread", "64k", "io_uring", 8)),
    ]


def stage_rdma(host, a, report, work):
    if urllib.parse.urlparse(a.endpoint).hostname in local_addresses(host):
        report.notes.append(
            "rdma: the endpoint is on THIS host. TCP stays in the kernel while RDMA loops through the "
            "adapter, so this is not a transport comparison. Run the cluster on a second host."
        )
    report.notes.append(
        "rdma: the storage host's environment is environment.json in its `serve` directory; keep it with this."
    )
    # Not inside `work`: its recursive cleanup would delete the cluster's files through a mount
    # that failed to unmount. This directory is only ever removed with rmdir.
    mnt = Path(tempfile.mkdtemp(prefix="atlas-hwbench-mnt-"))
    rows = {}
    for transport in ("tcp", "rdma"):
        log = report.raw / ("mount-%s.log" % transport)
        with open(log, "w") as f:
            proc = subprocess.Popen(mount_argv(a, mnt, transport == "rdma"), stdout=f, stderr=f)
        try:
            for _ in range(100):
                if os.path.ismount(mnt) or proc.poll() is not None:
                    break
                time.sleep(0.2)
            if not os.path.ismount(mnt):
                report.failures.append("rdma: the %s mount did not come up (see %s)" % (transport, log))
                continue
            with tempfile.TemporaryDirectory(prefix="hwbench-", dir=str(mnt)) as d:
                for name, argv in rdma_jobs(a, Path(d) / "fio.data"):
                    before = rdma_counters(host, a)
                    row = run_fio(report, "rdma", transport, name, argv)
                    share = wire_share(before, rdma_counters(host, a), row.get("results", []))
                    rows.setdefault(name, {})[transport] = (row, share)
        finally:
            subprocess.run(["fusermount3", "-u", str(mnt)], capture_output=True)
            try:
                proc.wait(timeout=30)
            except subprocess.TimeoutExpired:
                proc.terminate()
                proc.wait(timeout=30)
        report.blocks.append(("atlas-native-mount log (%s)" % transport, log.read_text()[-4000:]))
    try:
        os.rmdir(mnt)
    except OSError as e:
        report.failures.append("rdma: %s was not removed, check that it is unmounted: %s" % (mnt, e))
    for name, pair in rows.items():
        verdict = rdma_verdict(pair.get("tcp", (None, None))[1], pair.get("rdma", (None, None))[1])
        for transport, (row, share) in pair.items():
            row["note"] = "port bytes per fio byte: %s" % ("?" if share is None else "%.2f" % share)
        if "rdma" in pair:
            pair["rdma"][0]["note"] += "; " + verdict
        if verdict != "verified by port counters":
            report.failures.append("rdma %s: %s" % (name, verdict))


def gds_argv(a, target, xfer, io):
    """gdsio: xfer 0 is GPUDirect, 2 is storage->CPU->GPU; io 0 reads, 1 writes."""
    return [
        os.path.join(a.gds_tools, "gdsio"), "-f", str(target), "-d", str(a.gpu), "-w", "4",
        "-s", a.size, "-i", "1M", "-x", str(xfer), "-I", str(io),
    ]


def stage_gds(host, a, report, work):
    report.notes.append(
        "gds: measures this host's cuFile stack with NVIDIA's gdsio. Atlas has no GPU data path, so "
        "these are NOT Atlas results. Check the XferType each line reports and cufile.log for compat mode."
    )
    target = work / "gds.data"
    text = [host.output([os.path.join(a.gds_tools, "gdscheck"), "-p"]) or "gdscheck -p failed"]
    for xfer, io in ((0, 1), (0, 0), (2, 1), (2, 0)):
        argv = gds_argv(a, target, xfer, io)
        print("==> gds " + " ".join(argv), file=sys.stderr)
        r = subprocess.run(argv, capture_output=True, text=True, cwd=str(report.raw))
        text.append("$ %s\n%s%s" % (" ".join(argv), r.stdout, r.stderr))
        if r.returncode != 0 or "Throughput" not in r.stdout:
            report.failures.append("gds: gdsio -x %d -I %d failed (exit %d)" % (xfer, io, r.returncode))
    report.blocks.append(("GPUDirect Storage (gdscheck, gdsio)", "\n".join(text)))


STAGE_FNS = {"nvme": stage_nvme, "backends": stage_backends, "rdma": stage_rdma, "gds": stage_gds}


def default_out(a):
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    return a.out or "hwbench-" + stamp


def run(host, a):
    if a.write_device:
        confirm_device_write(host, a)
    report = Report(default_out(a))
    report.env = environment(host, a)
    base = os.path.realpath(a.dir) if a.dir else None
    try:
        with tempfile.TemporaryDirectory(prefix="atlas-hwbench-", dir=base) as work:
            for stage in STAGES:
                if stage not in a.stages:
                    continue
                try:
                    STAGE_FNS[stage](host, a, report, Path(work))
                except (OSError, ValueError, subprocess.SubprocessError, Refused) as e:
                    report.failures.append("%s: %s" % (stage, e))
    except BaseException as e:
        report.failures.append("interrupted: %r" % e)
        raise
    finally:
        for stage in STAGES:
            if stage not in a.stages:
                report.notes.append("stage %s was not selected" % stage)
        report.write()
        print("report: %s" % (report.out / "report.md"), file=sys.stderr)
    return EXIT_FAILED if report.failed() else 0


# ---- serve ---------------------------------------------------------------------------------------


def cluster_configs(a, work, token, grant):
    """One metadata node and three data nodes (files under `work`, three replicas)."""
    ip, base = a.listen_ip, a.base_port
    common = {"api_token_file": str(token), "grant_key_file": str(grant)}
    configs = {}
    for i in (1, 2, 3):
        d = work / ("d%d" % i)
        configs["d%d" % i] = dict(
            common, node_id="d%d" % i, data_dir=str(d), http_listen="%s:%d" % (ip, base + 100 + i),
            data_node={
                "listen": "%s:%d" % (ip, base + i),
                "devices": [{"path": str(d / "dev0.data"), "backend": a.backend}],
            },
        )
    raft = "127.0.0.1:%d" % (base + 201)
    configs["m1"] = dict(
        common, node_id="m1", data_dir=str(work / "m1"), http_listen="%s:%d" % (ip, base + 301),
        metadata={
            "listen": raft, "peers": {"m1": raft}, "replicas": 3,
            "data_nodes": [{"id": "d%d" % i, "addr": "%s:%d" % (ip, base + i)} for i in (1, 2, 3)],
        },
    )
    return configs


def create_fs(endpoint, token):
    req = urllib.request.Request(
        endpoint + "/v1/fs",
        data=json.dumps({"name": "hwbench", "id": "hwbench"}).encode(),
        headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=10) as r:
        return json.load(r)["id"]


def serve(host, a):
    out = Path(default_out(a)).resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    token, grant = out / "token", out / "grant.key"
    for p in (token, grant):
        with os.fdopen(os.open(p, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
            f.write(secrets.token_hex(32))

    def stop(*_):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop)
    procs = []
    with tempfile.TemporaryDirectory(prefix="atlas-hwbench-", dir=os.path.realpath(a.dir)) as tmp:
        work = Path(tmp)
        try:
            for name, cfg in cluster_configs(a, work, token, grant).items():
                (work / (name + ".json")).write_text(json.dumps(cfg))
                with open(out / (name + ".log"), "w") as log:
                    procs.append(
                        subprocess.Popen(
                            [a.node_bin, "--config", str(work / (name + ".json"))],
                            env=dict(os.environ, ATLAS_NATIVE_RDMA="1"), stdout=log, stderr=log,
                        )
                    )
            endpoint = "http://%s:%d" % (a.listen_ip, a.base_port + 301)
            fs, last = None, None
            for _ in range(100):
                if any(p.poll() is not None for p in procs):
                    break
                try:
                    fs = create_fs(endpoint, token.read_text())
                    break
                except (OSError, ValueError, KeyError) as e:
                    last = e
                    time.sleep(0.2)
            if not fs:
                print("cluster did not start (%s); see %s" % (last, out), file=sys.stderr)
                return EXIT_FAILED
            (out / "environment.json").write_text(json.dumps(environment(host, a), indent=2))
            print(
                "cluster up, backend %s. Plain HTTP and RDMA: use a trusted storage network only.\n"
                "Copy %s to the client host, then run there:\n"
                "  scripts/hwbench.py run --stages rdma --endpoint %s --fs %s --token-file <token> \\\n"
                "    --mount-bin <atlas-native-mount> --rdma-dev <dev>\n"
                "Ctrl-C stops the cluster and deletes its data." % (a.backend, token, endpoint, fs)
            )
            while all(p.poll() is None for p in procs):
                time.sleep(1)
            print("a node exited; see the logs in %s" % out, file=sys.stderr)
            return EXIT_FAILED
        except KeyboardInterrupt:
            return 0
        finally:
            for p in procs:
                p.terminate()
            for p in procs:
                try:
                    p.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    p.kill()
            for p in (token, grant):
                p.unlink()


def main(argv=None, host=None):
    a = parse(argv)
    host = host or Host()
    problems = check(host, a)
    if problems:
        print("refusing to run; unmet prerequisites:", file=sys.stderr)
        for line in problems:
            print("  - " + line, file=sys.stderr)
        if a.command != "serve":
            print("(--stages selects which of %s to run)" % ",".join(STAGES), file=sys.stderr)
        return EXIT_PREREQ
    if a.command == "check":
        print("prerequisites ok")
        return 0
    try:
        return serve(host, a) if a.command == "serve" else run(host, a)
    except (Refused, FileExistsError) as e:
        print("refusing: %s" % e, file=sys.stderr)
        return EXIT_PREREQ


if __name__ == "__main__":
    sys.exit(main())

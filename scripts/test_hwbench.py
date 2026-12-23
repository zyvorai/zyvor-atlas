#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""Stubbed argument, prerequisite and safety tests for hwbench.py. No hardware, no fio, no devices.

    python3 -m unittest discover -s scripts -p 'test_hwbench.py' -v
"""

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import hwbench  # noqa: E402

DEVICE = "/dev/nvme9n9"


def blk(name="nvme9n9", **kw):
    node = {"name": name, "type": "disk", "fstype": None, "mountpoint": None, "model": "Stub"}
    node.update(kw)
    return node


class StubHost(hwbench.Host):
    def __init__(self, root, nodes=None, system="Linux", tools=("fio", "cargo", "fusermount3")):
        super().__init__(root)
        self.nodes = [blk()] if nodes is None else nodes
        self._system, self.tools, self.limit = system, set(tools), None

    def system(self):
        return self._system

    def which(self, name):
        return "/stub/" + name if name in self.tools else None

    def output(self, argv):
        if argv[0] == "lsblk":
            return json.dumps({"blockdevices": self.nodes})
        if argv[0] == "findmnt":
            return "/dev/nvme9n9p1\n"
        if argv[:2] == ["fio", "--enghelp"]:
            return "Available IO engines:\n\tpsync\n\tio_uring\n"
        return None

    def is_block(self, p):
        return str(p) == DEVICE

    def is_executable(self, p):
        return str(p).startswith("/stub/")

    def memlock(self):
        return self.limit


class Tty(io.StringIO):
    def isatty(self):
        return True


class Base(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.root = self.tmp / "root"
        self.root.mkdir()
        # Nothing here may start a process or open a real device.
        for name in ("run", "Popen"):
            patch = mock.patch.object(hwbench.subprocess, name, side_effect=AssertionError("spawned"))
            patch.start()
            self.addCleanup(patch.stop)

    def put(self, path, text=""):
        p = self.root / path.lstrip("/")
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def rdma_tree(self, dev="mlx5_0"):
        base = "/sys/class/infiniband/%s/ports/1" % dev
        self.put(base + "/state", "4: ACTIVE\n")
        self.put(base + "/gids/1", "fe80:0000:0000:0000:0000:0000:0000:0001\n")

    def args(self, *extra, command="run"):
        return hwbench.parse([command, "--dir", str(self.tmp)] + list(extra))


class Arguments(Base):
    def rejected(self, *argv):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as e:
            hwbench.parse(list(argv))
        self.assertEqual(e.exception.code, hwbench.EXIT_USAGE)

    def test_defaults_select_every_stage_and_never_a_device(self):
        a = self.args()
        self.assertEqual(a.stages, list(hwbench.STAGES))
        self.assertIsNone(a.device)
        self.assertFalse(a.write_device)

    def test_bad_arguments_are_rejected(self):
        self.rejected()
        self.rejected("run", "--write-device")
        self.rejected("run", "--stages", "nvme,format")
        self.rejected("run", "--stages", "")
        self.rejected("run", "--stages", "gds", "--device", DEVICE)
        self.rejected("run", "--size", "lots")
        self.rejected("run", "--runtime", "0")
        self.rejected("serve", "--dir", "/x")
        # No abbreviation of the destructive flag, and no way to pre-answer the confirmation.
        self.rejected("run", "--write", "--device", DEVICE)
        self.rejected("run", "--yes")


class Prerequisites(Base):
    def test_absent_hardware_is_refused_with_every_reason(self):
        host = StubHost(self.root, nodes=[blk("sda")], tools=())
        text = "\n".join(hwbench.check(host, self.args()))
        for expected in ("fio is not installed", "NVMe", "no RDMA device", "no NVIDIA GPU", "nvidia_fs", "cargo"):
            self.assertIn(expected, text)

    def test_refusal_exits_before_anything_runs(self):
        host = StubHost(self.root, system="Darwin")
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            code = hwbench.main(["run", "--out", str(self.tmp / "out")], host)
        self.assertEqual(code, hwbench.EXIT_PREREQ)
        self.assertIn("Linux is required", err.getvalue())
        self.assertFalse((self.tmp / "out").exists())

    def test_nvme_stage_passes_on_a_stubbed_nvme_host(self):
        host = StubHost(self.root)
        self.assertEqual(hwbench.check(host, self.args("--stages", "nvme")), [])

    def test_rdma_needs_an_active_hardware_port_and_locked_memory(self):
        host = StubHost(self.root)
        self.rdma_tree()
        self.assertEqual(hwbench.rdma_problems(host, self.args("--rdma-dev", "mlx5_0")), [])
        host.limit = 8 << 20
        self.assertIn("MEMLOCK", "".join(hwbench.rdma_problems(host, self.args("--rdma-dev", "mlx5_0"))))
        host.limit = None
        self.put("/sys/class/infiniband/mlx5_0/ports/1/state", "1: DOWN\n")
        self.assertIn("ACTIVE", "".join(hwbench.rdma_problems(host, self.args("--rdma-dev", "mlx5_0"))))

    def test_software_rdma_is_refused(self):
        self.rdma_tree("rxe0")
        problems = hwbench.rdma_problems(StubHost(self.root), self.args("--rdma-dev", "rxe0"))
        self.assertIn("software RDMA", "".join(problems))

    def test_loopback_endpoint_is_refused(self):
        a = self.args("--stages", "rdma", "--endpoint", "http://127.0.0.1:1")
        self.assertIn("loopback", "".join(hwbench.check(StubHost(self.root), a)))


class DeviceSafety(Base):
    def test_without_a_device_no_job_names_a_block_device(self):
        a = self.args()
        for _, argv in hwbench.nvme_jobs(a, self.tmp / "fio.data", writes=True, device=False):
            self.assertFalse([x for x in argv if x.startswith("--filename=/dev/")])

    def test_device_jobs_only_read_unless_writes_were_asked_for(self):
        a = self.args("--device", DEVICE)
        jobs = hwbench.nvme_jobs(a, DEVICE, writes=False, device=True)
        self.assertTrue(jobs)
        for _, argv in jobs:
            self.assertIn("--readonly", argv)
            rw = [x for x in argv if x.startswith("--rw=")][0]
            self.assertNotIn("write", rw)

    def test_used_devices_are_never_written(self):
        a = self.args("--device", DEVICE, "--write-device")
        for nodes in (
            [blk(mountpoint="/")],
            [blk(fstype="ext4")],
            [blk(children=[blk("nvme9n9p1", type="part")])],
        ):
            self.assertTrue(hwbench.device_problems(StubHost(self.root, nodes), DEVICE, True), nodes)
        self.assertEqual(hwbench.device_problems(StubHost(self.root), DEVICE, True), [])
        self.put("/sys/class/block/nvme9n9/holders/dm-0")
        self.assertTrue(hwbench.device_problems(StubHost(self.root), a.device, True))

    def test_non_nvme_and_non_block_targets_are_refused(self):
        self.assertTrue(hwbench.device_problems(StubHost(self.root, [blk("sda")]), DEVICE, False))
        self.assertTrue(hwbench.device_problems(StubHost(self.root), "/etc/hosts", False))

    def confirm(self, stdin):
        a = self.args("--device", DEVICE, "--write-device")
        hwbench.confirm_device_write(StubHost(self.root), a, stdin, io.StringIO())

    def test_only_the_exact_phrase_typed_at_a_terminal_confirms(self):
        phrase = "destroy %s\n" % os.path.realpath(DEVICE)
        self.confirm(Tty(phrase))
        for stdin in (Tty("yes\n"), Tty(""), Tty("destroy /dev/nvme0n1\n"), io.StringIO(phrase)):
            with self.assertRaises(hwbench.Refused):
                self.confirm(stdin)

    def test_a_refused_confirmation_leaves_no_output(self):
        argv = [
            "run", "--stages", "nvme", "--dir", str(self.tmp), "--device", DEVICE,
            "--write-device", "--out", str(self.tmp / "out"),
        ]
        with mock.patch.object(sys, "stdin", io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(hwbench.main(argv, StubHost(self.root)), hwbench.EXIT_PREREQ)
        self.assertFalse((self.tmp / "out").exists())


class Results(Base):
    def test_mounts_differ_only_in_the_rdma_flags(self):
        a = self.args("--mount-bin", "/stub/m", "--endpoint", "http://10.0.0.1:1", "--fs", "f", "--token-file", "t")
        tcp, rdma = hwbench.mount_argv(a, "/m", False), hwbench.mount_argv(a, "/m", True)
        self.assertEqual([x for x in rdma if x not in tcp], ["--rdma", "--rdma-gid-index", "1"])

    def test_a_silent_tcp_fallback_is_not_reported_as_rdma(self):
        results = [{"direction": "read", "bytes": 1000}]
        self.assertEqual(hwbench.wire_share((0, 0), (0, 1000), results), 1.0)
        self.assertEqual(hwbench.rdma_verdict(0.0, 1.0), "verified by port counters")
        self.assertTrue(hwbench.rdma_verdict(0.0, 0.0).startswith("NOT RDMA"))
        self.assertTrue(hwbench.rdma_verdict(1.0, 1.0).startswith("UNVERIFIED"))
        self.assertTrue(hwbench.rdma_verdict(None, 1.0).startswith("UNVERIFIED"))

    def test_an_error_row_marks_the_report_incomplete(self):
        report = hwbench.Report(self.tmp / "out")
        report.rows.append({"stage": "nvme", "target": "file", "job": "j", "command": ["fio"], "error": "boom"})
        report.write()
        text = (self.tmp / "out" / "report.md").read_text()
        self.assertIn("INCOMPLETE", text)
        self.assertIn("ERROR: boom", text)

    def test_served_cluster_uses_files_on_the_given_backend(self):
        a = hwbench.parse(
            ["serve", "--dir", "/d", "--node-bin", "/n", "--listen-ip", "10.0.0.1", "--rdma-dev", "mlx5_0"]
        )
        configs = hwbench.cluster_configs(a, self.tmp, "t", "g")
        for name in ("d1", "d2", "d3"):
            device = configs[name]["data_node"]["devices"][0]
            self.assertEqual(device["backend"], "io_uring")
            self.assertTrue(device["path"].startswith(str(self.tmp)))


if __name__ == "__main__":
    unittest.main()

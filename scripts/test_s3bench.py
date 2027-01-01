#!/usr/bin/env python3
# Copyright (c) 2027 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""Tests for s3bench.py's arguments, signing and arithmetic. No cluster, no processes.

    python3 -m unittest discover -s scripts -p 'test_s3bench.py' -v
"""

import contextlib
import hashlib
import io
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import s3bench  # noqa: E402

DIRECT = ["--direct-reads", "--direct-writes"]


def out(latencies, size, start=10.0, end=12.0):
    return {"latencies": latencies, "bytes": len(latencies) * size, "errors": [], "start": start, "end": end,
            "cpu": 0.5}


class Args(unittest.TestCase):
    def test_default_is_one_leader_variant(self):
        a = s3bench.parse([])
        self.assertEqual(a.variant, [("leader", [])])
        self.assertEqual(a.sizes, [4096, 1 << 20, 16 << 20, 64 << 20])

    def test_gateway_args_reach_every_variant(self):
        a = s3bench.parse(["--variant", "leader=", "--variant", "direct=" + " ".join(DIRECT),
                           "--gateway-arg=--max-io-bytes=4194304"])
        self.assertEqual(a.variant, [("leader", ["--max-io-bytes=4194304"]),
                                     ("direct", ["--max-io-bytes=4194304"] + DIRECT)])
        a = s3bench.parse(["--label", "direct", "--gateway-arg=--direct-reads"])
        self.assertEqual(a.variant, [("direct", ["--direct-reads"])])

    def test_bad_arguments(self):
        for argv in (["--sizes", "0"], ["--sizes", "4X"], ["--concurrency", "0"], ["--variant", "direct"],
                     ["--variant", "a b="], ["--variant", "x=", "--variant", "x="], ["--duration", "0"]):
            with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit, msg=argv):
                s3bench.parse(argv)


class Signing(unittest.TestCase):
    def test_aws_documented_get_object_example(self):
        headers = {
            "Host": "examplebucket.s3.amazonaws.com",
            "Range": "bytes=0-9",
            "x-amz-content-sha256": hashlib.sha256(b"").hexdigest(),
            "x-amz-date": "20130524T000000Z",
        }
        got = s3bench.sign("GET", "/test.txt", headers, "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                           "AKIAIOSFODNN7EXAMPLE", "20130524T000000Z")
        self.assertTrue(got.endswith("Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"))


class Arithmetic(unittest.TestCase):
    def test_ps_time(self):
        self.assertEqual(s3bench.parse_ps_time("0:01.25"), 1.25)
        self.assertEqual(s3bench.parse_ps_time("1:02:03"), 3723)
        self.assertEqual(s3bench.parse_ps_time("1-00:00:01"), 86401)

    def test_metric_sums_label_sets_and_ignores_longer_names(self):
        text = 'x_total{a="1"} 2\nx_total 3\nx_total_more 100\n'
        self.assertEqual(s3bench.metric(text, "x_total"), 5)

    def test_percentile(self):
        values = list(range(1, 101))
        self.assertEqual(s3bench.percentile(values, 50), 50)
        self.assertEqual(s3bench.percentile(values, 99), 99)
        self.assertEqual(s3bench.percentile([7], 99), 7)

    def test_summary(self):
        row = s3bench.summarize([out([0.1, 0.3], 1 << 29), out([0.2, 0.2], 1 << 29, 10.5, 14.0)], {"gateway": 3.0})
        self.assertEqual((row["ops"], row["seconds"]), (4, 4.0))
        self.assertEqual(row["mib_per_s"], 512.0)
        self.assertEqual(row["gateway_cpu_s_per_gib"], 1.5)
        self.assertIsNone(row["p99_ms"])

    def test_report_medians_ratios_and_coarse_cpu(self):
        def row(variant, mib, cpu_s):
            return {"op": "get", "size": 4096, "concurrency": 1, "variant": variant, "errors": [], "mib_per_s": mib,
                    "gateway_cpu_s": cpu_s, "gateway_cpu_s_per_gib": cpu_s * 2}

        rows = [row("leader", 100.0, 1.0), row("leader", 300.0, 1.0), row("leader", 200.0, 1.0),
                row("direct", 400.0, 0.05)]
        text = s3bench.markdown({}, [("leader", []), ("direct", DIRECT)], rows, [])
        self.assertIn("| GET | 4K | 1 | leader | - | 200.00 |", text)
        self.assertIn("0.10 (coarse)", text)
        self.assertIn("| GET | 4K | 1 | direct | 2.00 | - | 0.05 | - |", text)
        self.assertIn("all cells ran", text)
        self.assertIn("INCOMPLETE", s3bench.markdown({}, [("leader", [])], [], ["boom"]))


if __name__ == "__main__":
    unittest.main()

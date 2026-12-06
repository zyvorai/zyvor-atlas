#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""scripts/loadtest k6 scenarios against a release gateway with authentication on and a real
Kubernetes cluster (the current context, StorageClass zyvor-rbd-prod bound by a real CSI driver),
so write-path jobs can succeed; then the state the load leaves behind, and the scripts/live suite
against the same gateway."""
import json
import os
import subprocess
import tempfile
import time
import traceback
from pathlib import Path

from cluster import BIN, Results, wait_for
from gateway import Auth, Gateway

R = Results()
REPO = Path(__file__).resolve().parents[2]


def rss_mib(pid):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmRSS"):
            return int(line.split()[1]) // 1024
    return 0


def pvcs():
    out = subprocess.run(["kubectl", "get", "pvc", "-A", "-o", "name"], capture_output=True, text=True, check=True)
    return out.stdout.split()


def jobs(g):
    out = g.req("GET", "/jobs?limit=1000")
    return out if isinstance(out, list) else out.get("jobs", [])


def k6(g, root, script, vus, name):
    summary = root / f"{name}.json"
    env = {**os.environ, "ATLAS_BASE_URL": g.base, "ATLAS_TOKEN": g.token, "ATLAS_LOAD_VUS": str(vus)}
    p = subprocess.run(["k6", "run", "--quiet", "--summary-export", str(summary),
                        str(REPO / "scripts/loadtest" / script)], env=env, capture_output=True, text=True, timeout=900)
    detail = ""
    if summary.exists():
        m = json.loads(summary.read_text())["metrics"]
        d = m.get("http_req_duration", {})
        errs = (m.get("atlas_errors") or m.get("atlas_write_errors") or {}).get("value")
        detail = (f"requests={m['http_reqs']['count']} rps={m['http_reqs']['rate']:.0f} "
                  f"p95={d.get('p(95)', 0):.1f}ms max={d.get('max', 0):.0f}ms error_rate={errs} "
                  f"rss={rss_mib(g.proc.pid)}MiB")
    print(f"      {name}: {detail}")
    R.ok(f"k6 {script} at {vus} VUs meets the script's thresholds ({detail})", p.returncode == 0,
         p.stdout[-2500:] + p.stderr[-1000:])


def probe(g):
    """One create, job and delete exactly as atlas-write-path.js sends them, timed, so that a
    threshold failure under load can be told apart from a request the gateway always refuses."""
    start = time.monotonic()
    out = g.req("POST", "/volumes", {"tenant_id": "loadtest", "name": "probe-vol", "size_bytes": 1 << 30,
                                     "kind": "block", "policy": "database"})
    job = g.wait_job(out["job_id"], 120)
    took = time.monotonic() - start
    print(f"      probe: create job {job['state']} after {took:.1f}s: {json.dumps(job.get('result'))[:300]}")
    vid = out["resource"]["volume_id"]
    code, body = g.raw("DELETE", f"/volumes/{vid}")
    R.ok("the delete atlas-write-path.js sends (no confirm) is accepted for the volume it created",
         code in (202, 404), (code, str(body)[:300]))
    if code != 202:
        code, body = g.raw("DELETE", f"/volumes/{vid}?confirm=true")
    if code == 202:
        g.wait_job(body["job_id"], 120)


def load(g, root):
    probe(g)
    for vus in (20, 100, 300):
        k6(g, root, "atlas-read-path.js", vus, f"read-{vus}")
    R.ok("the gateway is healthy after the read load", g.raw("GET", "/health")[0] == 200)
    for vus in (5, 25):
        k6(g, root, "atlas-write-path.js", vus, f"write-{vus}")
        try:
            wait_for("jobs to drain", lambda: not [j for j in jobs(g) if j["state"] in ("queued", "running")], 600, 3)
            R.ok(f"write {vus} VUs: the job queue drains", True)
        except TimeoutError:
            left = [j for j in jobs(g) if j["state"] in ("queued", "running")]
            R.ok(f"write {vus} VUs: the job queue drains", False, f"{len(left)} unfinished")
        states = {}
        for j in jobs(g):
            states[(j.get("kind") or j.get("job_type"), j["state"])] = states.get((j.get("kind") or j.get("job_type"), j["state"]), 0) + 1
        print("      jobs (newest 1000):", sorted(states.items(), key=str))
        # Only the load's own jobs: the live suite before it leaves jobs that need Rook CRDs.
        failed = [j for j in jobs(g) if j["state"] == "failed"
                  and str(j.get("kind") or j.get("job_type")).startswith("volume.")]
        R.ok(f"write {vus} VUs: no job failed ({len(jobs(g))} listed)", not failed,
             f"{len(failed)} failed, e.g. " + json.dumps(failed[:3])[:900])
        time.sleep(10)
        vols = [v for v in g.req("GET", "/volumes") if v["name"].startswith("loadtest-")]
        claims = [p for p in pvcs() if "loadtest-" in p]
        R.ok(f"write {vus} VUs: every volume the script deleted is gone (inventory and PVCs)",
             not vols and not claims, f"{len(vols)} volumes, {len(claims)} PVCs left, e.g. {json.dumps(vols[:2])[:500]}")
    k6(g, root, "atlas-read-path.js", 50, "read-after-writes")


def live(g, auth):
    env = {**os.environ, "ATLAS_LIVE": "1", "ATLAS_BASE_URL": g.base, "ATLAS_BOOTSTRAP_TOKEN": auth.bootstrap,
           "ATLAS_ADMIN_PASSWORD": auth.password, "ATLAS_JOB_TIMEOUT": "150"}
    p = subprocess.run(["bash", "scripts/live/run-all.sh"], cwd=REPO, env=env, capture_output=True, text=True,
                       errors="replace", timeout=1800)
    out = p.stdout.replace(auth.bootstrap, "***").replace(auth.password, "***")
    lines = [ln for ln in out.splitlines() if "token" not in ln.lower()]
    print("\n".join(ln[:400] for ln in lines))
    print(p.stderr[-2000:])
    R.ok("scripts/live suite (Tier 3) against a gateway with a real Kubernetes API and CSI snapshots",
         p.returncode == 0, "\n".join(x[:300] for x in lines if "FAIL" in x)[:3000])


def main(root):
    auth = Auth()
    g = Gateway(root / "gw", auth, binary=BIN / "atlas-gateway", env={"ATLAS_RATE_LIMIT_RPM": "0"})
    try:
        g.start()
        for fn in (lambda: live(g, auth), lambda: load(g, root)):
            try:
                fn()
            except Exception:  # noqa: BLE001
                traceback.print_exc()
                R.ok("load/live: ran to the end", False, "exception above")
        R.ok("the gateway process never exited", not g.exited())
        panics = [ln for ln in g.logs().splitlines() if "panicked" in ln]
        R.ok("no panic in the gateway log", not panics, panics[:5])
        if R.failed:
            print("\n".join(ln for ln in g.logs().splitlines() if " ERROR " in ln or " WARN " in ln)[-4000:])
    finally:
        g.stop()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="atlas-load-", ignore_cleanup_errors=True) as d:
        main(Path(d))
    R.finish()

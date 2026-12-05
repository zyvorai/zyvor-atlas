#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""Install the gateway chart on the current (kind) context the way deploy/helm/atlas/README.md
says to: the published release, a helm upgrade to this tree's image (localhost/atlas-gateway:dev,
already loaded into the cluster), helm rollback, and the Postgres HA shape. $RELEASE_TAG is the
newest published image."""
import base64
import json
import os
import subprocess
import time
import traceback
from pathlib import Path

from cluster import Results, free_port, http, wait_for

R = Results()
REPO = Path(__file__).resolve().parents[2]
TAG = os.environ.get("RELEASE_TAG", "0.13.4")
NS = "zyvor-system"
# The chart names its objects <chart name>-gateway, whatever the release is called.
APP_NAME = "atlas-gateway"


def run(*args, check=True, timeout=600):
    p = subprocess.run(args, capture_output=True, text=True, timeout=timeout, cwd=REPO)
    if check and p.returncode:
        raise RuntimeError(f"{' '.join(args)} -> {p.returncode}\n{p.stdout[-1500:]}\n{p.stderr[-1500:]}")
    return p


def kubectl(*args, **kw):
    return run("kubectl", *args, **kw).stdout


def secret(ns, name, key):
    v = base64.b64decode(kubectl("-n", ns, "get", "secret", name, "-o", "jsonpath={.data." + key + "}")).decode()
    print(f"::add-mask::{v}")
    return v


class Forward:
    def __init__(self, ns, target, port):
        self.local = free_port()
        self.p = subprocess.Popen(["kubectl", "-n", ns, "port-forward", target, f"{self.local}:{port}"],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.url = f"http://127.0.0.1:{self.local}"
        wait_for("port-forward", lambda: http("GET", self.url + "/health", timeout=2)[0] == 200, 60, 0.5)

    def close(self):
        self.p.terminate()
        self.p.wait()


def call(f, method, path, token=None, body=None):
    code, out = http(method, f.url + path, token, json.dumps(body).encode() if body is not None else None,
                     {"Content-Type": "application/json"})
    try:
        return code, json.loads(out)
    except ValueError:
        return code, out


def login(f, password):
    code, out = call(f, "POST", "/api/atlas/v1/auth/login", body={"username": "admin", "password": password})
    if code != 200:
        raise RuntimeError(f"login -> {code} {out}")
    print(f"::add-mask::{out['token']}")
    return out["token"]


def finished(f, token, job_id):
    j = call(f, "GET", f"/api/atlas/v1/jobs/{job_id}", token)[1]
    return j if isinstance(j, dict) and j.get("state") in ("succeeded", "failed", "cancelled") else None


def ready(ns, name, timeout=240):
    p = run("kubectl", "-n", ns, "rollout", "status", f"deploy/{name}", f"--timeout={timeout}s", check=False,
            timeout=timeout + 30)
    return p.returncode == 0


def diagnose(ns, name):
    print(kubectl("-n", ns, "get", "pods", "-o", "wide", check=False))
    print(kubectl("-n", ns, "describe", "pods", "-l", f"app={name}", check=False)[-3000:])
    print(kubectl("-n", ns, "logs", f"deploy/{name}", "--tail=40", check=False))
    print(kubectl("-n", ns, "logs", f"deploy/{name}", "--tail=40", "--previous", check=False))


def uninstall(release, ns):
    run("helm", "uninstall", release, check=False)
    kubectl("delete", "namespace", ns, "--ignore-not-found", "--wait=true", "--timeout=180s", check=False)


def release_install_upgrade_rollback():
    # README "Quickstart": the published-image variant, word for word apart from the tag.
    p = run("helm", "install", "atlas", "./deploy/helm/atlas", "--create-namespace", "--set", "auth.createSecret=true",
            "-f", "deploy/helm/atlas/values-release.yaml", "--set", f"image.tag={TAG}", check=False)
    if not R.ok(f"helm install of the published {TAG} image, as in the chart README", p.returncode == 0, p.stderr):
        return
    print(p.stdout)
    if not R.ok("the release becomes ready", ready(NS, APP_NAME)):
        diagnose(NS, APP_NAME)
        uninstall("atlas", NS)
        return
    password = secret(NS, "atlas-gateway-auth", "admin-password")
    f = Forward(NS, "svc/atlas-gateway", 5110)
    code, page = http("GET", f.url + "/")
    R.ok("the console page is served", code == 200 and b"<div id=" in page, (code, page[:200]))
    token = login(f, password)
    R.ok("sign in with the password NOTES.txt points to", True)
    R.ok("the API refuses an anonymous call", call(f, "GET", "/api/atlas/v1/volumes")[0] == 401)
    code, _ = call(f, "POST", "/api/atlas/v1/auth/users", token,
                   {"username": "kind-user", "password": "Kind-user-pass-123456", "role": "viewer"})
    R.ok("create a console user", code in (200, 201), code)
    code, sc = call(f, "GET", "/api/atlas/v1/storage-classes", token)
    R.ok("the gateway lists the cluster's StorageClasses (service account RBAC)",
         code == 200 and "standard" in json.dumps(sc), (code, sc))
    code, job = call(f, "POST", "/api/atlas/v1/volumes", token,
                     {"tenant_id": "tenant_default", "name": "kind-vol", "size_bytes": 1 << 26,
                      "kubernetes": {"namespace": "default", "access_modes": ["ReadWriteOnce"], "storage_class": "standard",
                                     "create_pvc": True}})
    R.ok("create a volume (a PVC) through the installed gateway", code == 202, (code, job))
    if code == 202:
        try:
            wait_for("the PVC", lambda: "kind-vol" in kubectl("get", "pvc", "-n", "default", check=False), 60, 2)
            R.ok("the PVC exists in the cluster", True)
        except TimeoutError:
            R.ok("the PVC exists in the cluster", False, call(f, "GET", f"/api/atlas/v1/jobs/{job['job_id']}", token))
    f.close()
    job_id = job.get("job_id") if code == 202 else None

    uid = kubectl("-n", NS, "get", "pods", "-l", "app=atlas-gateway", "-o", "jsonpath={.items[0].metadata.uid}")
    run("helm", "upgrade", "atlas", "./deploy/helm/atlas", "--set", "auth.createSecret=true",
        "-f", "deploy/helm/atlas/values-release.yaml", "--set", f"image.tag={TAG}")
    time.sleep(10)
    R.ok("an unchanged helm upgrade restarts nothing",
         kubectl("-n", NS, "get", "pods", "-l", "app=atlas-gateway", "-o", "jsonpath={.items[0].metadata.uid}") == uid)

    # ---- upgrade to this tree
    p = run("helm", "upgrade", "atlas", "./deploy/helm/atlas", "--set", "auth.createSecret=true", check=False)
    R.ok("helm upgrade from the published release to this tree's image", p.returncode == 0, p.stderr)
    if not R.ok("the upgraded gateway becomes ready", ready(NS, APP_NAME)):
        diagnose(NS, APP_NAME)
    else:
        R.ok("the admin password is unchanged by the upgrade", secret(NS, "atlas-gateway-auth", "admin-password") == password)
        f = Forward(NS, "svc/atlas-gateway", 5110)
        token = login(f, password)
        code, users = call(f, "GET", "/api/atlas/v1/auth/users", token)
        R.ok("the console user survives the upgrade", "kind-user" in json.dumps(users), users)
        if job_id:
            # The upgrade interrupted the job while it waited for the claim to bind; the new pod
            # has to recover it.
            try:
                done = wait_for("the interrupted job", lambda: finished(f, token, job_id), 150, 3)
            except TimeoutError as e:
                done = {"state": str(e)}
            R.ok("the volume job the upgrade interrupted is recovered and succeeds", done["state"] == "succeeded", done)
        code, vols = call(f, "GET", "/api/atlas/v1/volumes", token)
        R.ok("the volume survives the upgrade", "kind-vol" in json.dumps(vols), vols)
        print("      version after upgrade:", call(f, "GET", "/version")[1])
        f.close()
        kubectl("-n", NS, "delete", "pod", "-l", "app=atlas-gateway", "--wait=true")
        R.ok("the pod comes back after being deleted", ready(NS, APP_NAME))

    # ---- rollback, the way Helm users do it
    p = run("helm", "rollback", "atlas", "1", check=False)
    R.ok("helm rollback to revision 1 is accepted", p.returncode == 0, p.stderr)
    ok = ready(NS, APP_NAME, 150)
    if not R.ok("ROLLBACK: the previous release becomes ready again after helm rollback", ok,
                kubectl("-n", NS, "logs", "deploy/atlas-gateway", "--tail=8", check=False)):
        diagnose(NS, APP_NAME)
    uninstall("atlas", NS)
    kubectl("-n", "default", "delete", "pvc", "kind-vol", "--ignore-not-found", "--wait=false", check=False)


def quickstart_default_values():
    # README "Quickstart", verbatim: the default image is a locally built localhost/atlas-gateway:dev.
    p = run("helm", "install", "atlas", "./deploy/helm/atlas", "--create-namespace", "--set", "auth.createSecret=true",
            check=False)
    if not R.ok("README quickstart verbatim (fresh install of this tree)", p.returncode == 0, p.stderr):
        return
    if not R.ok("fresh install becomes ready", ready(NS, APP_NAME)):
        diagnose(NS, APP_NAME)
    else:
        f = Forward(NS, "svc/atlas-gateway", 5110)
        login(f, secret(NS, "atlas-gateway-auth", "admin-password"))
        R.ok("fresh install: sign in", True)
        f.close()
        node = kubectl("get", "nodes", "-o", "jsonpath={.items[0].status.addresses[0].address}")
        code, _ = http("GET", f"http://{node}:30510/health", timeout=10)
        R.ok("the NodePort named in NOTES.txt answers", code == 200, code)
    uninstall("atlas", NS)


def postgres_ha():
    p = run("bash", "deploy/postgres-lab/up.sh", check=False, timeout=400)
    print(p.stdout[-2000:], p.stderr[-2000:])
    if not R.ok("deploy/postgres-lab/up.sh", p.returncode == 0):
        return
    url = secret("zyvor-system", "postgres-lab-auth", "database-url")
    kubectl("create", "namespace", "atlas-ha")
    kubectl("-n", "atlas-ha", "create", "secret", "generic", "atlas-postgres-auth",
            f"--from-literal=database-url={url}")
    p = run("helm", "install", "atlas", "./deploy/helm/atlas", "-n", "atlas-ha", "--set", "namespace.create=false",
            "--set", "namespace.name=atlas-ha", "--set", "auth.createSecret=true", "--set", "database.kind=postgres",
            "--set", "database.existingSecret=atlas-postgres-auth", "--set", "replicaCount=3",
            "--set", "service.type=ClusterIP", check=False)
    if not R.ok("helm install with database.kind=postgres, replicaCount=3", p.returncode == 0, p.stderr):
        return
    if not R.ok("three replicas become ready", ready("atlas-ha", APP_NAME)):
        diagnose("atlas-ha", APP_NAME)
        return
    password = secret("atlas-ha", "atlas-gateway-auth", "admin-password")
    pods = kubectl("-n", "atlas-ha", "get", "pods", "-l", "app=atlas-gateway", "-o", "jsonpath={.items[*].metadata.name}").split()
    forwards = [Forward("atlas-ha", f"pod/{n}", 5110) for n in pods]
    token = login(forwards[0], password)
    code, _ = call(forwards[0], "POST", "/api/atlas/v1/auth/users", token,
                   {"username": "ha-user", "password": "Ha-user-pass-123456", "role": "viewer"})
    seen = ["ha-user" in json.dumps(call(f, "GET", "/api/atlas/v1/auth/users", token)[1]) for f in forwards]
    R.ok("a user made on one replica is seen by all three, with one token", code in (200, 201) and all(seen), (code, seen))
    jobs = []
    for i, f in enumerate(forwards * 4):
        code, out = call(f, "POST", "/api/atlas/v1/volumes", token,
                         {"tenant_id": "tenant_default", "name": f"ha-{i}", "size_bytes": 1 << 24,
                          "kubernetes": {"namespace": "default", "storage_class": "standard",
                                         "create_pvc": True}})
        jobs.append(out.get("job_id") if code == 202 else None)
    R.ok("12 volume creates spread over the replicas are accepted", all(jobs), jobs)
    for f in forwards:
        f.close()
    kubectl("-n", "atlas-ha", "rollout", "restart", "deploy/atlas-gateway")
    R.ok("rolling restart completes", ready("atlas-ha", APP_NAME))
    f = Forward("atlas-ha", "svc/atlas-gateway", 5110)
    token = login(f, password)

    def settled():
        out = call(f, "GET", "/api/atlas/v1/jobs?limit=100", token)[1]
        states = [j["state"] for j in (out if isinstance(out, list) else out.get("jobs", [])) if j["id"] in jobs]
        return states if states and not {"queued", "running"} & set(states) else None

    try:
        states = wait_for("jobs to settle", settled, 240, 3)
        R.ok("every job reaches a final state across the restart", len(states) == 12, states)
        bad = [finished(f, token, j) for j in jobs]
        bad = [(j["state"], j.get("attempts"), str(j.get("error"))[:300]) for j in bad if j and j["state"] != "succeeded"]
        R.ok("and none of them failed", set(states) == {"succeeded"}, bad)
    except TimeoutError as e:
        R.ok("every job reaches a final state across the restart", False, e)
    pvcs = kubectl("-n", "default", "get", "pvc", "-o", "name").split()
    R.ok("exactly one PVC per accepted create", len([p for p in pvcs if "/ha-" in p]) == 12, pvcs)
    f.close()
    uninstall("atlas", "atlas-ha")


if __name__ == "__main__":
    for fn in (release_install_upgrade_rollback, quickstart_default_values, postgres_ha):
        print(f"\n===== {fn.__name__}", flush=True)
        try:
            fn()
        except Exception:  # noqa: BLE001
            traceback.print_exc()
            R.ok(f"{fn.__name__}: ran to the end", False, "exception above")
            uninstall("atlas", NS)
    R.finish()

#!/usr/bin/env python3
# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""Install atlas-native, its CSI driver and the gateway chart on a multi-node kind cluster by the
published instructions, then use them: PVCs, snapshots, clones, expansion, failures, the gateway
in real native mode and the scripts/live suite. $IMG_NODE, $IMG_CSI (repository:tag, already loaded
into kind), $IMG_GATEWAY as localhost/atlas-gateway:dev."""
import json
import os
import secrets
import subprocess
import time
import traceback

from cluster import Results, http, wait_for
from kind_gateway import REPO, Forward, call, diagnose, kubectl, login, ready, run, secret

R = Results()
NS = "atlas-native"
NODE_REPO, NODE_TAG = os.environ.get("IMG_NODE", "atlas.local/atlas-native-node:e2e").rsplit(":", 1)
CSI_REPO, CSI_TAG = os.environ.get("IMG_CSI", "atlas.local/atlas-native-csi:e2e").rsplit(":", 1)
SNAPSHOTTER = "https://github.com/kubernetes-csi/external-snapshotter"
APP = "default"


def apply(obj, ns=APP):
    p = subprocess.run(["kubectl", "-n", ns, "apply", "-f", "-"], input=json.dumps(obj), capture_output=True,
                       text=True, timeout=60)
    if p.returncode:
        raise RuntimeError(p.stderr)


def pvc(name, size="256Mi", source=None, sc="atlas-native-fs"):
    spec = {"accessModes": ["ReadWriteMany"], "storageClassName": sc, "resources": {"requests": {"storage": size}}}
    if source:
        kind, n = source
        spec["dataSource"] = {"kind": kind, "name": n}
        if kind == "VolumeSnapshot":
            spec["dataSource"]["apiGroup"] = "snapshot.storage.k8s.io"
    apply({"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": {"name": name}, "spec": spec})


def pod(name, claim, node=None):
    spec = {"terminationGracePeriodSeconds": 5,
            "containers": [{"name": "c", "image": "busybox:1.36", "command": ["sleep", "100000"],
                            "volumeMounts": [{"name": "v", "mountPath": "/data"}]}],
            "volumes": [{"name": "v", "persistentVolumeClaim": {"claimName": claim}}]}
    if node:
        spec["nodeSelector"] = {"kubernetes.io/hostname": node}
    apply({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": name}, "spec": spec})


def pod_ready(name, timeout=180):
    p = run("kubectl", "-n", APP, "wait", "--for=condition=Ready", f"pod/{name}", f"--timeout={timeout}s",
            check=False, timeout=timeout + 30)
    if p.returncode:
        print(kubectl("-n", APP, "describe", "pod", name, check=False)[-2500:])
        print(kubectl("-n", APP, "get", "pvc", check=False))
        print(kubectl("-n", NS, "logs", "-l", "app.kubernetes.io/component=csi-node", "-c", "csi", "--tail=30", check=False)[-3000:])
    return p.returncode == 0


def sh(name, script, check=True, timeout=300):
    p = run("kubectl", "-n", APP, "exec", name, "--", "sh", "-c", script, check=False, timeout=timeout)
    if check and p.returncode:
        raise RuntimeError(f"{name}: {script} -> {p.returncode} {p.stderr[-600:]}")
    return p


def delete(kind, *names, ns=APP):
    kubectl("-n", ns, "delete", kind, *names, "--wait=true", "--timeout=180s", "--ignore-not-found", timeout=200)


def helm_native(*extra):
    return run("helm", "upgrade", "--install", "atlas-native", "deploy/helm/atlas-native", "-n", NS,
               "--create-namespace", "--set", f"image.repository={NODE_REPO}", "--set", f"image.tag={NODE_TAG}",
               "--wait", "--timeout", "6m", *extra, check=False, timeout=420)


class Api:
    """The node API through a port-forward to whichever pod leads."""

    def __init__(self):
        self.token = secret(NS, "atlas-native-api", "token")

    def get(self, path):
        pods = [f"atlas-native-{i}" for i in range(3)]
        for p in pods:
            try:
                f = Forward.__new__(Forward)
                from cluster import free_port
                f.local = free_port()
                f.p = subprocess.Popen(["kubectl", "-n", NS, "port-forward", f"pod/{p}", f"{f.local}:7480"],
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                f.url = f"http://127.0.0.1:{f.local}"
                wait_for("port-forward", lambda: http("GET", f.url + "/healthz", timeout=2)[0] == 200, 30, 0.5)
                code, out = http("GET", f.url + path, self.token)
                f.close()
                if code == 200:
                    return json.loads(out)
            except Exception as e:  # noqa: BLE001
                print("api:", p, e)
                f.close()
        raise RuntimeError(f"GET {path} failed on every pod")


def install():
    p = helm_native()
    if not R.ok("helm upgrade --install atlas-native, the command from the README", p.returncode == 0, p.stderr):
        diagnose(NS, "atlas-native")
        raise RuntimeError("install failed")
    R.ok("three storage pods are ready",
         run("kubectl", "-n", NS, "rollout", "status", "statefulset/atlas-native", "--timeout=180s", check=False).returncode == 0)
    api = Api()
    st = api.get("/v1/status")
    R.ok("the token command from the chart README works against the API", "metadata" in st, st)


def live_check():
    p = run("bash", "deploy/native/helm-live-check.sh", NODE_REPO, NODE_TAG, check=False, timeout=900)
    print(p.stdout[-5000:], p.stderr[-3000:])
    R.ok("deploy/native/helm-live-check.sh (mTLS, auth, failover, no-op upgrade, scale 3-5-3)", p.returncode == 0,
         p.stderr[-800:])
    kubectl("delete", "namespace", "atlas-native-helm", "--ignore-not-found", "--wait=true", timeout=300, check=False)


def csi():
    for k in ("client/config/crd", "deploy/kubernetes/snapshot-controller"):
        kubectl("apply", "-k", f"{SNAPSHOTTER}//{k}?ref=v8.2.0", timeout=200)
    p = helm_native("--set", "csi.enabled=true", "--set", "csi.snapshots.enabled=true",
                    "--set", f"csi.image.repository={CSI_REPO}", "--set", f"csi.image.tag={CSI_TAG}")
    if not R.ok("helm upgrade enabling CSI and snapshots, as docs/NATIVE_CSI.md says", p.returncode == 0, p.stderr):
        diagnose(NS, "atlas-native")
        raise RuntimeError("csi install failed")
    print(kubectl("-n", NS, "get", "pods", "-o", "wide"))
    nodes = [n for n in kubectl("get", "nodes", "-o", "jsonpath={.items[*].metadata.name}").split()
             if "control-plane" not in n]
    pvc("data")
    pod("writer", "data", nodes[0])
    pod("reader", "data", nodes[1])
    if not R.ok("a RWX PVC binds and pods on two different nodes mount it", pod_ready("writer") and pod_ready("reader")):
        return
    sh("writer", "dd if=/dev/urandom of=/data/blob bs=1M count=64 2>/dev/null && sync /data/blob")
    a = sh("writer", "md5sum < /data/blob").stdout
    b = sh("reader", "md5sum < /data/blob").stdout
    R.ok("64 MiB written on one node reads identically on another", a == b, (a, b))
    sh("writer", "mkdir -p /data/d && echo before > /data/d/state && sync /data/d/state")
    apply({"apiVersion": "snapshot.storage.k8s.io/v1", "kind": "VolumeSnapshot", "metadata": {"name": "snap"},
           "spec": {"volumeSnapshotClassName": "atlas-native-fs", "source": {"persistentVolumeClaimName": "data"}}})
    p = run("kubectl", "-n", APP, "wait", "--for=jsonpath={.status.readyToUse}=true", "volumesnapshot/snap",
            "--timeout=120s", check=False)
    R.ok("the VolumeSnapshot becomes readyToUse", p.returncode == 0, kubectl("-n", APP, "describe", "volumesnapshot", "snap", check=False)[-1500:])
    sh("writer", "echo after > /data/d/state && echo late > /data/d/late && dd if=/dev/urandom of=/data/blob bs=1M count=1 conv=notrunc 2>/dev/null && sync /data/blob")
    live = sh("writer", "md5sum < /data/blob").stdout
    pvc("restored", source=("VolumeSnapshot", "snap"))
    pvc("cloned", source=("PersistentVolumeClaim", "data"))
    pod("p-restored", "restored")
    pod("p-cloned", "cloned")
    if R.ok("a PVC restored from the snapshot and a PVC cloned from the PVC mount",
            pod_ready("p-restored") and pod_ready("p-cloned")):
        r = sh("p-restored", "md5sum < /data/blob; cat /data/d/state; ls /data/d").stdout.split("\n")
        R.ok("the restore holds the snapshot's bytes and not later files",
             r[0] + "\n" == a and r[1] == "before" and "late" not in r, r)
        c = sh("p-cloned", "md5sum < /data/blob; cat /data/d/state").stdout.split("\n")
        R.ok("the clone holds the source's current bytes", c[0] + "\n" == live and c[1] == "after", c)
        sh("p-restored", "echo mine > /data/d/state && sync /data/d/state")
        R.ok("writes to the restore do not reach the source", sh("writer", "cat /data/d/state").stdout.strip() == "after")

    # capacity and expansion
    pvc("small", "1Mi")
    pod("p-small", "small")
    if R.ok("a 1Mi PVC mounts", pod_ready("p-small")):
        sh("p-small", "dd if=/dev/zero of=/data/a bs=1k count=768 conv=fsync 2>&1")
        over = sh("p-small", "dd if=/dev/urandom of=/data/b bs=1k count=512 conv=fsync 2>&1", check=False)
        R.ok("writing past the PVC size fails with quota exceeded", over.returncode != 0 and "uota" in over.stdout + over.stderr,
             over.stdout + over.stderr)
        kubectl("-n", APP, "patch", "pvc", "small", "--type=merge", "-p",
                '{"spec":{"resources":{"requests":{"storage":"8Mi"}}}}')
        try:
            wait_for("expansion", lambda: "8Mi" in kubectl("-n", APP, "get", "pvc", "small", "-o", "jsonpath={.status.capacity.storage}"), 90, 2)
            grown = sh("p-small", "dd if=/dev/urandom of=/data/b bs=1k count=512 conv=fsync 2>&1", check=False)
            R.ok("after expanding the PVC the running pod can write", grown.returncode == 0, grown.stdout)
        except TimeoutError as e:
            R.ok("the PVC expands", False, e)

    # failures
    sh("writer", "dd if=/dev/urandom of=/data/f bs=1M count=32 conv=fsync 2>/dev/null")
    want = sh("writer", "md5sum < /data/f").stdout
    loop = subprocess.Popen(["kubectl", "-n", APP, "exec", "writer", "--", "sh", "-c",
                             "for i in $(seq 1 60); do dd if=/dev/urandom of=/data/loop$i bs=1M count=2 conv=fsync 2>/dev/null || exit 1; md5sum /data/loop$i; done"],
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    for i in (0, 1, 2):
        time.sleep(3)
        kubectl("-n", NS, "delete", "pod", f"atlas-native-{i}", "--wait=true")
        run("kubectl", "-n", NS, "rollout", "status", "statefulset/atlas-native", "--timeout=180s")
    out, err = loop.communicate(timeout=600)
    R.ok("writes go on while each storage pod is deleted in turn", loop.returncode == 0, err[-600:])
    sums = {line.split()[1]: line.split()[0] for line in out.splitlines() if line}
    check = sh("reader", "md5sum /data/loop*").stdout
    got = {line.split()[1]: line.split()[0] for line in check.splitlines()}
    R.ok(f"all {len(sums)} files written during the pod deletions read back from another node",
         sums and all(got.get(k) == v for k, v in sums.items()))
    R.ok("the earlier file is intact", sh("reader", "md5sum < /data/f").stdout == want)
    csi_pod = next(p for p in kubectl("-n", NS, "get", "pods", "--field-selector", f"spec.nodeName={nodes[0]}", "-o", "name").split()
                   if "csi" in p and "node" in p)
    kubectl("-n", NS, "delete", csi_pod, "--wait=true")
    dead = sh("writer", "ls /data", check=False)
    R.ok("after deleting the node plugin pod the existing mount is dead (as documented)", dead.returncode != 0, dead.stdout[:200])
    delete("pod", "writer")
    pod("writer", "data", nodes[0])
    R.ok("a recreated pod mounts again", pod_ready("writer") and sh("writer", "md5sum < /data/f").stdout == want)
    delete("pod", "writer")
    pod("writer", "data", nodes[2] if len(nodes) > 2 else nodes[1])
    R.ok("the volume follows a pod to a third node", pod_ready("writer") and sh("writer", "md5sum < /data/f").stdout == want)

    delete("pod", "writer", "reader", "p-restored", "p-cloned", "p-small")
    delete("volumesnapshot", "snap")
    delete("pvc", "data", "restored", "cloned", "small")
    api = Api()
    try:
        wait_for("cleanup", lambda: not api.get("/v1/fs")["filesystems"] and not api.get("/v1/fs-snapshots")["snapshots"], 120, 5)
        R.ok("deleting pods, snapshot and PVCs leaves no filesystem or snapshot behind", True)
    except TimeoutError:
        R.ok("deleting pods, snapshot and PVCs leaves no filesystem or snapshot behind", False,
             (api.get("/v1/fs"), api.get("/v1/fs-snapshots")))


def gateway():
    token = secret(NS, "atlas-native-api", "token")
    kubectl("create", "namespace", "zyvor-system")
    kubectl("-n", "zyvor-system", "create", "secret", "generic", "atlas-native-api", f"--from-literal=token={token}")
    endpoints = ",".join(f"http://atlas-native-{i}.atlas-native.{NS}.svc.cluster.local:7480" for i in range(3))
    boot = secrets.token_hex(24)
    print(f"::add-mask::{boot}")
    p = run("helm", "install", "atlas", "./deploy/helm/atlas", "--set", "namespace.create=false",
            "--set", "auth.createSecret=true", "--set", f"auth.bootstrapAdminToken={boot}", "--set", "rateLimitRpm=0",
            "--set", "native.enabled=true", "--set", "native.driverMode=real",
            "--set", "native.endpoints=" + endpoints.replace(",", "\\,"),
            "--set", "native.tokenSecret=atlas-native-api", check=False)
    if not R.ok("helm install the gateway with native.enabled pointing at the atlas-native release", p.returncode == 0, p.stderr):
        return
    if not R.ok("the gateway becomes ready", ready("zyvor-system", "atlas-gateway")):
        diagnose("zyvor-system", "atlas-gateway")
        return
    password = secret("zyvor-system", "atlas-gateway-auth", "admin-password")
    f = Forward("zyvor-system", "svc/atlas-gateway", 5110)
    jwt = login(f, password)
    code, backends = call(f, "GET", "/api/atlas/v1/backends", jwt)
    R.ok("bkd_native is discovered", "bkd_native" in json.dumps(backends), backends)
    code, vol = call(f, "POST", "/api/atlas/v1/volumes", jwt,
                     {"tenant_id": "tenant_default", "name": "via-gateway", "size_bytes": 1 << 24,
                      "kubernetes": {"backend_id": "bkd_native"}})
    R.ok("create a native volume through the installed gateway", code == 201, (code, vol))
    if code == 201:
        code, _ = call(f, "DELETE", f"/api/atlas/v1/volumes/{vol['volume_id']}?confirm=true", jwt)
        R.ok("and delete it", code in (200, 202, 204), code)

    # scripts/live against this cluster, with the class names it expects served by the native CSI driver.
    apply({"apiVersion": "storage.k8s.io/v1", "kind": "StorageClass", "metadata": {"name": "zyvor-rbd-prod"},
           "provisioner": "native.atlas.zyvor.ai", "allowVolumeExpansion": True, "reclaimPolicy": "Delete"})
    apply({"apiVersion": "snapshot.storage.k8s.io/v1", "kind": "VolumeSnapshotClass", "metadata": {"name": "zyvor-rbd-snapclass"},
           "driver": "native.atlas.zyvor.ai", "deletionPolicy": "Delete"})
    env = {**os.environ, "ATLAS_LIVE": "1", "ATLAS_BASE_URL": f.url, "ATLAS_BOOTSTRAP_TOKEN": boot,
           "ATLAS_ADMIN_PASSWORD": password, "ATLAS_JOB_TIMEOUT": "150"}
    p = subprocess.run(["bash", "scripts/live/run-all.sh"], cwd=REPO, env=env, capture_output=True, text=True, errors="replace",
                       timeout=1800)
    out = p.stdout.replace(boot, "***").replace(password, "***")
    fails = [ln for ln in out.splitlines() if "FAIL" in ln]
    print("\n".join(ln[:400] for ln in out.splitlines() if "token" not in ln.lower()))
    print(p.stderr[-2000:])
    R.ok("scripts/live suite (Tier 3) against the installed gateway", p.returncode == 0,
         "\n".join(x[:300] for x in fails[:40]))
    print(kubectl("-n", "zyvor-system", "logs", "deploy/atlas-gateway", "--tail=30", check=False)[-3000:])
    f.close()


def uninstall():
    for release, ns in (("atlas", "default"), ("atlas-native", NS)):
        p = run("helm", "uninstall", release, "-n", ns, "--wait", check=False)
        R.ok(f"helm uninstall {release}", p.returncode == 0, p.stderr)
    left = kubectl("get", "clusterrole,clusterrolebinding,csidriver,storageclass,volumesnapshotclass", "-l",
                   "app.kubernetes.io/instance in (atlas,atlas-native)", "-o", "name", check=False)
    R.ok("no cluster-scoped objects of the releases are left", not left.strip(), left)


if __name__ == "__main__":
    for fn in (install, live_check, csi, gateway, uninstall):
        print(f"\n===== {fn.__name__}", flush=True)
        try:
            fn()
        except Exception:  # noqa: BLE001
            traceback.print_exc()
            R.ok(f"{fn.__name__}: ran to the end", False, "exception above")
    R.finish()

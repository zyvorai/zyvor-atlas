# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
"""A gateway process (or published container image) with authentication on, for the full test
suite. Secrets are random per run and never printed."""
import json
import os
import secrets
import shutil
import subprocess
import tempfile
from pathlib import Path

from cluster import free_port, http, wait_for


class Auth:
    def __init__(self):
        self.jwt = secrets.token_hex(32)
        self.password = secrets.token_urlsafe(18)
        self.bootstrap = secrets.token_hex(24)
        if os.environ.get("GITHUB_ACTIONS"):
            for s in (self.jwt, self.password, self.bootstrap):
                print(f"::add-mask::{s}", flush=True)

    def env(self):
        return {"ATLAS_AUTH_REQUIRED": "true", "ATLAS_JWT_SECRET": self.jwt,
                "ATLAS_ADMIN_PASSWORD": self.password, "ATLAS_BOOTSTRAP_ADMIN_TOKEN": self.bootstrap}


class Gateway:
    """`binary` runs a local build; `image` runs a published image with docker on the host
    network, as the image's own user, with `workdir/data` as /var/lib/atlas."""

    def __init__(self, workdir, auth, binary=None, image=None, database_url=None, env=None):
        self.dir = Path(workdir)
        self.dir.mkdir(parents=True, exist_ok=True)
        self.auth, self.binary, self.image = auth, binary, image
        self.database_url, self.extra = database_url, env or {}
        self.port, self.grpc = free_port(), free_port()
        self.base = f"http://127.0.0.1:{self.port}"
        self.proc = self.container = None
        self.log = self.dir / f"gateway-{self.port}.log"
        self.token = None

    def env(self):
        db = self.database_url
        if db is None:
            path = "/var/lib/atlas" if self.image else str(self.dir / "data")
            db = f"sqlite://{path}/atlas.db?mode=rwc"
        return {"ATLAS_BIND_ADDR": f"127.0.0.1:{self.port}", "ATLAS_GRPC_ADDR": f"127.0.0.1:{self.grpc}",
                "ATLAS_DATABASE_URL": db, "ATLAS_CEPH_DRIVER_MODE": "fake", **self.auth.env(),
                **self.extra}

    def start(self, wait=True):
        (self.dir / "data").mkdir(exist_ok=True)
        if self.image:
            os.chmod(self.dir / "data", 0o777)
            envfile = self.dir / "env"
            envfile.write_text("".join(f"{k}={v}\n" for k, v in self.env().items()))
            os.chmod(envfile, 0o600)
            self.container = f"atlas-e2e-{self.port}"
            subprocess.run(["docker", "run", "-d", "--name", self.container, "--network", "host",
                            "--env-file", str(envfile), "-v", f"{self.dir / 'data'}:/var/lib/atlas",
                            self.image], check=True, capture_output=True)
        else:
            env = {k: v for k, v in os.environ.items() if not k.startswith("ATLAS_")}
            env.update(self.env())
            out = open(self.log, "ab")
            self.proc = subprocess.Popen([str(self.binary)], cwd=self.dir, env=env, stdout=out, stderr=out)
            out.close()
        if wait:
            wait_for("gateway /health", self._healthy, 90, 0.5)
            self.login()

    def _healthy(self):
        if self.exited():
            raise RuntimeError("gateway exited: " + self.logs()[-3000:])
        return http("GET", self.base + "/health", timeout=3)[0] == 200

    def exited(self):
        if self.proc:
            return self.proc.poll() is not None
        out = subprocess.run(["docker", "inspect", "-f", "{{.State.Running}}", self.container],
                             capture_output=True, text=True).stdout.strip()
        return out != "true"

    def logs(self):
        if self.container:
            r = subprocess.run(["docker", "logs", self.container], capture_output=True, text=True)
            return r.stdout + r.stderr
        return self.log.read_text(errors="replace") if self.log.exists() else ""

    def stop(self):
        if self.proc:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=60)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
                print("WARN gateway did not stop within 60 s of SIGTERM")
            self.proc = None
        if self.container:
            subprocess.run(["docker", "stop", "-t", "30", self.container], capture_output=True)
            (self.dir / f"{self.container}.log").write_text(self.logs())
            subprocess.run(["docker", "rm", "-f", self.container], capture_output=True)
            # Files the container created belong to its user; hand them to the next gateway.
            subprocess.run(["sudo", "chown", "-R", f"{os.getuid()}:{os.getgid()}", str(self.dir / "data")])
            for f in (self.dir / "data").iterdir():
                os.chmod(f, 0o666)
            self.container = None

    def raw(self, method, path, body=None, token=None, timeout=60):
        url = self.base + (path if path.startswith(("/health", "/version", "/readyz", "/metrics"))
                           else "/api/atlas/v1" + path)
        if isinstance(body, (dict, list)):
            data, headers = json.dumps(body).encode(), {"Content-Type": "application/json"}
        else:
            data, headers = body, {}
        code, out = http(method, url, self.token if token is None else token, data, headers, timeout)
        if out[:1] in (b"{", b"["):
            try:
                return code, json.loads(out)
            except ValueError:
                pass
        return code, out

    def req(self, method, path, body=None, ok=(200, 201, 202, 204)):
        code, out = self.raw(method, path, body)
        if code not in ok:
            raise RuntimeError(f"{method} {path} -> {code} {str(out)[:400]}")
        return out

    def login(self):
        code, out = self.raw("POST", "/auth/login",
                             {"username": "admin", "password": self.auth.password}, token="")
        if code != 200:
            raise RuntimeError(f"admin login -> {code} {str(out)[:200]}")
        self.token = out["token"]
        if os.environ.get("GITHUB_ACTIONS"):
            print(f"::add-mask::{self.token}", flush=True)

    def mint(self, subject, role, tenant=None):
        body = {"subject": subject, "role": role, "ttl_secs": 3600}
        if tenant:
            body["tenant_id"] = tenant
        t = self.req("POST", "/auth/tokens", body)["token"]
        if os.environ.get("GITHUB_ACTIONS"):
            print(f"::add-mask::{t}", flush=True)
        return t

    def wait_job(self, job_id, timeout=90):
        def done():
            j = self.req("GET", f"/jobs/{job_id}")
            return j if j["state"] in ("succeeded", "failed", "cancelled") else None
        return wait_for(f"job {job_id}", done, timeout, 0.5)

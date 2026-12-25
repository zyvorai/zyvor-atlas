<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Install Atlas

Container, Helm and source installs, first sign-in, upgrading and Atlas Native.

[Back to the README](../README.md)


Three ways to run the gateway (REST, gRPC and the console). All three start with the fake Ceph driver, so no storage cluster is needed to start it and look around.

<a id="without-a-cluster"></a>

> **What works without a cluster:** discovery, the inventory and the console run on fixture data. The fake driver does not fake Kubernetes, and volumes (without `--backend`), their snapshots, buckets and backups are Kubernetes objects. With no cluster attached (the container and source installs below, unless a kubeconfig is found) the gateway accepts such a write and the job then fails with `no Kubernetes cluster is attached; cannot run the write path`. To create them, attach a cluster that has the StorageClasses and CRDs they use. Block volumes and filesystems on `--backend bkd_native` need a running [Atlas Native](#atlas-native) cluster instead of Kubernetes. `atlasctl` from 0.13.5 follows a queued job for 30 seconds (`--wait-secs`) and exits 1 if it fails; the `atlasctl` in `0.13.4` or earlier prints `queued` and exits 0, so check `atlasctl jobs <id>` there.

> **Published images:** `0.13.7` is the newest tag and is **amd64 only**. From 0.13.5 ([#528](https://github.com/zyvorai/zyvor-atlas/pull/528)) the images turn authentication on and refuse to start without `ATLAS_JWT_SECRET` and `ATLAS_ADMIN_PASSWORD`; `0.13.4` and earlier, run without settings, **start with authentication off**, so anyone who can reach the port can use the whole API. Keep the three `ATLAS_*` settings below. Do not deploy `:latest`. Coming from 0.13.4 or earlier? Read [Upgrading](#upgrading-from-0134-or-earlier) first.

### Container image

Needs Docker and `openssl`:

```bash
sudo apt-get update && sudo apt-get install -y docker.io openssl                  # Ubuntu / Debian
sudo dnf install -y moby-engine openssl && sudo systemctl enable --now docker     # Fedora
brew install colima docker && colima start                                        # macOS (Homebrew)
```

Run this once and keep `~/atlas.env`; it holds the generated secrets. On Linux, put `sudo` before `docker` unless your user is in the `docker` group. On Apple Silicon, add `--platform linux/amd64`.

On ARM64 Linux the image needs amd64 emulation registered with the kernel (`binfmt_misc`, for example QEMU user mode or Rosetta in a VM that offers it) as well as `--platform linux/amd64`; without it the container exits with `exec /usr/local/bin/atlas-gateway: exec format error`. Without emulation, [build from source](#from-source).

```bash
(umask 077; cat > ~/atlas.env <<EOF
ATLAS_AUTH_REQUIRED=1
ATLAS_JWT_SECRET=$(openssl rand -hex 32)
ATLAS_ADMIN_PASSWORD=$(openssl rand -hex 16)
EOF
)
docker run -d --name atlas --env-file ~/atlas.env \
  -p 127.0.0.1:5110:5110 -v atlas-data:/var/lib/atlas \
  ghcr.io/zyvorai/atlas:0.13.7
```

`ghcr.io/zyvorai/atlas-ceph` is the same gateway with the Ceph client, for a [real cluster](DEPLOYMENT.md).

### Kubernetes (Helm)

Needs a cluster with amd64 nodes (for `0.13.7`) and a default StorageClass, `kubectl`, `git` and Helm:

```bash
curl -fsSL https://raw.githubusercontent.com/helm/helm/main/scripts/get-helm-4 | bash   # Ubuntu / Debian
sudo dnf install -y helm                                                                # Fedora
brew install helm kubectl                                                               # macOS
```

The chart is installed from a clone:

```bash
git clone https://github.com/zyvorai/zyvor-atlas && cd zyvor-atlas
helm install atlas deploy/helm/atlas -n zyvor-system --create-namespace \
  --set namespace.create=false --set auth.createSecret=true --set service.type=ClusterIP \
  --set image.repository=ghcr.io/zyvorai/atlas --set image.tag=0.13.7
kubectl -n zyvor-system rollout status deploy/atlas-gateway
kubectl -n zyvor-system port-forward svc/atlas-gateway 5110:5110
```

`auth.createSecret=true` generates the secrets but also leaves them in the Helm release history; beyond a trial, create the Secret yourself ([chart guide](../deploy/helm/atlas/README.md)).

### From source

You need a C/C++ toolchain, `make`, CMake, `protoc`, Node.js 24 with npm 11 ([`.nvmrc`](../crates/atlas-gateway/ui/.nvmrc)) and rustup, which picks up the Rust version pinned in [`rust-toolchain.toml`](../rust-toolchain.toml). No database server is needed (SQLite).

**Ubuntu / Debian**

```bash
sudo apt-get update
sudo apt-get install -y build-essential cmake pkg-config protobuf-compiler git curl ca-certificates openssl
curl -fsSL https://deb.nodesource.com/setup_24.x | sudo -E bash -
sudo apt-get install -y nodejs
```

**Fedora**

```bash
sudo dnf install -y gcc gcc-c++ make cmake pkgconf-pkg-config protobuf-compiler git curl openssl nodejs24 nodejs24-npm
```

**RHEL 9 family** (Rocky, Alma; on RHEL itself enable CodeReady Builder with `subscription-manager`)

```bash
sudo dnf install -y dnf-plugins-core && sudo dnf config-manager --set-enabled crb
sudo dnf install -y gcc gcc-c++ make cmake pkgconf-pkg-config protobuf-compiler git openssl
curl -fsSL https://rpm.nodesource.com/setup_24.x | sudo bash -
sudo dnf install -y nodejs
```

**macOS** (Xcode Command Line Tools and [Homebrew](https://brew.sh))

```bash
xcode-select --install          # skip if already installed
brew install protobuf cmake node@24
export PATH="$(brew --prefix node@24)/bin:$PATH"
```

**All of them:** install Rust, then build and run.

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/env"
git clone https://github.com/zyvorai/zyvor-atlas && cd zyvor-atlas
export ATLAS_ADMIN_PASSWORD="$(openssl rand -base64 18)"; echo "$ATLAS_ADMIN_PASSWORD"
make run          # builds the console, then runs the gateway on 127.0.0.1:5110
cargo install --locked --path crates/atlasctl      # optional CLI; run it in a second shell
```

FUSE, eBPF, the real Ceph, ZFS and NFS drivers and other optional features need [more packages](GETTING_STARTED.md#optional-packages).

### First sign-in

Open <http://127.0.0.1:5110> and sign in as `admin`. The password is:

| Install | Password |
|---|---|
| Container | `grep ADMIN_PASSWORD ~/atlas.env` |
| Helm | `kubectl -n zyvor-system get secret atlas-gateway-auth -o jsonpath='{.data.admin-password}' \| base64 -d; echo` |
| Source | the value printed by the `export` line above |

With these instructions there is no default password to use: you generate your own (0.13.5 and later have no built-in one at all). A source run listens on loopback only and leaves the API itself open; without the `export` line it signs `admin` in with any password. A gateway that listens beyond loopback refuses to start without authentication ([configuration](CONFIGURATION.md#network-listeners-require-authentication)). CLI and API tokens: [Getting started](GETTING_STARTED.md#sign-in-from-the-cli-or-api).

### Upgrading from 0.13.4 or earlier

These apply from 0.13.5. Several are breaking:

- **Back up the database first.** The upgrade adds migrations, and `helm rollback` or `kubectl rollout undo` alone then leaves the old gateway crash-looping; rolling back needs the old build and that backup ([rolling back](DAY2.md#rolling-back-the-gateway)).
- **Set the auth settings.** A listener beyond loopback needs `ATLAS_AUTH_REQUIRED=1`, `ATLAS_JWT_SECRET` (32+ bytes) and `ATLAS_ADMIN_PASSWORD` (12+ characters). There is no built-in admin password.
- **If others could reach the gateway while authentication was off, rotate `ATLAS_JWT_SECRET` and review the console users**; accounts and tokens created then survive the upgrade. Leave `ATLAS_JWT_SECRET_PREVIOUS` unset: a weak previous secret is now refused.

The full list (tenant namespaces, `atlasctl --yes`, volume delete, Atlas Native upgrade order) and the commands: [Deployment: upgrading](DEPLOYMENT.md#upgrading-from-0134-or-earlier).

### Atlas Native

Atlas Native on Kubernetes: the chart's default images (`ghcr.io/zyvorai/atlas-native-*`) cannot currently be pulled anonymously, so build them first ([`Dockerfile.native`](../Dockerfile.native) for the node), make them available to your cluster, and point the chart at them:

```bash
helm upgrade --install atlas-native deploy/helm/atlas-native -n atlas-native --create-namespace \
  --set image.repository=<your-registry>/atlas-native-node --set image.tag=<tag>
```

Add `-f deploy/helm/atlas-native/values-edge.yaml` for a one-pod edge site. For a k3s lab host, [`scripts/deploy-native-remote.sh`](../scripts/deploy-native-remote.sh) builds, imports and deploys with the plain manifest. More: [Getting started](GETTING_STARTED.md) · [atlasctl reference](ATLASCTL.md) · [Configuration reference](CONFIGURATION.md) · [Deployment](DEPLOYMENT.md) · [Native FS](NATIVE_FS.md) · [Chart values](../deploy/helm/atlas-native/README.md).

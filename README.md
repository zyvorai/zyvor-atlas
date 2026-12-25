<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
<div align="center">

# Atlas

**One API for the storage you have. A filesystem for the storage you need.**

[![CI](https://img.shields.io/github/actions/workflow/status/zyvorai/zyvor-atlas/ci.yml?branch=main&style=flat-square&labelColor=1d1d1f&label=CI)](https://github.com/zyvorai/zyvor-atlas/actions/workflows/ci.yml)
[![License: Zyvor Production](https://img.shields.io/badge/license-Zyvor%20Production-0071e3?style=flat-square&labelColor=1d1d1f)](LICENSE)
[![Version](https://img.shields.io/badge/version-0.13.7-0071e3?style=flat-square&labelColor=1d1d1f)](CHANGELOG.md)
[![Rust](https://img.shields.io/badge/Rust-gateway%20%C2%B7%20drivers%20%C2%B7%20native%20fs-dea584?style=flat-square&labelColor=1d1d1f&logo=rust&logoColor=white)](Cargo.toml)
[![Docs](https://img.shields.io/badge/docs-zyvorai.github.io%2Fzyvor--atlas-0071e3?style=flat-square&labelColor=1d1d1f)](https://zyvorai.github.io/zyvor-atlas/)

[![Book a demo](https://img.shields.io/badge/Book_a_demo-0071e3?style=for-the-badge)](https://zyvor.dev/schedule?utm_source=github&utm_medium=atlas&utm_campaign=readme_hero)
[![30-day PoC](https://img.shields.io/badge/30--day_PoC-000000?style=for-the-badge)](https://zyvor.dev/poc?utm_source=github&utm_medium=atlas&utm_campaign=readme_hero)
[![Docs and site](https://img.shields.io/badge/Docs_and_site-2ec4b6?style=for-the-badge)](https://zyvorai.github.io/zyvor-atlas/)

![Atlas - one API for the storage you have, a filesystem for what you need](docs/social/atlas-hero-dark.jpg)

<img src="docs/ux/anim/hero.gif" alt="Atlas Storage Center: overview, volumes, observatory, Ceph, DataBridge, alerts and jobs" width="100%">

**Atlas is two things in one platform.** A **control plane** that maps volume, snapshot and bucket intent to Ceph, NFS, ZFS, Longhorn and a Mac's own APFS disks through pluggable drivers (with experimental SAN, cloud block and WEKA drivers). And **Atlas Native**, a distributed filesystem with its own data path: striped and erasure-coded extents, sharded Raft metadata, NFS, SMB and S3 gateways, replication to a second site, and a single-node edge profile.

**4 backends + Native** · **150+ REST endpoints** · **REST · gRPC · SSE** · **Two-way DR, clean failback** · **6 DB engines in DataBridge**

[**Install**](#install) · [**Docs**](https://zyvorai.github.io/zyvor-atlas/) · [**Architecture**](docs/ARCHITECTURE.md) · [**API**](docs/API.md) · [**DR**](docs/DR.md) · [**Status**](docs/STATUS.md) · [**atlasctl**](docs/ATLASCTL.md) · [**Configuration**](docs/CONFIGURATION.md)

</div>

---

## Why teams pick Atlas

| When this happens… | Atlas gives you… |
|---|---|
| Every product talks to Ceph pools, NFS exports and ZFS datasets its own way | One intent API (volumes, snapshots, clones, CephFS RWX, S3 buckets) over REST and gRPC |
| You need a scale-out filesystem but not another vendor's appliance | Atlas Native: your own nodes, Raft metadata, erasure coding, NFS/SMB/S3/CSI, source-available under the Zyvor Production Licence |
| A second site exists, but nobody trusts the failback | Two-way RBD mirroring and native replication, with a promote guard and a status endpoint that says when it is safe |
| Edge sites have one small box and no storage team | The Native edge profile: one pod, small caches, replication or snapshot export back to the core |
| Tenants share storage with no guardrails | Per-tenant quotas, rate limiting, OIDC/SSO, Vault-backed secrets and token revocation |
| Databases must move from the cloud to the edge | DataBridge: discovery, full load, CDC and cutover onto edge databases on Ceph |
| NVMe drives wear out or hosts are undersized, and nobody sees it | Read-only NVMe health, BlueStore DB/WAL on a separate device, NVMe-oF namespaces as PVCs, and a **Fast storage** console page ([NVMe guide](docs/NVME.md)) |
| AI training and inference jobs hit storage in patterns generic dashboards miss | Heuristic AI I/O shapes per device, data-ready job gating and an MLPerf Storage harness ([AI data services](docs/AI_DATA_SERVICES.md)) |
| You want to try it without a storage cluster | `make run` starts the gateway against a fake driver so you can click through the console; [creating volumes, snapshots, buckets and backups needs a Kubernetes cluster](#without-a-cluster) |

![Capabilities at a glance: Intent, Drivers, Data, Native, Day 2](docs/ux/readme-capabilities.jpg)

---

## One API, every backend

<img src="docs/ux/anim/control-plane.svg" alt="Animated control plane: one intent API mapped to Ceph, NFS, ZFS, Longhorn and Atlas Native drivers" width="100%">

Products call stable Atlas APIs, and the `StorageDriver` trait maps the intent to a backend. Drivers cover Ceph (RBD, CephFS, RGW), NFS, ZFS, Longhorn (its write path is unit-tested only, not yet run on a live cluster), macOS disks (APFS containers and volumes, external drives, a fleet of Macs through a read-only agent, guarded erase/add/delete/eject on external disks; [docs](docs/MACOS.md)) and Atlas Native; real drivers never fabricate data, and fake modes let you try Atlas without the hardware. Experimental drivers add SAN (iSCSI), cloud block volumes (real mode: AWS discovery) and WEKA ([status](docs/STATUS.md)). Around it: **DataBridge** cloud-to-edge database migration, **Day 2** operations (alerts, maintenance, upgrade preflight, quotas, audit export), and a read-only **Ops Advisor** that scores risk and plans capacity, also exposed as MCP tools. [Architecture →](docs/ARCHITECTURE.md)

`/volumes`, `/snapshots` and `/jobs` page with `limit`/`offset` and an `X-Total-Count` header, in the console and `atlasctl` too. A volume that still has snapshots is no longer deleted: the answer is `409` naming them, so delete the snapshots first ([changelog](CHANGELOG.md)).

## Agent-ready operations

Atlas speaks the [Model Context Protocol](https://modelcontextprotocol.io) so an AI agent can look at your storage the way an operator would, with the same roles and tenant limits as the REST API. The gateway's MCP endpoint (`/api/atlas/v1/mcp`) exposes 58 **read-only** tools: inventory, the Ops Advisor (risk, incidents, anomalies, what-if), eBPF-backed I/O risk, Ceph status, DR status and preflight, DataBridge, the audit trail, jobs and snapshots. The `atlas-io` node agent serves its own authenticated `/mcp` with 13 I/O and GPU tools. The gateway's own writes are opt-in (`ATLAS_MCP_WRITE_ENABLE=1`): `create_snapshot`, `ack_alert` and `silence_alert` (at most 24 h), plus four agent-workspace tools that create, submit, reset or discard only a disposable clone, each two-phase with a single-use, five-minute confirmation token bound to the caller and arguments, and audited. Setting `ATLAS_DATA_URL` adds AI-data tools, four of them writes behind the same opt-in. A client on protocol 2026-07-28 that declares elicitation gets the plan as an `input_required` confirmation round instead; every other client keeps the token flow. Failover, delete, restore, disk wipe and token minting are never exposed. An admin can mint a **scoped agent token** limited to named tools: it works only on the MCP edge, never on REST, gRPC or `/metrics`, and denied calls are audited. With `ATLAS_MCP_IDP_ISSUER` set, the MCP endpoint (only) also accepts JWT access tokens from your identity provider, checked against its JWKS, issuer and audience; Atlas is a resource server, not an authorization server, and this has only been tested against an in-process fake IdP, never a real one. MCP can never trigger a call to an external LLM. [MCP guide →](docs/MCP.md) · [Ops Advisor →](docs/AI_ADVISOR.md) · [I/O risk →](docs/IO_RISK.md) · [Agent pack →](examples/agent)

## Run the filesystem yourself

<img src="docs/ux/anim/native-io.svg" alt="Animated Atlas Native data path: client I/O striped across nodes with Raft metadata and an S3 cold tier" width="100%">

Atlas Native is a distributed filesystem Atlas runs itself: striped, checksummed, copy-on-write extents with direct client reads and `io_uring` on raw devices; the namespace sharded across Raft groups; 3 replicas or Reed-Solomon k+m with a rebuild controller; cold extents tiered to S3; POSIX over FUSE, NFS, SMB, S3 and a Kubernetes CSI driver; quotas, POSIX ACLs and a single-node edge profile. [Native storage →](docs/NATIVE_STORAGE.md)

Across native mounts, consistency is close-to-open. From 0.13.5, appends through `O_APPEND` from several mounts no longer overwrite each other; NFS and SMB clients, older mounts, a cluster that is not fully upgraded and very large write calls are exceptions ([appends and their limits](docs/NATIVE_FS.md#appends)).

When the data nodes are full, writes end in "no space left" after a few seconds, a full metadata disk on one node no longer turns into `EIO`, and `df` reports the room that is really left ([full disks →](docs/NATIVE_FS.md#capacity-and-full-disks)). Opt-in settings let writes continue with fewer copies while nodes are down, spread new data by free space, and drain or rebalance data nodes; these are tested in process only ([metadata guide →](docs/NATIVE_METADATA.md)). A read-only cluster health view (`GET /native/health`, `atlasctl native-health`, an MCP tool and a console panel) shows node state, leaders, rebuild backlog and a stopped metadata replica ([native node →](docs/NATIVE_NODE.md)).

## Fail over, fail back cleanly

<img src="docs/ux/anim/dr-failover.svg" alt="Animated cross-site DR: replication, failover and a guarded failback" width="100%">

`GET /dr/mirrors/{id}/status` shows each site's live `rbd mirror image status` and whether a promote would be clean. Atlas refuses a non-forced promote until the local `rbd-mirror` has replayed the peer's demotion, and `?force=1` stays available for real disasters. Native clusters get asynchronous replication with read-only replicas, promote and demote. [DR guide →](docs/DR.md) · [Native replication →](docs/NATIVE_REPLICATION.md)

---

## Proof, not promises

Everything below ran on real infrastructure in the Atlas lab. Lab verification is not production support ([STATUS.md](docs/STATUS.md)).

- **Two-way RBD mirroring** between two Rook Ceph clusters, clean failback, unsafe promote refused, checksums matched at every step ([DR.md](docs/DR.md)).
- **Edge profile:** catalog memory flat at about 26 MB from 200k to 400k files, where defaults reach about 196 MB ([NATIVE_EDGE.md](docs/NATIVE_EDGE.md)).
- **Erasure coding:** about 1.5 GiB/s encode and 2 GiB/s two-shard rebuild per core on 4 MiB extents ([NATIVE_STORAGE.md](docs/NATIVE_STORAGE.md)).
- **NFS, SMB, S3 and CSI on Native** verified with real clients and a single-node k3s ([NATIVE_NFS.md](docs/NATIVE_NFS.md)).
- **DataBridge** through CDC and cutover for six source engines ([DATABRIDGE.md](docs/DATABRIDGE.md)).

**Not yet:** NVMe and RDMA benchmark numbers, an IO500 submission, GPUDirect Storage, and cross-site mirroring of RBD consistency groups.

---

### VMs and VMware migration

Atlas is the storage layer, not a hypervisor. VMs move with the rest of the Zyvor suite: [Scout](https://github.com/zyvorai/scout) scores readiness, [h2kvm](https://github.com/zyvorai/zyvor-h2kvm) repairs the guest offline and converts it to qcow2, and the VM lands on Kairon, Machina or KubeVirt with its disks on Atlas-managed Ceph, NFS, ZFS or Native storage. An `image.import` job streams a raw or qcow2 disk into an atlas-native or Ceph RBD (`rbd:pool/image`) volume with resume and a read-back checksum ([IMAGE_IMPORT.md](docs/IMAGE_IMPORT.md)).

## Application recovery drills

Capture coordinated recovery points, restore into new drill volumes, validate application
startup or Native block checksums, measure recovery objectives, and retain cleanup evidence.
The operator tool uses existing Atlas APIs and supports dependency ordering, bounded hooks,
and scheduled drills: [Application recovery guide](docs/APPLICATION_RECOVERY.md).

## AI data services (experimental)

The Python companion ships nine workflows together: shared model chunks, data-ready
job reservations, agent workspace branches, permission-aware discovery, exact-key
KV storage, immutable dataset releases, application recovery checks, per-job cost
estimates and optional Apache Iceberg maintenance. It uses a separate authenticated
API and CLI; external schedulers and serving engines integrate through explicit SDK
adapters. [Guide and limitations](docs/AI_DATA_SERVICES.md).

## Built for AI workloads (honest status)

What exists today: heuristic I/O shape labels per device from the eBPF sensor (`GET /io/ai`, the `io_ai` MCP tool, a Fast storage console page), a data-ready gate for Kubernetes init containers, an MLPerf Storage harness image, and an optional RDMA transport foundation for the native data node. What does not: no GPUDirect Storage, no RDMA NIC or throughput measurement, no MLPerf submission, no vLLM connector run. Heuristics are labelled as heuristics and never change a risk score. [Status →](docs/STATUS.md) · [MLPerf harness →](docs/MLPERF.md)

## The console

<div align="center">
<img src="docs/ux/night-00-overview.png" alt="Atlas Storage Center overview" width="820">
</div>

<table>
<tr>
<td width="33%"><img src="docs/ux/night-01-volumes.png" alt="Volumes"><br><sub>Volumes</sub></td>
<td width="33%"><img src="docs/ux/night-03-ceph.png" alt="Ceph"><br><sub>Ceph</sub></td>
<td width="33%"><img src="docs/ux/night-05-alerts.png" alt="Alerts"><br><sub>Alerts</sub></td>
</tr>
</table>

Full tour: [Gallery](https://zyvorai.github.io/zyvor-atlas/gallery). Screenshots show the console running in the lab with demo data: the Ceph, NFS, ZFS and database sources are Atlas's fake drivers.

## Install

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

`ghcr.io/zyvorai/atlas-ceph` is the same gateway with the Ceph client, for a [real cluster](docs/DEPLOYMENT.md).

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

`auth.createSecret=true` generates the secrets but also leaves them in the Helm release history; beyond a trial, create the Secret yourself ([chart guide](deploy/helm/atlas/README.md)).

### From source

You need a C/C++ toolchain, `make`, CMake, `protoc`, Node.js 24 with npm 11 ([`.nvmrc`](crates/atlas-gateway/ui/.nvmrc)) and rustup, which picks up the Rust version pinned in [`rust-toolchain.toml`](rust-toolchain.toml). No database server is needed (SQLite).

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

FUSE, eBPF, the real Ceph, ZFS and NFS drivers and other optional features need [more packages](docs/GETTING_STARTED.md#optional-packages).

### First sign-in

Open <http://127.0.0.1:5110> and sign in as `admin`. The password is:

| Install | Password |
|---|---|
| Container | `grep ADMIN_PASSWORD ~/atlas.env` |
| Helm | `kubectl -n zyvor-system get secret atlas-gateway-auth -o jsonpath='{.data.admin-password}' \| base64 -d; echo` |
| Source | the value printed by the `export` line above |

With these instructions there is no default password to use: you generate your own (0.13.5 and later have no built-in one at all). A source run listens on loopback only and leaves the API itself open; without the `export` line it signs `admin` in with any password. A gateway that listens beyond loopback refuses to start without authentication ([configuration](docs/CONFIGURATION.md#network-listeners-require-authentication)). CLI and API tokens: [Getting started](docs/GETTING_STARTED.md#sign-in-from-the-cli-or-api).

### Upgrading from 0.13.4 or earlier

These apply from 0.13.5. Several are breaking:

- **Back up the database first.** The upgrade adds migrations, and `helm rollback` or `kubectl rollout undo` alone then leaves the old gateway crash-looping; rolling back needs the old build and that backup ([rolling back](docs/DAY2.md#rolling-back-the-gateway)).
- **Set the auth settings.** A listener beyond loopback needs `ATLAS_AUTH_REQUIRED=1`, `ATLAS_JWT_SECRET` (32+ bytes) and `ATLAS_ADMIN_PASSWORD` (12+ characters). There is no built-in admin password.
- **If others could reach the gateway while authentication was off, rotate `ATLAS_JWT_SECRET` and review the console users**; accounts and tokens created then survive the upgrade. Leave `ATLAS_JWT_SECRET_PREVIOUS` unset: a weak previous secret is now refused.

The full list (tenant namespaces, `atlasctl --yes`, volume delete, Atlas Native upgrade order) and the commands: [Deployment: upgrading](docs/DEPLOYMENT.md#upgrading-from-0134-or-earlier).

### Atlas Native

Atlas Native on Kubernetes: the chart's default images (`ghcr.io/zyvorai/atlas-native-*`) cannot currently be pulled anonymously, so build them first ([`Dockerfile.native`](Dockerfile.native) for the node), make them available to your cluster, and point the chart at them:

```bash
helm upgrade --install atlas-native deploy/helm/atlas-native -n atlas-native --create-namespace \
  --set image.repository=<your-registry>/atlas-native-node --set image.tag=<tag>
```

Add `-f deploy/helm/atlas-native/values-edge.yaml` for a one-pod edge site. For a k3s lab host, [`scripts/deploy-native-remote.sh`](scripts/deploy-native-remote.sh) builds, imports and deploys with the plain manifest. More: [Getting started](docs/GETTING_STARTED.md) · [atlasctl reference](docs/ATLASCTL.md) · [Configuration reference](docs/CONFIGURATION.md) · [Deployment](docs/DEPLOYMENT.md) · [Native FS](docs/NATIVE_FS.md) · [Chart values](deploy/helm/atlas-native/README.md).

## What it is, and is not

Atlas is source-available under the Zyvor Production Licence v2.0: a commercial license is needed to run it ([licensing](docs/LICENSING.md)). What is verified where, and what is lab-only (including the experimental live eBPF attach), is in [docs/STATUS.md](docs/STATUS.md). History: [CHANGELOG.md](CHANGELOG.md).

## Part of the Zyvor stack

**[Aether](https://github.com/zyvorai/Aether)** runtime portability plane · **[Zorvia](https://github.com/zyvorai/zyvor-zorvia)** KubeVirt VM platform · **[Kryton](https://github.com/zyvorai/zyvor-kryton)** · **[Transiva](https://github.com/zyvorai/zyvor-transiva)** VM migration · [zyvor.dev](https://zyvor.dev)

## Support

A commercial license is required under the Zyvor Production Licence v2.0 (sales@zyvor.dev). Older tags used other licenses, see the [CHANGELOG](CHANGELOG.md). If it helps you, you can donate any amount you like: <https://rzp.io/rzp/utwdYh3>. A donation is voluntary and supports development and maintenance of the current code. It is not a purchase: it buys no support, SLA, features, priority or license, and it is not tax-deductible (Zyvor AI Labs Private Limited is a company, not a charity). Zyvor Enterprise (supported releases, SLAs, a named contact and enterprise features) is separate: sales@zyvor.dev.

## License and support

**Free, with no order** ([Atlas Free Use Addendum](FREE-USE-ADDENDUM.md)): evaluate on any number of nodes for 60 days (no production use), or run up to 3 nodes, production included. This applies where other text here says a paid order is needed.

Source-available under the [Zyvor Production Licence v2.0](LICENSE) ([NOTICE](NOTICE)). A 30-day trial is available on request from sales@zyvor.dev (a paid evaluation Order at no charge); production and any other use needs a paid Order. **Zyvor Enterprise** adds supported releases, deployment and upgrade guidance, priority incident triage, a named technical contact and 24x7 critical intake: per usable TB per year from USD 12 (INR 1,189 in India incl. 18% GST), minimums from USD 6,000 (INR 594,720): [plans and list rates](docs/SUBSCRIPTION-MODEL.md) · [buy / get a quote](https://zyvor.dev/buy) · [pricing](https://zyvor.dev/pricing?utm_source=github&utm_medium=atlas&utm_campaign=readme_license) · [sales@zyvor.dev](mailto:sales@zyvor.dev). Orders of USD 5,000 or more and quotes are invoiced in USD through Skydo.

Contributing: [CONTRIBUTING.md](CONTRIBUTING.md), under the [CLA](CLA.md) and [DCO](DCO.md) (`git commit -s`), governed by the [Code of Conduct](CODE_OF_CONDUCT.md). Where CI runs and how to run the gates yourself: [CI runners](docs/CI_RUNNERS.md). Security issues: [SECURITY.md](SECURITY.md).

<div align="center">

### Put every storage backend behind one API, and run the filesystem yourself

[![Book a demo](https://img.shields.io/badge/Book_a_demo-0071e3?style=for-the-badge)](https://zyvor.dev/schedule?utm_source=github&utm_medium=atlas&utm_campaign=readme_footer)
[![30-day PoC](https://img.shields.io/badge/Start_a_30--day_PoC-000000?style=for-the-badge)](https://zyvor.dev/poc?utm_source=github&utm_medium=atlas&utm_campaign=readme_footer)
[![Pricing](https://img.shields.io/badge/Pricing-1d1d1f?style=for-the-badge)](https://zyvor.dev/pricing?utm_source=github&utm_medium=atlas&utm_campaign=readme_footer)
[![Contact sales](https://img.shields.io/badge/Contact_sales-2ec4b6?style=for-the-badge)](mailto:sales@zyvor.dev?subject=Atlas)
[![Star on GitHub](https://img.shields.io/github/stars/zyvorai/zyvor-atlas?style=for-the-badge&logo=github&label=Star&color=2997ff)](https://github.com/zyvorai/zyvor-atlas)

</div>

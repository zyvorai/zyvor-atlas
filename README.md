<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
<div align="center">

<img src="docs/assets/hero.svg" width="100%" alt="Atlas: one API for the storage you have. A storage control plane and its own filesystem.">

<p align="center"><b>Ask for a volume, a snapshot or a bucket, and let Atlas deal with whatever storage is underneath.</b></p>

[![CI](https://github.com/zyvorai/zyvor-atlas/actions/workflows/ci.yml/badge.svg)](https://github.com/zyvorai/zyvor-atlas/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/zyvorai/zyvor-atlas?label=release&color=0071e3)](https://github.com/zyvorai/zyvor-atlas/releases)
[![License: Zyvor Production Licence v2.0](https://img.shields.io/badge/license-Zyvor_Production_Licence_v2.0-0071e3)](LICENSE)

[Quickstart](#quickstart) &nbsp;·&nbsp; [Documentation](https://zyvorai.github.io/zyvor-atlas/) &nbsp;·&nbsp; [Architecture](docs/ARCHITECTURE.md) &nbsp;·&nbsp; [API](docs/API.md) &nbsp;·&nbsp; [Status](docs/STATUS.md)

</div>

![Atlas Storage Center: overview, volumes, live performance, Ceph, migration plans, alerts and jobs](docs/ux/anim/hero.gif)

Atlas is a **control plane** for volume, snapshot and bucket intent on Ceph, NFS, ZFS, Longhorn and a Mac's own APFS disks, and **Atlas Native**, a distributed filesystem with its own data path. The screenshots use demo data from Atlas's fake drivers.

<a id="install"></a><a id="from-source"></a><a id="kubernetes-helm"></a>

## Quickstart

Needs Docker and `openssl`. It starts the gateway with the fake Ceph driver, so no storage cluster is needed.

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

Open <http://127.0.0.1:5110> and sign in as `admin` with the password from `grep ADMIN_PASSWORD ~/atlas.env`. The image is **amd64 only**: on Apple Silicon add `--platform linux/amd64`; ARM64 Linux also needs amd64 emulation, or the container exits with `exec format error`. Do not deploy `:latest`.

<a id="without-a-cluster"></a>

Without a Kubernetes cluster, discovery, inventory and the console run on fixture data. Writes such as volumes, snapshots, buckets and backups are accepted and the job then fails with `no Kubernetes cluster is attached; cannot run the write path`.

[Helm, source builds, upgrading and Atlas Native](docs/INSTALL.md). Coming from 0.13.4 or earlier? Read [upgrading](docs/INSTALL.md#upgrading-from-0134-or-earlier) first.

## What you get

<table>
<tr>
<td width="50%" valign="top">

**One intent API**<br>
Volumes, snapshots, clones, CephFS RWX and S3 buckets over REST and gRPC, mapped to backends by drivers.

</td>
<td width="50%" valign="top">

**Atlas Native**<br>
Raft metadata, replicas or erasure coding, NFS, SMB, S3 and CSI, and a single-node edge profile. [Native storage](docs/NATIVE_STORAGE.md)

</td>
</tr>
<tr>
<td width="50%" valign="top">

**DR and failback**<br>
Two-way RBD mirroring and native replication with a guard against unsafe promotion. [DR](docs/DR.md)

</td>
<td width="50%" valign="top">

**Day 2**<br>
Alerts, maintenance, upgrade preflight, quotas, audit export and a read-only Ops Advisor.

</td>
</tr>
<tr>
<td width="50%" valign="top">

**DataBridge**<br>
Database migration with full load, change capture and cutover. [DataBridge](docs/DATABRIDGE.md)

</td>
<td width="50%" valign="top">

**Agent access**<br>
An MCP endpoint that is read-only by default; a few writes are opt-in. [MCP](docs/MCP.md)

</td>
</tr>
</table>

Some drivers are experimental and Longhorn's write path is unit-tested only. What is verified, and what is lab-only, is in [Status](docs/STATUS.md). Lab verification is not production support.

## How it works

```mermaid
flowchart LR
  C["atlasctl, console,<br/>REST, gRPC, MCP"] --> G["atlas-gateway"]
  G --> J["async jobs"]
  G --> I[("inventory + audit<br/>SQLite or Postgres")]
  J --> D["StorageDriver trait"]
  D --> E["Ceph, NFS, ZFS,<br/>Longhorn, macOS"]
  D --> N["Atlas Native<br/>Raft metadata, replicas or EC"]
```

[Architecture](docs/ARCHITECTURE.md)

## Documentation

| Topic | Pages |
|---|---|
| Start | [Install](docs/INSTALL.md) · [Getting started](docs/GETTING_STARTED.md) · [Overview](docs/OVERVIEW.md) |
| Reference | [API](docs/API.md) · [atlasctl](docs/ATLASCTL.md) · [Configuration](docs/CONFIGURATION.md) |
| Operate | [Deployment](docs/DEPLOYMENT.md) · [Day 2](docs/DAY2.md) · [DR](docs/DR.md) |
| Project | [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [CLA](CLA.md) · [DCO](DCO.md) · [Code of Conduct](CODE_OF_CONDUCT.md) · [CI runners](docs/CI_RUNNERS.md) · [Security](SECURITY.md) |

## Licence

**Free** on up to 3 nodes for your own use, production included.\
**Free to evaluate** for 60 days on any number of nodes (not for production).\
**Anything else** needs a paid order: [pricing](https://zyvor.dev/pricing) · sales@zyvor.dev

Source-available under the [Zyvor Production Licence v2.0](LICENSE) with the
[Free Use Addendum](FREE-USE-ADDENDUM.md). Those files are the terms; this is a summary.
Earlier releases keep the licence they shipped with.

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/social/atlas-banner-dark.png">
  <img src="docs/social/atlas-banner-light.png" width="840" alt="Atlas: one API for the storage you have. A storage control plane and its own filesystem.">
</picture>

[![CI](https://github.com/zyvorai/zyvor-atlas/actions/workflows/ci.yml/badge.svg)](https://github.com/zyvorai/zyvor-atlas/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/zyvorai/zyvor-atlas?label=release&color=0071e3)](https://github.com/zyvorai/zyvor-atlas/releases)
[![License: Zyvor Production Licence v2.0](https://img.shields.io/badge/license-Zyvor_Production_Licence_v2.0-0071e3)](LICENSE)

[Quickstart](#quickstart) &nbsp;·&nbsp; [Documentation](https://zyvorai.github.io/zyvor-atlas/) &nbsp;·&nbsp; [Architecture](docs/ARCHITECTURE.md) &nbsp;·&nbsp; [API](docs/API.md) &nbsp;·&nbsp; [Status](docs/STATUS.md)

</div>

![Atlas Storage Center: overview, volumes, observatory, Ceph, DataBridge, alerts and jobs](docs/ux/anim/hero.gif)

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

| Feature | What it does |
|---|---|
| **One intent API** | Volumes, snapshots, clones, CephFS RWX and S3 buckets over REST and gRPC, mapped to backends by drivers. |
| **Atlas Native** | Raft metadata, replicas or erasure coding, NFS, SMB, S3 and CSI, and a single-node edge profile. [Native storage](docs/NATIVE_STORAGE.md) |
| **DR and failback** | Two-way RBD mirroring and native replication with a guard against unsafe promotion. [DR](docs/DR.md) |
| **Day 2** | Alerts, maintenance, upgrade preflight, quotas, audit export and a read-only Ops Advisor. |
| **DataBridge** | Database migration with full load, change capture and cutover. [DataBridge](docs/DATABRIDGE.md) |
| **Agent access** | An MCP endpoint that is read-only by default; a few writes are opt-in. [MCP](docs/MCP.md) |

Some drivers are experimental and Longhorn's write path is unit-tested only. What is verified, and what is lab-only, is in [Status](docs/STATUS.md). Lab verification is not production support.

## Documentation

| Topic | Pages |
|---|---|
| Start | [Install](docs/INSTALL.md) · [Getting started](docs/GETTING_STARTED.md) · [Overview](docs/OVERVIEW.md) |
| Reference | [API](docs/API.md) · [atlasctl](docs/ATLASCTL.md) · [Configuration](docs/CONFIGURATION.md) |
| Operate | [Deployment](docs/DEPLOYMENT.md) · [Day 2](docs/DAY2.md) · [DR](docs/DR.md) |
| Project | [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [CLA](CLA.md) · [DCO](DCO.md) · [Code of Conduct](CODE_OF_CONDUCT.md) · [CI runners](docs/CI_RUNNERS.md) · [Security](SECURITY.md) |

## Support

It is free to evaluate for 60 days (no production use), and free for your own internal operations on up to 3 nodes, production included, under the [Free Use Addendum](FREE-USE-ADDENDUM.md). Other use needs a commercial license (sales@zyvor.dev). The terms are the Zyvor Production Licence v2.0. Older tags used other licenses, see the [CHANGELOG](CHANGELOG.md). If it helps you, you can donate any amount you like: <https://rzp.io/rzp/utwdYh3>. A donation is voluntary and supports development and maintenance of the current code. It is not a purchase: it buys no support, SLA, features, priority or license, and it is not tax-deductible (Zyvor AI Labs Private Limited is a company, not a charity). Zyvor Enterprise (supported releases, SLAs, a named contact and enterprise features) is separate: sales@zyvor.dev.

## License and support

**Free, with no order** ([Atlas Free Use Addendum](FREE-USE-ADDENDUM.md)): evaluate on any number of nodes for 60 days (no production use), or run up to 3 nodes, production included. This applies where other text here says a paid order is needed.

Source-available under the [Zyvor Production Licence v2.0](LICENSE) ([NOTICE](NOTICE)). Under the [Free Use Addendum](FREE-USE-ADDENDUM.md), evaluation is free for 60 days on any number of nodes (no production use), and use on up to 3 nodes for your own internal operations, production included, is free; beyond that a paid Order is needed. **Zyvor Enterprise** adds supported releases, deployment and upgrade guidance, priority incident triage, a named technical contact and 24x7 critical intake: per usable TB per year from USD 12 (INR 1,189 in India incl. 18% GST), minimums from USD 6,000 (INR 594,720): [plans and list rates](docs/SUBSCRIPTION-MODEL.md) · [buy / get a quote](https://zyvor.dev/buy) · [pricing](https://zyvor.dev/pricing?utm_source=github&utm_medium=atlas&utm_campaign=readme_license) · [sales@zyvor.dev](mailto:sales@zyvor.dev). Orders of USD 5,000 or more and quotes are invoiced in USD through Skydo.

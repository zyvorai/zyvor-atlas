<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Atlas overview

What Atlas does, what was verified in the lab, and the console.

[Back to the README](../README.md)

## Why teams pick Atlas

| When this happens… | Atlas gives you… |
|---|---|
| Every product talks to Ceph pools, NFS exports and ZFS datasets its own way | One intent API (volumes, snapshots, clones, CephFS RWX, S3 buckets) over REST and gRPC |
| You need a scale-out filesystem but not another vendor's appliance | Atlas Native: your own nodes, Raft metadata, erasure coding, NFS/SMB/S3/CSI, source-available under the Zyvor Production Licence |
| A second site exists, but nobody trusts the failback | Two-way RBD mirroring and native replication, with a promote guard and a status endpoint that says when it is safe |
| Edge sites have one small box and no storage team | The Native edge profile: one pod, small caches, replication or snapshot export back to the core |
| Tenants share storage with no guardrails | Per-tenant quotas, rate limiting, OIDC/SSO, Vault-backed secrets and token revocation |
| Databases must move from the cloud to the edge | DataBridge: discovery, full load, CDC and cutover onto edge databases on Ceph |
| NVMe drives wear out or hosts are undersized, and nobody sees it | Read-only NVMe health, BlueStore DB/WAL on a separate device, NVMe-oF namespaces as PVCs, and a **Fast storage** console page ([NVMe guide](NVME.md)) |
| AI training and inference jobs hit storage in patterns generic dashboards miss | Heuristic AI I/O shapes per device, data-ready job gating and an MLPerf Storage harness ([AI data services](AI_DATA_SERVICES.md)) |
| You want to try it without a storage cluster | `make run` starts the gateway against a fake driver so you can click through the console; [creating volumes, snapshots, buckets and backups needs a Kubernetes cluster](INSTALL.md#without-a-cluster) |

![Capabilities at a glance: Intent, Drivers, Data, Native, Day 2](ux/readme-capabilities.jpg)

---

## One API, every backend

<img src="ux/anim/control-plane.svg" alt="Animated control plane: one intent API mapped to Ceph, NFS, ZFS, Longhorn and Atlas Native drivers" width="100%">

Products call stable Atlas APIs, and the `StorageDriver` trait maps the intent to a backend. Drivers cover Ceph (RBD, CephFS, RGW), NFS, ZFS, Longhorn (its write path is unit-tested only, not yet run on a live cluster), macOS disks (APFS containers and volumes, external drives, a fleet of Macs through a read-only agent, guarded erase/add/delete/eject on external disks; [docs](MACOS.md)) and Atlas Native; real drivers never fabricate data, and fake modes let you try Atlas without the hardware. Experimental drivers add SAN (iSCSI), cloud block volumes (real mode: AWS discovery) and WEKA ([status](STATUS.md)). Around it: **DataBridge** cloud-to-edge database migration, **Day 2** operations (alerts, maintenance, upgrade preflight, quotas, audit export), and a read-only **Ops Advisor** that scores risk and plans capacity, also exposed as MCP tools. [Architecture →](ARCHITECTURE.md)

`/volumes`, `/snapshots` and `/jobs` page with `limit`/`offset` and an `X-Total-Count` header, in the console and `atlasctl` too. A volume that still has snapshots is no longer deleted: the answer is `409` naming them, so delete the snapshots first ([changelog](../CHANGELOG.md)).

## Agent-ready operations

Atlas speaks the [Model Context Protocol](https://modelcontextprotocol.io) so an AI agent can look at your storage the way an operator would, with the same roles and tenant limits as the REST API. The gateway's MCP endpoint (`/api/atlas/v1/mcp`) exposes 58 **read-only** tools: inventory, the Ops Advisor (risk, incidents, anomalies, what-if), eBPF-backed I/O risk, Ceph status, DR status and preflight, DataBridge, the audit trail, jobs and snapshots. The `atlas-io` node agent serves its own authenticated `/mcp` with 13 I/O and GPU tools. The gateway's own writes are opt-in (`ATLAS_MCP_WRITE_ENABLE=1`): `create_snapshot`, `ack_alert` and `silence_alert` (at most 24 h), plus four agent-workspace tools that create, submit, reset or discard only a disposable clone, each two-phase with a single-use, five-minute confirmation token bound to the caller and arguments, and audited. Setting `ATLAS_DATA_URL` adds AI-data tools, four of them writes behind the same opt-in. A client on protocol 2026-07-28 that declares elicitation gets the plan as an `input_required` confirmation round instead; every other client keeps the token flow. Failover, delete, restore, disk wipe and token minting are never exposed. An admin can mint a **scoped agent token** limited to named tools: it works only on the MCP edge, never on REST, gRPC or `/metrics`, and denied calls are audited. With `ATLAS_MCP_IDP_ISSUER` set, the MCP endpoint (only) also accepts JWT access tokens from your identity provider, checked against its JWKS, issuer and audience; Atlas is a resource server, not an authorization server, and this has only been tested against an in-process fake IdP, never a real one. MCP can never trigger a call to an external LLM. [MCP guide →](MCP.md) · [Ops Advisor →](AI_ADVISOR.md) · [I/O risk →](IO_RISK.md) · [Agent pack →](../examples/agent)

## Run the filesystem yourself

<img src="ux/anim/native-io.svg" alt="Animated Atlas Native data path: client I/O striped across nodes with Raft metadata and an S3 cold tier" width="100%">

Atlas Native is a distributed filesystem Atlas runs itself: striped, checksummed, copy-on-write extents with direct client reads and `io_uring` on raw devices; the namespace sharded across Raft groups; 3 replicas or Reed-Solomon k+m with a rebuild controller; cold extents tiered to S3; POSIX over FUSE, NFS, SMB, S3 and a Kubernetes CSI driver; quotas, POSIX ACLs and a single-node edge profile. [Native storage →](NATIVE_STORAGE.md)

Across native mounts, consistency is close-to-open. From 0.13.5, appends through `O_APPEND` from several mounts no longer overwrite each other; NFS and SMB clients, older mounts, a cluster that is not fully upgraded and very large write calls are exceptions ([appends and their limits](NATIVE_FS.md#appends)).

When the data nodes are full, writes end in "no space left" after a few seconds, a full metadata disk on one node no longer turns into `EIO`, and `df` reports the room that is really left ([full disks →](NATIVE_FS.md#capacity-and-full-disks)). Opt-in settings let writes continue with fewer copies while nodes are down, spread new data by free space, and drain or rebalance data nodes; these are tested in process only ([metadata guide →](NATIVE_METADATA.md)). A read-only cluster health view (`GET /native/health`, `atlasctl native-health`, an MCP tool and a console panel) shows node state, leaders, rebuild backlog and a stopped metadata replica ([native node →](NATIVE_NODE.md)).

## Fail over, fail back cleanly

<img src="ux/anim/dr-failover.svg" alt="Animated cross-site DR: replication, failover and a guarded failback" width="100%">

`GET /dr/mirrors/{id}/status` shows each site's live `rbd mirror image status` and whether a promote would be clean. Atlas refuses a non-forced promote until the local `rbd-mirror` has replayed the peer's demotion, and `?force=1` stays available for real disasters. Native clusters get asynchronous replication with read-only replicas, promote and demote. [DR guide →](DR.md) · [Native replication →](NATIVE_REPLICATION.md)

---

## Proof, not promises

Everything below ran on real infrastructure in the Atlas lab. Lab verification is not production support ([STATUS.md](STATUS.md)).

- **Two-way RBD mirroring** between two Rook Ceph clusters, clean failback, unsafe promote refused, checksums matched at every step ([DR.md](DR.md)).
- **Edge profile:** catalog memory flat at about 26 MB from 200k to 400k files, where defaults reach about 196 MB ([NATIVE_EDGE.md](NATIVE_EDGE.md)).
- **Erasure coding:** about 1.5 GiB/s encode and 2 GiB/s two-shard rebuild per core on 4 MiB extents ([NATIVE_STORAGE.md](NATIVE_STORAGE.md)).
- **NFS, SMB, S3 and CSI on Native** verified with real clients and a single-node k3s ([NATIVE_NFS.md](NATIVE_NFS.md)).
- **DataBridge** through CDC and cutover for six source engines ([DATABRIDGE.md](DATABRIDGE.md)).

**Not yet:** NVMe and RDMA benchmark numbers, an IO500 submission, GPUDirect Storage, and cross-site mirroring of RBD consistency groups.

---

### VMs and VMware migration

Atlas is the storage layer, not a hypervisor. VMs move with the rest of the Zyvor suite: [Scout](https://github.com/zyvorai/scout) scores readiness, [h2kvm](https://github.com/zyvorai/zyvor-h2kvm) repairs the guest offline and converts it to qcow2, and the VM lands on Kairon, Machina or KubeVirt with its disks on Atlas-managed Ceph, NFS, ZFS or Native storage. An `image.import` job streams a raw or qcow2 disk into an atlas-native or Ceph RBD (`rbd:pool/image`) volume with resume and a read-back checksum ([IMAGE_IMPORT.md](IMAGE_IMPORT.md)).

## Application recovery drills

Capture coordinated recovery points, restore into new drill volumes, validate application
startup or Native block checksums, measure recovery objectives, and retain cleanup evidence.
The operator tool uses existing Atlas APIs and supports dependency ordering, bounded hooks,
and scheduled drills: [Application recovery guide](APPLICATION_RECOVERY.md).

## AI data services (experimental)

The Python companion ships nine workflows together: shared model chunks, data-ready
job reservations, agent workspace branches, permission-aware discovery, exact-key
KV storage, immutable dataset releases, application recovery checks, per-job cost
estimates and optional Apache Iceberg maintenance. It uses a separate authenticated
API and CLI; external schedulers and serving engines integrate through explicit SDK
adapters. [Guide and limitations](AI_DATA_SERVICES.md).

## Built for AI workloads (honest status)

What exists today: heuristic I/O shape labels per device from the eBPF sensor (`GET /io/ai`, the `io_ai` MCP tool, a Fast storage console page), a data-ready gate for Kubernetes init containers, an MLPerf Storage harness image, and an optional RDMA transport foundation for the native data node. What does not: no GPUDirect Storage, no RDMA NIC or throughput measurement, no MLPerf submission, no vLLM connector run. Heuristics are labelled as heuristics and never change a risk score. [Status →](STATUS.md) · [MLPerf harness →](MLPERF.md)

## The console

<div align="center">
<img src="ux/night-00-overview.png" alt="Atlas Storage Center overview" width="820">
</div>

<table>
<tr>
<td width="33%"><img src="ux/night-01-volumes.png" alt="Volumes"><br/><sub>Volumes</sub></td>
<td width="33%"><img src="ux/night-03-ceph.png" alt="Ceph"><br/><sub>Ceph</sub></td>
<td width="33%"><img src="ux/night-05-alerts.png" alt="Alerts"><br/><sub>Alerts</sub></td>
</tr>
</table>

Full tour: [Gallery](https://zyvorai.github.io/zyvor-atlas/gallery). Screenshots show the console running in the lab with demo data: the Ceph, NFS, ZFS and database sources are Atlas's fake drivers.

## What it is, and is not

Atlas is source-available under the Zyvor Production Licence v2.0: a commercial license is needed to run it beyond the free grants of the [Free Use Addendum](https://github.com/zyvorai/zyvor-atlas/blob/main/FREE-USE-ADDENDUM.md) ([licensing](LICENSING.md)). What is verified where, and what is lab-only (including the experimental live eBPF attach), is in [docs/STATUS.md](STATUS.md). History: [CHANGELOG.md](../CHANGELOG.md).

## Part of the Zyvor stack

**[Aether](https://github.com/zyvorai/Aether)** runtime portability plane · **[Zorvia](https://github.com/zyvorai/zyvor-zorvia)** KubeVirt VM platform · **[Kryton](https://github.com/zyvorai/zyvor-kryton)** · **[Transiva](https://github.com/zyvorai/zyvor-transiva)** VM migration · [zyvor.dev](https://zyvor.dev)

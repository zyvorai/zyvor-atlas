<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Volume, volume group and VM snapshots

KubeVirt `VirtualMachineSnapshot`, Atlas snapshots and backups all rest on Kubernetes
`VolumeSnapshot`. Installing Atlas creates the missing pieces; no separate setup step.

| Piece | Provided by |
|---|---|
| VolumeSnapshot CRDs, snapshot-controller (`kube-system`) | Atlas, if missing |
| `zyvor-rbd-snapclass`, `zyvor-cephfs-snapclass` | Atlas, if missing and Rook's CSI driver is installed |
| VolumeGroupSnapshot CRDs | Atlas, if missing |
| `zyvor-rbd-groupsnapclass`, `zyvor-cephfs-groupsnapclass` | Atlas, if missing (see [Volume group snapshots](#volume-group-snapshots)) |
| `atlas-native-fs` class and its sidecar | `atlas-native` chart, when `csi.enabled` |
| `csi-snapshotter` sidecar of the Ceph drivers | **Rook** |
| KubeVirt (and CDI) | **you** |

## Who runs it

`deploy/helm/atlas/files/snapshot/snapshot-setup.sh`, from: a pre-install/pre-upgrade hook Job in
both charts, `scripts/deploy-ceph-gateway-remote.sh`, and `deploy/rook-ceph-lab/up.sh`. The raw
`deploy/k8s/*.yaml` manifests and `scripts/deploy-remote.sh` do not run it.

```bash
kubectl -n <release-namespace> logs job/<deployment-name>-snapshot-setup   # what it did; kept one day
```

## What it creates and leaves alone

- It only creates. Existing CRDs, controllers and classes are never updated, adopted, deleted or
  downgraded.
- What it creates is not part of the Helm release: `helm upgrade`, `rollback` and `uninstall` leave
  it, and user snapshots, in place. Remove it by hand if you really want it gone.
- `zyvor-rbd-snapclass` is what Atlas asks for by name, so it is created whenever that name is absent,
  even beside another RBD class. It is marked default only when the cluster has no default snapshot
  class at all and the RBD driver already has another class, because KubeVirt cannot choose between
  two unmarked ones. If some other driver's class is default and no RBD class is, the setup warns:
  mark one RBD class default yourself.
- The CephFS and atlas-native classes are not added when their driver already has classes with none
  default (a second one would stop KubeVirt choosing). Pass `snapshot_class` to Atlas in that case.
- A controller is recognised by a Deployment or StatefulSet mentioning `snapshot-controller`, or its
  leader-election Lease. Some managed clusters run it on the control plane where neither is visible:
  set `snapshots.setup.controller=skip`. A stale Lease with no controller needs `install`.

## Ceph: the csi-snapshotter sidecar

Without it a VolumeSnapshot never becomes `readyToUse`. The setup and the chart notes warn when it is
absent. Atlas does not edit Rook's configuration. With the `ceph-csi-drivers` chart, set for each
driver and upgrade:

```yaml
drivers:
  rbd: { snapshotPolicy: volumeSnapshot }
  cephfs: { snapshotPolicy: volumeSnapshot }
```

Merge this into your existing values. The classes assume Rook's default driver names
(`<namespace>.rbd.csi.ceph.com`) and secrets (`rook-csi-{rbd,cephfs}-provisioner`).

## Volume group snapshots

Atlas does not set these up unless you ask: `snapshots.setup.groupSnapshots=true` in the chart, or
`GROUP_SNAPSHOTS=auto` for the script. Once the group CRDs exist, Rook can switch its
`csi-snapshotter` sidecars to group snapshots. A sidecar too old for the installed CRDs (seen with
v8.0.1, which looks for `v1alpha1`) then stops handling **every** snapshot, RBD and CephFS. Setup refuses
`GROUP_SNAPSHOTS=auto` while a Ceph CSI provisioner's sidecar is older than v8.4 or its version cannot
be read (a digest-only image); with a mirrored image of a known good version, create the CRDs and
classes by hand. The guard only covers setup: it does not remove CRDs that are already there, and
installing an old Rook afterwards is not caught. To recover, set `CSI_ENABLE_VOLUME_GROUP_SNAPSHOT: "false"` in
`rook-ceph-operator-config`.

A `VolumeGroupSnapshot` (`groupsnapshot.storage.k8s.io/v1`, GA with Kubernetes 1.36) takes one
snapshot of every PVC a label selector matches. This is separate from `/volume-groups`
([DR.md](DR.md)), which groups direct RBD images that have no PVC.

Three things have to be in place:

1. **CRDs and snapshot-controller** (external-snapshotter). The `v1` API is served from v8.6.0; the
   feature is on by default from v8.7.0 and needs `--feature-gates=CSIVolumeGroupSnapshot=true` on
   v8.6. Atlas installs v8.7.0 where nothing is there.
2. **The csi-snapshotter sidecar with the feature on.** With Rook's `ceph-csi-drivers` chart set
   `snapshotPolicy: volumeGroupSnapshot` (it covers ordinary snapshots too) for `rbd` and/or
   `cephfs`. Atlas does not change Rook's configuration.
3. **A `VolumeGroupSnapshotClass`.** The RBD one needs a `pool`, the CephFS one an `fsName`. Atlas
   takes each from the driver's StorageClasses when they name exactly one; otherwise set
   `snapshots.setup.rbdGroupPool` / `cephfsGroupFsName` (`RBD_GROUP_POOL` / `CEPHFS_GROUP_FSNAME`
   for the script). By default the CRDs and classes are skipped.

Ceph-CSI support, as published at v3.18.2: the
[support matrix](https://github.com/ceph/ceph-csi/blob/v3.18.2/README.md#support-matrix) lists
**CephFS** group snapshots as **Alpha** (Ceph-CSI 3.11+, Squid 19+, Kubernetes 1.31+). **RBD** has
the driver code and
[examples](https://github.com/ceph/ceph-csi/tree/v3.18.2/examples/rbd) but no line in that matrix.
Ceph-CSI moved to the `v1` API in 3.18.0.

**An existing install is not upgraded.** Atlas only creates, so a snapshot-controller it installed
earlier (v8.2.0) stays, and the setup warns. To use group snapshots there, upgrade it yourself:

```bash
kubectl apply -f deploy/helm/atlas/files/snapshot/  # CRDs, controller RBAC and Deployment
kubectl -n kube-system set image deployment/snapshot-controller \
  snapshot-controller=registry.k8s.io/sig-storage/snapshot-controller:v8.7.0
```

Check first that nothing else (a distribution add-on, another installer) manages those objects.

### Upgrading a Rook 1.15 cluster to get group snapshots

Written from upstream release files for a cluster on Rook v1.15.7, Ceph v19.2.0, Kubernetes 1.36,
snapshot-controller v7.0.1 and v8.7.0 group CRDs (`v1`, `v1beta1`, `v1beta2`; `v1beta2` stored).
**Not rehearsed on any cluster.**

| csi-snapshotter | Group API it uses | Shipped by |
|---|---|---|
| v8.0 - v8.1 | `v1alpha1` | Rook 1.15 (v8.0.1) |
| v8.2 - v8.3 | `v1beta1` | Rook 1.16 - 1.18 |
| v8.4 - v8.5 | `v1beta2` | Rook 1.19 - 1.20 |
| v8.6+ | `v1` | Rook 1.21 |

Target: Rook **v1.21.5** (ceph-csi-operator v1.1.1, Ceph-CSI v3.18.2, csi-snapshotter v8.6.0;
Kubernetes 1.32-1.37; Ceph 19.2.0 or later), snapshot-controller **v8.7.0** and the v8.7.0 CRDs.
Overriding only the sidecar image on Rook 1.15 does not work: it passes
`--enable-volume-group-snapshots`, which v8.2 removed, so the sidecar would not start.

Limits that the upgrade does not remove:

- **RBD on Squid.** Ceph-CSI's development
  [support matrix](https://github.com/ceph/ceph-csi/blob/devel/README.md#support-matrix) requires
  Ceph **Tentacle (20.2)** for RBD group snapshots and Squid for CephFS; the v3.18.2 matrix has no RBD
  line. Treat RBD group snapshots on 19.2 as unsupported.
- Rook 1.15 - 1.19 do not list Kubernetes 1.36 as supported, so every intermediate hop runs outside
  the tested range.
- Rook does not support downgrade, and a single-OSD, size-1 cluster has no second copy of anything.
  Copy what matters off the cluster first. Every hop restarts the Ceph daemons, pausing all volume I/O.

Before each hop: `ceph -s` shows no error and all PGs `active+clean`, no job or VM snapshot is
running, and these are saved:

```bash
kubectl -n rook-ceph get cm rook-ceph-operator-config -o yaml > opconfig.before.yaml
kubectl -n rook-ceph get deploy,ds -o yaml > rook-workloads.before.yaml
kubectl get volumesnapshot,volumesnapshotcontent,volumesnapshotclass -A -o yaml > snapshots.before.yaml
```

1. **snapshot-controller** (independent of Rook; do it first). From the Atlas repo root:

   ```bash
   cd deploy/helm/atlas/files/snapshot
   kubectl apply --server-side --force-conflicts -f snapshot.storage.k8s.io_volumesnapshotclasses.yaml \
     -f snapshot.storage.k8s.io_volumesnapshotcontents.yaml -f snapshot.storage.k8s.io_volumesnapshots.yaml \
     -f rbac-snapshot-controller.yaml
   kubectl -n kube-system set image deployment/snapshot-controller \
     snapshot-controller=registry.k8s.io/sig-storage/snapshot-controller:v8.7.0
   kubectl -n kube-system rollout status deployment/snapshot-controller
   ```

   Verify: create a `VolumeSnapshot` of a test PVC, wait for `readyToUse=true`, delete it.
   Roll back: `kubectl -n kube-system rollout undo deployment/snapshot-controller` (leave the CRDs).

2. **Rook, one minor at a time:** v1.16.9, v1.17.9, v1.18.10, v1.19.6 (1.20 needs 1.19.5 or later),
   v1.20.11, v1.21.5. Read each release's upgrade guide first. In a checkout of that tag's
   `deploy/examples`:

   ```bash
   kubectl apply -f common.yaml -f crds.yaml                      # add -f csi-operator.yaml from 1.18
   kubectl -n rook-ceph set image deploy/rook-ceph-operator rook-ceph-operator=rook/ceph:<tag>
   ```

   **Never apply `operator.yaml`:** it replaces `rook-ceph-operator-config`. Keep
   `CSI_ENABLE_VOLUME_GROUP_SNAPSHOT: "false"` through 1.19 (Rook's default is `true`, and so is this
   lab ConfigMap's `last-applied` annotation). This lab sets `ROOK_USE_CSI_OPERATOR: "false"`, which
   1.18 onwards replaces: after reaching 1.18 set it to `"true"`, then confirm
   `kubectl -n rook-ceph get drivers.csi.ceph.io` lists both drivers and a test PVC binds and mounts
   before going on. Before 1.20, save `drivers.csi.ceph.io` and `operatorconfigs.csi.ceph.io`.

   Verify after each hop: every `rook_cluster` Deployment reports `rook-version=<tag>`, `ceph -s` is
   as before, a test PVC binds, and a test `VolumeSnapshot` becomes ready. Stop at the first failure.
   Roll back: not supported upstream. Setting the previous operator image can recover a hop that has
   not finished; otherwise fix forward.

3. **Turn group snapshots on**, CephFS only while Ceph is Squid. After 1.21.5, check that the
   `csi-snapshotter` image of both `*-ctrlplugin` Deployments is v8.6.0, then:

   ```bash
   kubectl -n rook-ceph patch drivers.csi.ceph.io rook-ceph.cephfs.csi.ceph.com --type merge \
     -p '{"spec":{"snapshotPolicy":"volumeGroupSnapshot"}}'
   ROOK_NAMESPACE=rook-ceph GROUP_SNAPSHOTS=auto sh deploy/helm/atlas/files/snapshot/snapshot-setup.sh
   ```

   Verify: an ordinary RBD and CephFS `VolumeSnapshot` still become ready, then a
   `VolumeGroupSnapshot` of two test CephFS PVCs with class `zyvor-cephfs-groupsnapclass` does.
   Roll back: delete the test group snapshot, patch `snapshotPolicy` back to `volumeSnapshot`, and
   check an ordinary snapshot again.

### API

| Route (under `/api/atlas/v1/kubernetes`) | Role | |
|---|---|---|
| `GET /volume-group-snapshot-classes` | operator | |
| `POST /volume-group-snapshots` `{ namespace, name, match_labels, class? }` | operator | 202; `class` defaults to `zyvor-rbd-groupsnapclass` |
| `GET /volume-group-snapshots?namespace=` | operator | a tenant must give a namespace |
| `GET /volume-group-snapshots/{namespace}/{name}` | operator | with the member `VolumeSnapshot`s and their PVCs |
| `DELETE /volume-group-snapshots/{namespace}/{name}` | admin | only ones Atlas created |

A tenant other than `global` needs the namespace in `ATLAS_TENANT_NAMESPACES`; platform namespaces
are refused for everyone. A create is refused when the selector matches no PVC, more than 64, or one
that is not Bound. For a CephFS selection pass `"class": "zyvor-cephfs-groupsnapclass"`; a group
holds volumes of one CSI driver.

### Schedules and console

| Route (under `/api/atlas/v1/kubernetes`) | Role | |
|---|---|---|
| `GET /volume-group-snapshot-schedules` | operator | a tenant sees its own |
| `POST /volume-group-snapshot-schedules` `{ namespace, name, match_labels, class?, interval_secs, keep? }` | operator | 201; checked like a create; `interval_secs` 60 or more, `name` up to 40 characters |
| `DELETE /volume-group-snapshot-schedules/{id}` | operator | its snapshots stay |

The protection-schedule worker (`ATLAS_SNAPSHOT_TICK_SECS`, leader only) enqueues a
`volume_group_snapshot.create` job per run; a run that fails shows on the Jobs page. Snapshots are
named `<name>-<time>-<id>` and labelled `zyvor.dev/schedule=<schedule id>`.

Retention (`keep`, 0 keeps all) deletes only snapshots carrying both that label and
`zyvor.dev/managed-by-atlas`: those older than the `keep` newest **ready** ones. While fewer than
`keep` are ready nothing is deleted, so snapshots that keep failing accumulate and need removing by
hand. Deleting a schedule ends its retention too.

The console page **Data protection → Volume group snapshots** lists, creates, shows members,
deletes (admin, typed name) and manages schedules, and says when the CRDs or a class are missing.

Restore a member like any VolumeSnapshot, with a PVC whose `dataSource` names it:

```yaml
dataSource: { apiGroup: snapshot.storage.k8s.io, kind: VolumeSnapshot, name: <members[].snapshot> }
```

Limits: Kubernetes is the only record, so group snapshots are not in `GET /snapshots`, are not
counted against Atlas quotas, and have no `atlasctl` command. No
application hooks run, so they are crash consistent. **Tested against a stand-in API server and a
stand-in `kubectl` only; not yet run against a real cluster or Ceph.**

## KubeVirt and other consumers

- Some KubeVirt releases need the `Snapshot` feature gate on the `KubeVirt` resource.
- `POST /volumes/{id}/snapshots` uses `zyvor-rbd-snapclass` when the request names no class. For a
  CephFS volume pass `"snapshot_class": "zyvor-cephfs-snapclass"`. Scheduled snapshots and the gRPC
  call always use the RBD class.
- Raw RBD images (`POST /rbd-images`, no PVC) are not snapshotted through `VolumeSnapshot`; use
  `POST /rbd-images/{pool}/{image}/snapshots`. The Go client has no method for that route yet.

## Air-gapped clusters and permissions

Mirror `docker.io/alpine/kubectl:1.33.4` and `registry.k8s.io/sig-storage/snapshot-controller:v8.7.0`
and set `snapshots.setup.image` / `controllerImage`. A failed Job fails the install; if your installer
may not create CRDs or cluster RBAC, have an administrator run the script and set
`snapshots.setup.enabled=false`. GitOps tools that render with `helm template` must support Helm
hooks.

Not yet run against a live cluster.

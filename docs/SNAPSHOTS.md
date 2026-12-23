<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Volume and VM snapshots

KubeVirt `VirtualMachineSnapshot`, Atlas snapshots and backups all rest on Kubernetes
`VolumeSnapshot`. Installing Atlas creates the missing pieces; no separate setup step.

| Piece | Provided by |
|---|---|
| VolumeSnapshot CRDs, snapshot-controller (`kube-system`) | Atlas, if missing |
| `zyvor-rbd-snapclass`, `zyvor-cephfs-snapclass` | Atlas, if missing and Rook's CSI driver is installed |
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

## KubeVirt and other consumers

- Some KubeVirt releases need the `Snapshot` feature gate on the `KubeVirt` resource.
- `POST /volumes/{id}/snapshots` uses `zyvor-rbd-snapclass` when the request names no class. For a
  CephFS volume pass `"snapshot_class": "zyvor-cephfs-snapclass"`. Scheduled snapshots and the gRPC
  call always use the RBD class.
- Raw RBD images (`POST /rbd-images`, no PVC) are not snapshotted through `VolumeSnapshot`; use
  `POST /rbd-images/{pool}/{image}/snapshots`. The Go client has no method for that route yet.

## Air-gapped clusters and permissions

Mirror `docker.io/alpine/kubectl:1.33.4` and `registry.k8s.io/sig-storage/snapshot-controller:v8.2.0`
and set `snapshots.setup.image` / `controllerImage`. A failed Job fails the install; if your installer
may not create CRDs or cluster RBAC, have an administrator run the script and set
`snapshots.setup.enabled=false`. GitOps tools that render with `helm template` must support Helm
hooks.

Not yet run against a live cluster.

<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Changed block tracking

For incremental backups of Ceph RBD volumes: which byte ranges differ between two snapshots.

**Status:** unit and integration tested over the fake Ceph driver. The real driver's `rbd diff` /
`rbd info` calls have **not** been run against a Ceph cluster.

## Atlas API

```
GET /api/atlas/v1/volumes/{id}/changed-blocks?from=<snap>&to=<snap>
```

Admin only, read-only. No volume data is read or returned.

| Parameter | Meaning |
|---|---|
| `to` | RBD snapshot name (required). |
| `from` | Older RBD snapshot of the same image. Without it, the extents allocated at `to` (for the first, full copy). |
| `start_offset` | Where to continue: the previous page's `next_offset`. |
| `max_results` | Extents per page, default 4096, at most 65536. |
| `whole_object` | `true` reports whole RBD objects: a coarser superset, much faster when the image has `fast-diff`. |

```json
{ "volume_id": "vol_...", "from": "a", "to": "b", "volume_size_bytes": 10737418240,
  "extents": [{ "offset": 8388608, "length": 4096, "zeroed": false }], "next_offset": null }
```

Copy `extents` with `zeroed: false` from the `to` snapshot; zero the `zeroed: true` ones in the copy.

Limits:

- Both snapshots must be RBD snapshots **of the volume's own image**
  (`GET /rbd-images/{pool}/{image}/snapshots` lists them). A Kubernetes `VolumeSnapshot` taken by
  Ceph-CSI is a separate image underneath, so its name does not work here; use the Kubernetes API
  below for those.
- `rbd diff` cannot start at an offset, so each page lists the whole difference again. Use a large
  `max_results`. One listing is limited to 120 seconds.
- Atlas's own `data` backups are still **full** `rbd export-diff` streams. This API does not change
  what a backup uploads or how it is restored.

## Kubernetes `VolumeSnapshot`s: use Ceph-CSI

Kubernetes has its own API for this, the CSI SnapshotMetadata service
([KEP-3314](https://github.com/kubernetes/enhancements/tree/master/keps/sig-storage/3314-csi-changed-block-tracking),
`cbt.storage.k8s.io/v1beta1`,
[beta](https://kubernetes.io/blog/2026/09/14/csi-changed-block-tracking-beta/), block volumes only).
Ceph-CSI implements it for RBD (not CephFS), so Atlas does not proxy or reimplement it: a backup
tool calls the Ceph-CSI sidecar directly. Checked against upstream sources on 2026-12-24, not
tried on a cluster:

- Ceph-CSI 3.15 or later
  ([RBD deploy notes](https://github.com/ceph/ceph-csi/blob/devel/docs/rbd/deploy.md#changed-block-tracking-cbt)).
- librbd with `rbd_diff_iterate3`: present in 18.2.7, 19.2.3 and 20.2.0; absent in 18.2.4 and
  19.2.2. Ceph-CSI answers `UNIMPLEMENTED` without it.
- It is not enabled by default. With ceph-csi-operator (what recent Rook uses) an admin installs the
  `SnapshotMetadataService` CRD, a Service, a TLS secret mounted as `tls-key` on the RBD `Driver`,
  and the CR; see the
  [operator guide](https://github.com/ceph/ceph-csi-operator/blob/main/docs/features/rbd-snapshot-metadata.md),
  which marks the feature for testing and evaluation only. Atlas installs none of this.

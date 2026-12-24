<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Snapshot support files

`snapshot-setup.sh` is Atlas's own; see `docs/SNAPSHOTS.md`.

The `*.yaml` files and `LICENSE` here are **third-party, unmodified** copies from
[kubernetes-csi/external-snapshotter](https://github.com/kubernetes-csi/external-snapshotter)
tag `v8.7.0`, licensed under the Apache License 2.0 (`LICENSE`; upstream has no `NOTICE` file):

- `client/config/crd/snapshot.storage.k8s.io_volumesnapshot{classes,contents,s}.yaml`
- `client/config/crd/groupsnapshot.storage.k8s.io_volumegroupsnapshot{classes,contents,s}.yaml`
- `deploy/kubernetes/snapshot-controller/{rbac,setup}-snapshot-controller.yaml`

The upstream deployment manifest at that tag names the `v8.6.0` image; `snapshot-setup.sh` sets
`registry.k8s.io/sig-storage/snapshot-controller:v8.7.0` when it creates it. When bumping the
version, replace the files verbatim and update the tag here and in the script.
`deploy/helm/atlas-native/files/snapshot` is a symlink to this directory.

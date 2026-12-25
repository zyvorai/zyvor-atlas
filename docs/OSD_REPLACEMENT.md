<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Replacing a failed disk (OSD)

A staged, resumable flow for a **host-based** Rook cluster, following Rook's
[OSD management](https://github.com/rook/rook/blob/release-1.20/Documentation/Storage-Configuration/Advanced/ceph-osd-mgmt.md)
guide (Remove an OSD, then Replace an OSD). Admin only. Console: **Infrastructure > Replace a disk**.

## Steps

| Step | Who acts | Allowed only when | Type |
|---|---|---|---|
| start | Atlas records it; nothing changes | no other replacement is running | `replace osd.N on HOST` |
| `mark_out` | Atlas runs `ceph osd out` | `ok-to-stop` | `out osd.N` |
| `drain` | wait | `safe-to-destroy` | |
| `stop_daemons` | you stop the operator and the OSD deployment | `safe-to-destroy` and the OSD is down | `stopped osd.N` |
| `purge` | Atlas runs `ceph osd purge` | `safe-to-destroy` and the OSD is down | `purge osd.N` |
| `swap_disk` | you delete the deployment, swap the disk, start the operator | | `swapped osd.N` |
| `verify` | wait | a new OSD on that host is up and in | |

Ceph is asked again at the moment a step runs. If it cannot answer, the step is refused. Steps that
touch the OSD are also refused when its host or data device no longer match what was started.
The state is stored in the database, so the flow resumes after a restart. Every start, step,
refusal and abort is written to the audit log (`ceph.osd.replace.*`).

## CLI

```bash
atlasctl osd-replace-plan 3
atlasctl osd-replace-start 3 --confirm "replace osd.3 on node02"
atlasctl osd-replace-show ID
atlasctl osd-replace-advance ID --step mark_out --confirm "out osd.3"
atlasctl osd-replace-abort ID --confirm "abort osd.3"
```

## API

`GET /api/atlas/v1/osd-replacements/plan?osd_id=N`, `GET|POST /osd-replacements`,
`GET /osd-replacements/{id}`, `POST /osd-replacements/{id}/advance` `{step, confirm}`,
`POST /osd-replacements/{id}/abort` `{confirm}`.

## Limits

- Atlas never wipes a device, scales a deployment, deletes a deployment or edits the CephCluster.
- PVC-based clusters (`storageClassDeviceSets`) and several OSDs on one data device are refused.
  The PVC check needs a Kubernetes connection.
- Atlas cannot check that the operator is stopped; you confirm it.
- Abort undoes nothing; its answer says what is left to do by hand.
- Rook's in-place `osd.rook.io/replace` annotation is not in a released guide yet and is not used.
- Tested against the fake Ceph driver only; not yet run on a real failed disk.

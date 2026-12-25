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
| `mark_out` | Atlas runs `ceph osd out` | `ok-to-stop`; if the OSD is still in, no full, nearfull, backfillfull or `PG_AVAILABILITY` health check | `out osd.N` |
| `drain` | wait | `safe-to-destroy` | |
| `stop_daemons` | you stop the operator and the OSD deployment | `safe-to-destroy` and the OSD is down | `stopped osd.N` |
| `purge` | Atlas runs `ceph osd purge` | `safe-to-destroy` and the OSD is down | `purge osd.N` |
| `swap_disk` | you delete the deployment, swap the disk, start the operator | | `swapped osd.N` |
| `verify` | wait | a new OSD on that host is up and in | |

Ceph is asked again at the moment a step runs. If it cannot answer, or does not within 60 seconds,
the step is refused. The stop commands are withheld once Ceph stops reporting the OSD safe to
destroy. Steps that
touch the OSD are also refused when its host or data device no longer match what was started.
The state is stored in the database, so the flow resumes after a restart. Every start, step,
refusal and abort is written to the audit log (`ceph.osd.replace.*`); `mark_out` and `purge` are
also logged as `started` before the command is sent. Before a first run, follow the
[first-run runbook](#first-run-on-a-disposable-cluster).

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
  With a real Ceph driver, starting needs a Kubernetes connection and the CephCluster.
- Atlas does not compute whether the remaining OSDs have room for the data; it only refuses when
  Ceph already reports them filling up.
- With more than one gateway replica, do not abort while a step is running on another: the abort
  cannot stop a command already sent.
- Atlas cannot check that the operator is stopped; you confirm it.
- Abort undoes nothing; its answer says what is left to do by hand.
- Rook's in-place `osd.rook.io/replace` annotation is not in a released guide yet and is not used.
- Tested against the fake Ceph driver only; not yet run on a real failed disk.

## First run on a disposable cluster

Use a cluster you can rebuild, with at least 4 OSD hosts (or 3 hosts with 2 OSDs each), replica 3
pools and only throwaway data. With 3 hosts and one OSD each, the data has nowhere to go and
`safe-to-destroy` never turns true.

1. Check the gateway can run, with its own keyring: `ceph status`, `ceph osd tree`,
   `ceph osd metadata`, `ceph device ls`, each with `--format json`, and `ceph osd ok-to-stop N`,
   `ceph osd safe-to-destroy N`.
2. Require `HEALTH_OK` and all PGs `active+clean`. Write test data and record checksums.
3. Pick the OSD. Note its serial on the host (`lsblk -o NAME,SERIAL,WWN`) and compare it with the
   device id and name that `osd-replace-plan N` prints. Stop if they disagree.
4. Fail the disk (detach the virtual disk) or, for a dry run, leave it healthy.
5. `start`, then `mark_out`. Watch `ceph status` until recovery ends.
6. `drain`. Before running the printed `kubectl` commands, run `ceph osd safe-to-destroy N` yourself.
7. Restart the gateway here, and again after `purge`, and check the flow resumes on the same step.
8. `purge`, then confirm with `ceph osd tree` that only `osd.N` is gone.
9. Swap the disk. Check the new device by serial before wiping anything.
10. `verify`. Then wait for `active+clean`, compare the checksums, and check the operator has
    1 replica.

Also try the refusals: a second replacement, `mark_out` while another host's OSD is stopped, and
`purge` with the OSD deployment still running.

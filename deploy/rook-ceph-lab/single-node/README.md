<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Single-node Rook Ceph overlay

The top-level `deploy/rook-ceph-lab/` manifests assume a 3-node cluster (replica size 3, host
failure domain). This overlay makes Rook Ceph run on **one node** (k3s dev box): replica size 1,
`failureDomain: osd`, single MDS/mon. Use it for the lab on `212.8.248.187`, not for production.

**Preferred:** from `deploy/rook-ceph-lab/`:

```sh
./up.sh --single-node                 # greenfield
./up.sh --single-node --cluster-only  # Rook operator already installed (hypercluster Helm)
```

That path pins **Ceph Squid `v19.2.3`** (required by Rook ≥1.20), installs the
**`ceph-csi-drivers`** Helm chart with rook-prefixed driver names, and applies the overlay below.

## Manual apply (only if you need to step through)

1. Edit `cluster.yaml`: set `spec.storage.nodes[].name` to your k8s node name (`kubectl get nodes`)
   and the device (e.g. `sdb`). Image must stay Squid — Reef fails Rook 1.20 version check.
2. Apply:

```sh
cd deploy/rook-ceph-lab/single-node
kubectl apply -f cluster.yaml        # CephCluster: 1 mon, device pin
# wait for PHASE=Ready, then ensure CSI drivers exist (see parent up.sh / docs/DEPLOYMENT.md)
kubectl apply -f blockpool-sc.yaml   # RBD pool (size 1) + zyvor-rbd-prod StorageClass (RWO block)
kubectl apply -f cephfs-sc.yaml      # CephFS (size 1) + zyvor-cephfs-shared StorageClass (RWX file)
kubectl apply -f rgw.yaml            # CephObjectStore + zyvor-rgw-bucket StorageClass (S3/OBC)
```

Wait for each to settle:

```sh
kubectl -n rook-ceph get cephcluster            # PHASE Ready; HEALTH_WARN expected on 1 OSD
kubectl -n rook-ceph get driver                 # rook-ceph.rbd… + rook-ceph.cephfs…
kubectl -n rook-ceph get cephfilesystem zyvorfs # PHASE Ready
kubectl -n rook-ceph get cephobjectstore        # PHASE Ready (RGW pod)
kubectl get sc                                  # zyvor-rbd-prod, zyvor-cephfs-shared, zyvor-rgw-bucket
```

## State backup and bucket backups

For a cluster that has the pools and filesystem but no object store, so the gateway logs
`state backup failed ... Connection refused` and `there is no object store`.

**This is not disaster recovery.** With one OSD and size 1, the backups sit on the same disk as the
volumes and the gateway database. It proves the backup path only; for real protection point
`ATLAS_STATE_BACKUP_ENDPOINT` and a backup target at S3 storage on another machine.

Cost: one RGW pod (requests 250m CPU and 256Mi, limit 1Gi); 7 metadata pools of 8 PGs and one data
pool of 32, so 88 more PGs on the OSD (keep the total under `mon_max_pg_per_osd`, 250); disk only for
what is stored. `rgw.yaml` also opens NodePort **30800**, plain HTTP, on every node address: firewall
it on a host with a public IP.

```sh
kubectl apply -f rgw.yaml                        # from this directory
kubectl -n rook-ceph wait cephobjectstore/zyvor-rgw --for=jsonpath='{.status.phase}'=Ready --timeout=10m
kubectl apply -f rgw-state-backup-user.yaml
kubectl -n rook-ceph wait cephobjectstoreuser/atlas-state-backup --for=jsonpath='{.status.phase}'=Ready --timeout=5m

# Copy the keys into the gateway's Secret without printing them.
S=rook-ceph-object-user-zyvor-rgw-atlas-state-backup
AK="$(kubectl -n rook-ceph get secret "$S" -o jsonpath='{.data.AccessKey}')"
SK="$(kubectl -n rook-ceph get secret "$S" -o jsonpath='{.data.SecretKey}')"
printf '{"data":{"state-backup-access-key":"%s","state-backup-secret-key":"%s"}}' "$AK" "$SK" |
  kubectl -n rook-ceph patch secret atlas-gateway-auth --type merge --patch-file /dev/stdin
unset AK SK
kubectl -n rook-ceph rollout restart deploy/atlas-gateway-ceph   # short API outage
kubectl -n rook-ceph rollout status deploy/atlas-gateway-ceph
```

Verify:

```sh
kubectl -n rook-ceph get cephobjectstore,cephobjectstoreuser
kubectl -n rook-ceph get pods -l app=rook-ceph-rgw
kubectl -n rook-ceph exec deploy/rook-ceph-tools -- ceph -s
kubectl -n rook-ceph logs deploy/atlas-gateway-ceph | grep -i 'state backup'   # no new failure
kubectl -n rook-ceph exec deploy/rook-ceph-tools -- radosgw-admin bucket stats --bucket=atlas-self-state
```

The `state_backup` alert resolves after the first successful run.

For volume backups, create the bucket through Atlas rather than with a hand-written
ObjectBucketClaim, so that it is in the inventory: `POST /api/atlas/v1/buckets`
`{"name":"atlas-backups","max_size":"50G"}` (it claims from `zyvor-rgw-bucket`), check
`kubectl -n rook-ceph get obc atlas-backups` shows `Bound`, then `POST /api/atlas/v1/backup-jobs`
`{"volume_id":"<test volume>","bucket_id":"<bucket id>","mode":"data"}` and restore it to a new
volume before trusting it.

Removal (**deletes every bucket and backup**): delete the backups and buckets in Atlas, then

```sh
kubectl get obc -A                               # must list none from zyvor-rgw-bucket
kubectl delete -f rgw-state-backup-user.yaml
kubectl delete -f rgw.yaml                       # pools go too: preservePoolsOnDelete is false
kubectl -n rook-ceph patch secret atlas-gateway-auth --type json -p \
  '[{"op":"remove","path":"/data/state-backup-access-key"},{"op":"remove","path":"/data/state-backup-secret-key"}]'
```

The state backup then fails again as before; set `ATLAS_STATE_BACKUP_SECS=0` to turn it off.

## StorageClasses this overlay creates

| StorageClass          | Backend | Access | Used by Atlas policy |
|-----------------------|---------|--------|----------------------|
| `zyvor-rbd-prod`      | RBD     | RWO    | `production`, `database`, `development`, `ai` |
| `zyvor-cephfs-shared` | CephFS  | RWX    | `shared` (ISO libraries, templates, multi-writer product data) |
| `zyvor-rgw-bucket`    | RGW     | S3     | buckets / backups (ObjectBucketClaim) |

`POST /volumes {"policy":"shared", ...}` provisions a **ReadWriteMany** CephFS volume that multiple
pods can mount at once (verified: two pods writing the same volume concurrently). RBD volumes are
RWO — a single writer.

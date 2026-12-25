<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Multi-node qualification runbook

How to check a three-replica Atlas install on your own cluster.

**Status: written, not executed.** Neither this runbook nor `scripts/qualify-multinode.sh` has been
run against a multi-node cluster, an HA Postgres or a real identity provider. Expect to correct both
on first use. Completing it is evidence about one cluster; it does not make Atlas
production-supported ([STATUS.md](STATUS.md)).

Run it on a cluster you may disrupt, not one already serving users.

## Before you start

| Need | Detail |
|---|---|
| Cluster | At least three schedulable nodes in separate failure domains, and Rook Ceph. |
| Postgres | HA, with a tested failover and backups. Allow `max_connections` for 10 per replica plus one surge pod. |
| Network | TLS to Postgres with `sslmode=verify-full` in the database URL (and `database.caSecretName` for a private CA), see [HA.md](HA.md#postgres-tls). It has not been verified against a real server: record that yours connects. |
| Identity provider | An https issuer, a client whose redirect URI is `https://<host>/api/atlas/v1/auth/oidc/callback`, a `groups` claim, and groups for admins and operators. |
| Image | A release that contains the production checks. Older images ignore `ATLAS_DEPLOYMENT_PROFILE`, and the script fails them. |

Record the Atlas version, Kubernetes, Ceph and Postgres versions, the IdP product and node types
with every result.

## Install

1. Create the Secrets listed at the top of
   [`values-production.yaml`](../deploy/helm/atlas/values-production.yaml). Use a random JWT secret
   (`openssl rand -base64 48`) and a random database password.
2. Write `my-site.yaml` with `oidc.issuerUrl`, `oidc.clientId` and `oidc.redirectUrl`, and your
   ingress or Gateway settings (with sticky sessions if the image predates shared SSO login state).
3. Install:

   ```bash
   helm install atlas ./deploy/helm/atlas -n rook-ceph \
     -f deploy/helm/atlas/values-release.yaml \
     -f deploy/helm/atlas/values-production.yaml \
     -f my-site.yaml
   ```

## Scripted checks

```bash
export ATLAS_TOKEN=...   # platform operator token
scripts/qualify-multinode.sh
scripts/qualify-multinode.sh --disrupt   # deletes gateway pods one at a time
```

It checks ready nodes, replica count and spread, the disruption budget, absence of a SQLite volume,
`/readyz` and `doctor` on every replica, and that every replica accepts the same token. With
`--disrupt` it polls one surviving pod while another is deleted; it does not measure what clients
see through the Service or ingress, so do step 1 below as well. It exits non-zero on any failure and
prints what it skipped.

`doctor` warnings are not failures, but explain each one in your record. `production_database`
warns unless the database URL has `sslmode=verify-ca` or `verify-full`.

## Manual checks

| # | Do | Pass when |
|---|---|---|
| 1 | Poll `https://<host>/readyz` once a second from outside the cluster, then `kubectl drain` one gateway node (`--ignore-daemonsets --delete-emptydir-data`), then uncordon. | The drain completes, the pod is rescheduled after uncordon, and you have recorded the failed requests. |
| 2 | Power off a node running a gateway pod. | The other replicas keep serving; record how long requests failed. With three nodes and required anti-affinity the third pod stays Pending until the node returns. |
| 3 | Sign in with SSO twenty times as an admin, an operator and a user in neither group. | Every attempt succeeds with the expected role. A sporadic "unknown or expired login attempt" means replicas are not sharing login state (an image older than migration 0052 needs sticky sessions) or their clocks differ. |
| 4 | Create a volume, snapshot it, then delete the pod running the job while it is `running`. | The job ends in a definite state (an interrupted job is reported `failed`, see [HA.md](HA.md)); no duplicate volume or snapshot exists. |
| 5 | With a snapshot schedule due every few minutes, delete gateway pods for half an hour. | Each due run happened once. |
| 6 | Trigger a Postgres failover while creating volumes. | The gateways recover without a restart; record failed requests and check every job. |
| 7 | Revoke a token, then call each replica with it. | All refuse it. |
| 8 | `helm upgrade` to the next release while polling, then follow [Rolling back the gateway](DAY2.md#rolling-back-the-gateway). | No unexplained failed requests; rollback restores service from the database backup. |
| 9 | Restore the Postgres backup into a fresh database and point a staging gateway at it. | Inventory, users and audit rows are present. |

## Not covered

Load and soak tests (`scripts/loadtest/`), Ceph failure handling, cross-cluster DR
([DR.md](DR.md)), network partitions, certificate and secret rotation.

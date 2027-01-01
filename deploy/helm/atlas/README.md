<!-- Copyright (c) 2027 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Atlas Helm chart

Packages what `deploy/k8s/atlas-gateway.yaml` (fake/k8s driver) and
`deploy/k8s/atlas-gateway-ceph.yaml` (real Ceph driver) apply by hand into one versioned,
upgradeable chart. See `docs/DEPLOYMENT.md` for the full deployment picture (this chart replaces
the "apply these YAML files directly" step, not the Rook/Ceph prerequisites).

## Quickstart (fake driver, no Ceph needed)

The default image is a locally built `localhost/atlas-gateway:dev` (`scripts/deploy-remote.sh` builds it).
To use a published release image instead, add `--set image.repository=ghcr.io/zyvorai/atlas --set image.tag=0.13.7`
(amd64 only; `values-release.yaml` still pins 0.5.0). Full steps: [README](../../../docs/INSTALL.md#kubernetes-helm).

```bash
helm install atlas ./deploy/helm/atlas \
  --create-namespace \
  --set auth.createSecret=true
```

This generates a random JWT secret and admin password in a Secret the chart creates — fine for a
local/lab install, but read `values.yaml`'s `auth.createSecret` comment before doing this for
anything beyond that: the generated values land in `helm get values` and Helm's release history.
For a real deployment, create the `atlas-gateway-auth` Secret yourself first (see
`deploy/k8s/atlas-auth-secret.example.yaml` or `deploy/vault-lab/` for an externally-managed
alternative) and leave `auth.createSecret` at its default `false`.

## Real Ceph deployment

```bash
helm install atlas-ceph ./deploy/helm/atlas \
  --set ceph.enabled=true \
  --set image.repository=localhost/atlas-gateway \
  --set image.tag=ceph \
  --set service.grpc.enabled=true
```

Expects to run in `ceph.rookNamespace` (default `rook-ceph`) with Rook's mon endpoints ConfigMap
and admin keyring Secret already present — this chart doesn't stand up Ceph itself, see
`deploy/rook-ceph-lab/`.

## Volume and VM snapshots

Installing the chart creates whatever is missing for Kubernetes `VolumeSnapshot` (and so KubeVirt
`VirtualMachineSnapshot`): CRDs, snapshot-controller and the Ceph RBD / CephFS classes. It needs an
installer allowed to create CRDs and cluster RBAC. See [SNAPSHOTS.md](../../../docs/SNAPSHOTS.md).

## Object storage: Ceph RGW (default), or bring your own S3

New buckets default to Ceph RGW (`ceph.enabled=true`, above) via Rook `ObjectBucketClaim`. Atlas is
not a first-party object-storage product — the generic `atlas-driver-rgw::S3Target` client works
against any S3-compatible endpoint (MinIO, Garage, AWS, ...) by pointing a
backend's `connection_ref` at a Secret holding its access/secret key; nothing to install through
this chart. If that endpoint's TLS certificate isn't from a CA already in the system trust store
(a private CA, or a self-signed cert), set `s3.caSecretName` to a `kubernetes.io/tls` Secret whose
`tls.crt` the gateway should additionally trust.

## Raw-disk formatting from the console (`disks.enabled`)

`disks.enabled=true` makes the Disks page able to wipe and format raw disks (ZFS pool create/destroy):
the gateway pod runs **privileged** with hostPath mounts of the node's `/dev`, `/run/udev` and
`/proc/1/mountinfo`, the ZFS backend is forced on in `real` mode with `ATLAS_ZFS_HOST=$(NODE_IP)`, and
`ATLAS_HOST_MOUNTINFO_PATH` is set (see `docs/DISKS.md` for why each is needed). ZFS is node-local:
pin the pod with `nodeSelector`, keep `replicaCount: 1` (the template fails otherwise), and run one
disk-enabled gateway per node. The default image has `zfsutils-linux`; `Dockerfile.ceph` now does too.
The Ceph-OSD path additionally needs Rook with `ROOK_ENABLE_DISCOVERY_DAEMON`.

## NVIDIA NIM for "Ask your data" (`nim.enabled`)

Off by default. Runs an NVIDIA NIM on a GPU node and points the gateway at it over HTTPS. You supply the
image and model (review their licences), and existing Secrets for TLS, the NGC key and the image pull. It has
not been run on a GPU or against a real NIM. Steps:
[AI_ADVISOR.md](../../../docs/AI_ADVISOR.md#nvidia-nim-in-the-cluster-helm).

## Lab side-by-side install

`scripts/helm-lab-remote.sh <host> <user> --set auth.createSecret=true` installs the chart as release
`atlas-helm` in namespace `atlas-helm` from `values-lab.yaml` (own PVC, console NodePort 30520,
image `localhost/atlas-gateway:dev` already imported by `deploy-remote.sh`) next
to the raw-manifest gateway. `namespace.create: false` is used there because `--create-namespace`
already creates the namespace. Cluster-scoped RBAC names include the release namespace, so two
installs (or the raw manifest's `atlas-gateway-readonly`) do not collide.

## Published images

The lab quickstart above keeps `localhost/atlas-gateway:dev`. Published releases are
`ghcr.io/zyvorai/atlas` (fake/k8s image) and `ghcr.io/zyvorai/atlas-ceph` (real Ceph image).
`values-release.yaml` still pins `0.5.0`, so name the version you want; `0.13.7` is the newest
published tag (amd64 only). Upgrading from 0.13.4 or earlier brings the breaking changes listed under 0.13.5 in the
[changelog](../../../CHANGELOG.md). Pin an immutable version tag; do not deploy `:latest`.

```bash
helm install atlas ./deploy/helm/atlas \
  -f ./deploy/helm/atlas/values-release.yaml --set image.tag=0.13.7 \
  --create-namespace \
  --set auth.createSecret=true

helm install atlas-ceph ./deploy/helm/atlas \
  -f ./deploy/helm/atlas/values-release.yaml --set image.tag=0.13.7 \
  --set ceph.enabled=true \
  --set image.repository=ghcr.io/zyvorai/atlas-ceph \
  --set service.grpc.enabled=true
```

## Authentication

The chart always turns authentication on; `authRequired=false` fails to render. The auth Secret
(`auth.existingSecret`, or `<deployment name>-auth` with `auth.createSecret=true`) needs the keys
`jwt-secret` and `admin-password`; there is no built-in password. The chart has no value for
`ATLAS_JWT_SECRET_PREVIOUS`, so changing `jwt-secret` ends every issued token. Rotating it:
[CONFIGURATION.md](../../../docs/CONFIGURATION.md#upgrading-from-0134-or-earlier).

## What's parameterized

See `values.yaml` for the full set — image, replicas/resources, database backend, service
type/ports, ingress or Gateway API, PVC size/class, tenant namespaces (`tenantNamespaces`,
`tenantEndpointDeny`), the atlas-native backend (`native.*`), raw disks (`disks.enabled`), OIDC/SSO, self-state backup, native alerting sinks
(webhook/PagerDuty/Slack/Opsgenie — `docs/ALERTING.md`), the secrets backend (env vars or Vault —
`docs/SECRETS.md`), OpenTelemetry tracing (`docs/TRACING.md`), and the NFS/ZFS demo backends.

## Multi-replica (Postgres-backed) deployment

By default (`database.kind: sqlite`) Atlas is single-replica: the DB lives on a `ReadWriteOnce`
PVC only one pod can mount, so `templates/deployment.yaml` uses a `Recreate` rollout regardless of
`replicaCount`. The query layer itself is backend-agnostic (`sqlx::AnyPool` — see `docs/HA.md`),
so switching is a values change, not a code change:

```bash
helm install atlas ./deploy/helm/atlas \
  --set database.kind=postgres \
  --set database.existingSecret=atlas-postgres-auth \
  --set replicaCount=3
```

`database.existingSecret` must hold the full `postgres://user:pass@host:port/db` connection string
under `database.secretKey` (default `database-url`); add `?sslmode=verify-full` for verified TLS, and set
`database.caSecretName` (key `ca.crt`) for a private CA (`docs/HA.md`). This chart does not stand up Postgres
itself; point it at a real managed/HA instance (RDS, CloudNativePG, Patroni-managed) or
`deploy/postgres-lab/` for a throwaway lab one. With `database.kind: postgres` the PVC is not
rendered at all and the rollout strategy becomes `RollingUpdate`.

`rateLimitRpm` is cluster-wide-aware when `database.kind: postgres` and `replicaCount > 1`: each
pod's rate limiter stays fast and in-process for the actual allow/deny decision, but a background
task periodically syncs counts through the database so replicas converge on one shared budget
(eventually consistent within `ATLAS_RATE_LIMIT_SYNC_SECS`, default `2`s — see `docs/HA.md`). Not a
separate chart value; it rides `database.kind` automatically.

### Production profile

[`values-production.yaml`](values-production.yaml) layers over `values-release.yaml`: three replicas,
external Postgres, OIDC, required anti-affinity, a PodDisruptionBudget and client affinity. It
refuses to render without your OIDC settings, an external auth Secret and a pinned image tag. It has
not been run on a real multi-node cluster; see [QUALIFICATION.md](../../../docs/QUALIFICATION.md).

## Upgrading and rolling back

Before upgrading from 0.13.4 or earlier, read
[Deployment: upgrading](../../../docs/DEPLOYMENT.md#upgrading-from-0134-or-earlier).
Back up the database before `helm upgrade`. `helm rollback` alone does not work after an upgrade
that added a database migration: the old gateway refuses the newer database and crash-loops. See
[Rolling back the gateway](../../../docs/DAY2.md#rolling-back-the-gateway).

## Verifying a render before installing

```bash
helm lint ./deploy/helm/atlas
helm template atlas ./deploy/helm/atlas --set ceph.enabled=true | kubectl apply --dry-run=client -f -
```

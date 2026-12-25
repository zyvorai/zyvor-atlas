<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Application recovery plans and restore drills

`tools/atlas_recovery` is an operator-run, Python 3.10+ tool using Atlas's existing
REST API. It needs no Python packages, server migration, privileges on the gateway,
or additional network listener. It restores snapshots into **new** volumes, verifies
them, and cleans them up. It never rolls back or deletes a source volume.

## Quickstart

From the repository root:

```bash
export PYTHONPATH="$PWD/tools"
# Supply an operator token through ATLAS_TOKEN in your process environment.
python3 -m atlas_recovery validate --plan examples/recovery/native-block.json
python3 -m atlas_recovery preflight --plan /etc/atlas-recovery/plan.json \
  --base-url https://atlas.example.com/api/atlas/v1
python3 -m atlas_recovery drill --plan /etc/atlas-recovery/plan.json \
  --base-url https://atlas.example.com/api/atlas/v1 \
  --report-dir /var/lib/atlas-recovery/reports
```

Replace the example resource IDs and checksum with your actual resources. The
Native example checks the 20-byte `atlas-recovery-proof` marker at offset zero;
it is illustrative, not a digest for arbitrary user data. Write it only to a
throwaway test volume. Checks hash restored bytes against a **pre-established**
expected SHA-256 value, never against a changing production volume.

Remote gateways require HTTPS with normal CA and hostname verification. Use
`--ca-file /path/to/ca.pem` for a private CA. HTTP is accepted only on literal
loopback addresses or localhost. Redirects are refused. The token is neither
printed nor included in reports or hook subprocess environments.

Exit codes: `0` verified success, `1` failed drill/capture or missed objective,
`2` input, transport or preflight error. An input/preflight error may happen
before any report is created. Monitoring should check the process exit code.

## Plan contract

See `examples/recovery/application.json` for a database followed by an API.

- `version`: `1`.
- `name`: lowercase identifier, at most 30 characters.
- `tenant_id`: the tenant owning every source volume and snapshot.
- `target_namespace`: a DNS label beginning with `atlas-drill-`, distinct from
  every source namespace. Provision this namespace before a Ceph/PVC drill.
- `rpo_seconds`: maximum age of the oldest selected snapshot, default 3600.
- `rto_seconds`: maximum elapsed clone/start/verification time, default 600.
  It excludes cleanup and read-only preflight. This is a drill recovery duration,
  not a promise about recovery from a site-wide outage.
- `capture_timeout_seconds`: capture budget, default 120, maximum 600. The runner
  checks the remaining budget between hooks/requests and limits each snapshot
  request/job wait to the remaining budget. Resume hooks always run separately.
- `components`: 1–64 components, unique IDs, optional `depends_on`, 1–16 volumes
  per component. Unknown dependencies, cycles and reused source volumes fail
  validation. Restoration and start follow dependency order; stop is reversed.
- Each volume supplies `volume_id` and `snapshot_id`. Use `"latest"` to choose
  the newest ready snapshot for that exact volume and tenant at preflight.
  The selection is pinned for the run; resolved IDs are recorded in the report.
- Every volume must have one or more `checks`, or its component must have a
  `verify_hook`. An inventory-only check can never pass a drill.

Checksum ranges contain `offset`, `length` (1 byte–4 MiB), and lowercase `sha256`.
They currently work only for Native **block** volumes through Atlas's raw data
API. Reports identify the exact ranges tested; a sampled digest is not a full
volume scrub. Use application verification hooks for Ceph/PVCs and Native
filesystems. Backend capability preflight currently permits Ceph and Native;
read-only Longhorn/NFS/ZFS/WEKA integrations are refused.

Snapshots are validated against the tenant-filtered volume inventory and snapshot
catalog. Missing, unready, foreign, undated, or implausibly future-dated snapshots
fail before restoring. SQLite timestamps without offsets are interpreted as UTC.
An RPO violation creates a failed report without making mutations. RTO violations
also fail the drill even if restored data was otherwise valid.

## Application hooks

Hook commands are installed by the operator and referenced by name in plans.
`examples/recovery/hooks.json` shows the registry; these executable paths are
**placeholders to replace**, not built-in database implementations.

Each registry entry contains an `argv` array with an absolute executable path,
allowed `phases`, and `timeout_seconds` (default 30, maximum 600). There is no
shell expansion, interpolation, or command text from the plan. Keep the registry
and executables operator-owned and unwritable by untrusted plan authors.

The runner sends one JSON object on stdin: `phase`, `run_id`, `tenant_id`,
`namespace`, `component_id`, source IDs, and this component's restored resource
records (IDs, names, snapshot IDs, job IDs). Hooks return zero only on success.
Output is discarded to prevent credentials appearing in reports. The environment
contains only PATH/locale/platform basics and `ATLAS_RECOVERY_PHASE`. Hooks needing
Kubernetes or application credentials should load dedicated files explicitly.

Implementations must use the supplied **clone** IDs and target namespace for
start/verify/stop, and validate the actual application state (for example, database
recovery completed plus a known query). `start_hook` requires a paired `stop_hook`.
A partially failed start still invokes stop. If any stop fails, clones are retained
and the drill fails, rather than deleting volumes still used by a workload.

Namespace naming and separate clones do not establish network isolation. Before
using application hooks, provision deny-by-default ingress/egress policies and
restricted service accounts, and avoid production Service names, credentials,
external side effects and source-volume mounts. Native volumes do not live in a
Kubernetes namespace: the hook must attach their distinct clone IDs explicitly.
The runner cannot prove that a custom executable honors these contracts.

## Coordinated snapshot capture

```bash
python3 -m atlas_recovery capture --plan /etc/atlas-recovery/source-plan.json \
  --hooks /etc/atlas-recovery/hooks.json \
  --base-url https://atlas.example.com/api/atlas/v1 \
  --report /var/lib/atlas-recovery/capture-001.json \
  --captured-plan /var/lib/atlas-recovery/captured-001.json
```

Capture allows volume entries without snapshot IDs. It quiesces consumers before
providers, creates snapshots, then resumes providers before consumers, including
a component whose quiesce hook failed partway. Quiesce requires a paired resume.
Capture **can pause source applications**: schedule it as a maintenance operation
with reviewed hooks. For normal recurring drills, use already scheduled Atlas
snapshots and `snapshot_id: "latest"`.

A successful all-hook capture is reported as `hook_coordinated`; without a hook
for every component it is `crash`. Snapshots are taken sequentially and remain
marked crash-consistent by Atlas. Hook coordination is not a storage-atomic group
snapshot or proof of database consistency. Verification must establish that.
Created snapshots are retained, including partial captures, so an operator can
inspect or apply retention policies. Capture reports list every known resource.
A resume failure always fails the capture, and no captured-plan output is emitted.
SIGTERM attempts orderly cleanup. SIGKILL, power loss or host loss cannot execute
resume hooks; quiesce implementations should have their own bounded leases or
external watchdog. Capture hooks must fit the configured capture budget.

## Durable reports and failure handling

Reports use private files, atomic replacement, and fsync of file contents after
phase changes. Each run reserves a unique report path; an existing path is refused.
Use a durable local volume for journals. Reports include resources, hook/check
outcomes, RPO/RTO results, cleanup failures, unresolved mutations and timestamps.
The JSON schema version is `1`. Checks and hooks are recorded separately; byte
checks alone do not establish application startup.

The mutation intent is persisted **before** sending a create. Mutations are not
retried after ambiguous responses. `uncertain_operations` means a resource may
have been created even though its ID was not received. An async clone timeout
also leaves the resource/job in the report; a still-running clone job is never
followed by a premature volume deletion. Operators should reconcile the recorded
unique names and job IDs through Atlas, stop any drill workloads, and remove
only their drill resources after jobs reach terminal states. Source snapshots
are never deleted by drill cleanup. Cleanup uses recorded clone IDs, rechecks
names, excludes all plan source IDs, and never uses force deletion. A failed
cleanup makes the whole drill fail.

Reports are a local journal, not an HA workflow engine. A process crash does not
automatically resume a run. Keep sensitive hooks/configuration out of reports;
local administrators can inspect resource metadata in the journal. Apply your
own report retention policy.

## Scheduling and verification

The example systemd service/timer runs a daily drill at 02:00 UTC with a unique
report per invocation. Install Python, the repository, dedicated credentials,
operator-owned hooks/config, the service user and writable reports directory
first. Replace the gateway URL and provision hook-specific access. Use
`snapshot_id: "latest"` for recurring drills. Configure monitoring for nonzero
service exits and stale/missing reports; the timer does not send notifications.

```bash
PYTHONPATH=tools python3 -m unittest discover -s tools/atlas_recovery/tests -v
cargo test -p atlas-io --locked
cargo clippy -p atlas-io --all-targets --locked -- -D warnings
```

The Python suite uses an HTTP contract fixture and real subprocess hooks; it does
not claim Ceph, Kubernetes network isolation or database-engine certification.
`tests/live_native.py` additionally exercises the actual gateway and Native node
binaries on loopback using temporary storage; build the binaries first and run
it with `PYTHONPATH=tools python3 tools/atlas_recovery/tests/live_native.py`.

## I/O diagnosis

`GET /io/rca` keeps its existing response schema and p50/p99 service histogram.
Notes now distinguish observed scheduler queue pressure, device service latency,
and mixed pressure. `insert → issue` wait is **added** to `issue → complete`
service averages; it is never subtracted from the service histogram or presented
as an end-to-end percentile. Fewer than 20 samples do not infer a queue cause;
missing queue observations and inconsistent queue counters are explicit. The
hottest issuer is restricted to the attributed volume when known. These are
observational hints, not assertions that a particular disk or OSD failed.

## Application recovery points

This is a gateway feature, separate from the `atlas_recovery` tool above: one named backup of a
Kubernetes namespace (manifests plus a CSI `VolumeSnapshot` of each PVC), restored into a new
namespace. **It has not yet been run against a cluster.**

**Consistency: crash consistent unless you ask for hooks.** Each volume is snapshotted separately.
Without hooks there is no single point in time across volumes, so an application that spreads state
over several PVCs may not recover. With [snapshot hooks](#snapshot-hooks) the application is
quiesced or flushed around the snapshots.

```bash
curl -X POST "$ATLAS/api/atlas/v1/app-recovery-points" -H "Authorization: Bearer $ATLAS_TOKEN" \
  -H 'Content-Type: application/json' -d '{"name":"shop-before-upgrade","namespace":"shop"}'
curl -X POST "$ATLAS/api/atlas/v1/app-recovery-points/$ID/restore" -H "Authorization: Bearer $ATLAS_TOKEN" \
  -H 'Content-Type: application/json' -d '{"target_namespace":"shop-restore"}'
```

### Setup

- Extra RBAC, off by default because it lets the gateway create workloads in any namespace: Helm
  `appRecovery.enabled=true`, or `kubectl apply -f deploy/k8s/atlas-app-recovery-rbac.yaml`.
- The CSI snapshot CRDs and controller, and a `VolumeSnapshotClass` for the PVCs' driver.
  `snapshot_class` defaults to `zyvor-rbd-snapclass`; one class is used per point, so a namespace
  with PVCs from different CSI drivers cannot be backed up in one point.

### Who may do what

| Action | Role | Tenant rule |
| --- | --- | --- |
| Create, list, get | operator | A tenant sees only its own points, and may back up only namespaces listed for it in `ATLAS_TENANT_NAMESPACES` (no entry means none) |
| Restore, delete | admin | A tenant sees only its own points |

Platform namespaces (`kube-*`, `zyvor-system`, the Rook namespace) are refused. Create, restore
and delete are audited as `app_recovery.create`, `app_recovery.restore` and `app_recovery.delete`.

### What is captured

ServiceAccounts, ConfigMaps, Services, Deployments, StatefulSets and PVCs. Objects owned by a
controller are skipped (and listed in `skipped`).

- **Secrets are never read or stored**, and there is no option to include them. Recreate them in
  the restored namespace. Credentials written into a ConfigMap or a pod `env` value *are* stored in
  the Atlas database (API responses show object names only).
- **Not captured:** everything else, including DaemonSets, Jobs, CronJobs, bare Pods, Ingress and
  Gateway routes, NetworkPolicies, RBAC, ResourceQuotas, LimitRanges, autoscalers, disruption
  budgets and custom resources.

### Status and storage

A point is `ready` when every snapshot is. Creation waits about 30 seconds, then returns `pending`;
`GET /app-recovery-points/{id}` moves it on. A point left in `creating` means the gateway stopped
mid-request; take another under a new name.

Once a snapshot is ready its `VolumeSnapshotContent` is set to `Retain`, so the point survives
deletion of the source namespace. It is still a snapshot **on the same storage cluster**, not an
off-cluster backup, and the manifests live in the Atlas database.

### Delete

`DELETE /app-recovery-points/{id}` (admin) sets each recorded `VolumeSnapshotContent` to `Delete`,
removes the `VolumeSnapshot` (and the content, if the source namespace is gone), then the catalog
entry. If a step fails the entry stays and the request can be repeated. A point still being created
is refused. The imported `rst-*` objects in restored namespaces are left alone, but they point at
the deleted storage snapshot: check that restored PVCs have bound before deleting the point.
Deployments that enabled application recovery earlier need the RBAC re-applied, for `delete` on
`volumesnapshotcontents`.

### Snapshot hooks

Hooks are commands an administrator configures for a namespace. A request only opts in, with
`"application_consistent": true`; it cannot name or change a command, and without the flag no hook
runs. Whoever may create a point of the namespace may trigger them.

```bash
curl -X POST "$ATLAS/api/atlas/v1/app-recovery-points" -H "Authorization: Bearer $ATLAS_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"name":"shop-quiesced","namespace":"shop","application_consistent":true}'
atlasctl recovery-point-create shop-quiesced shop --application-consistent
```

The gateway reads the JSON file named by `ATLAS_APP_HOOKS_FILE` on every request:

```json
{
  "max_frozen_seconds": 60,
  "hooks": [
    {
      "name": "data-volume",
      "namespace": "shop",
      "pod_selector": "app=db",
      "container": "freezer",
      "pre": ["/sbin/fsfreeze", "--freeze", "/data"],
      "post": ["sh", "-c", "fsfreeze -u /data || { fsfreeze -f /data && fsfreeze -u /data; }"],
      "timeout_seconds": 20
    }
  ]
}
```

`fsfreeze` needs a container that has the volume mounted and `CAP_SYS_ADMIN`. A bare
`fsfreeze --unfreeze` fails on a filesystem that is not frozen, so the post hook above proves that
case by freezing and unfreezing; without this it would be retried forever. A database flush is
the other common shape (`pre` flushes or checkpoints, `post` is `["true"]`); a lock that lives only
as long as one client session cannot be held from one command to the next. Commands run without a
shell and their output is discarded. Do not put credentials in them: use the pod's environment.

- **Order.** Pre hooks run in the order listed, on every running pod the selector matches (at most
  16), then the snapshots are cut, then post hooks run in reverse order.
- **Limits.** Each command has `timeout_seconds` (default 30, at most 120). Everything from the
  first pre hook until the last snapshot is cut must fit in `max_frozen_seconds` (default 60, at
  most 300).
- **Failure.** If a pre hook fails or times out, a limit is exceeded, or a post hook fails, the
  point is `failed`, its snapshots are deleted and the request returns an error. A crash-consistent
  point is never produced in its place.
- **Post hooks always run** for every pre hook that was started. Each is journalled in the database
  first. After a gateway restart another replica, or the restarted one, runs them once the 30 second
  lease lapses, and marks the unfinished point `failed`. A failing post hook is retried with growing
  delays, up to 10 minutes apart, for as long as it fails; after 30 attempts it is also recorded as
  `stuck` in the audit log and the gateway log. It is never dropped, and new hooked captures of the
  namespace are refused meanwhile. A post hook must succeed when its pre hook did nothing, and when
  run twice.
- **A timeout does not kill the command in the pod.** When a pre hook times out or ends without an
  exit status, its post hook runs at once and again after its `timeout_seconds` (at least 30), since
  the pre hook may freeze late. A command that hangs longer than that, or a gateway that stays down,
  is not covered: give freeze commands their own bound, for example `timeout` in the pod and a
  self-thaw timer.
- **A deleted pod counts as thawed.** A frozen filesystem can outlive its pod on the node; check it
  if a hooked pod was deleted during a capture.
- **Audit.** Every execution is recorded as `app_recovery.hook`: `started`, then `succeeded` or
  `failed`, with hook, pod and phase, not the command.

**Enabling it.** Pod exec lets the gateway run any command in those pods, so it is off by default
and granted per namespace. Helm: `appRecovery.enabled=true`, `appRecovery.hooks.enabled=true`,
`appRecovery.hooks.namespaces=[shop]` and `appRecovery.hooks.config`. Plain manifests: apply
`deploy/k8s/atlas-app-recovery-hooks-rbac.yaml` for each namespace and mount the file yourself.
Anyone who can label pods or edit images in a hooked namespace controls what those commands reach
inside it.

### First hooked run on a disposable cluster

1. Use a throwaway namespace with one pod and one PVC holding test data, on a cluster you can
   rebuild. Never start with `fsfreeze` of a volume the node or Atlas needs, such as Atlas's own.
2. Apply the hooks RBAC for that namespace only and check it:
   `kubectl auth can-i create pods/exec -n NS --as=system:serviceaccount:zyvor-system:atlas-gateway`
   must say yes, and no for any other namespace.
3. Start with harmless hooks (`pre` and `post` write a line to a file). Take a point with
   `application_consistent` and check the order in the file and the `app_recovery.hook` audit rows.
4. Make `pre` `sleep 60` with `timeout_seconds` 5: the request fails, `post` runs twice.
5. Make `post` fail: the namespace stays blocked and `post` is retried. Fix it and check it clears.
6. Make `pre` sleep 20, delete the gateway pod meanwhile: `post` must run after the restart.
7. Only then try the real freeze. Keep a shell open in the pod to run
   `fsfreeze -u /data` by hand, and run the post command once on an unfrozen filesystem: it must
   exit 0.
8. Restore the point into a new namespace and compare the data.

To clear a run whose post hook can never succeed: thaw the application by hand, then delete its row
with `DELETE FROM app_recovery_hook_runs WHERE namespace='NS';`.

### Restore

The target namespace is created by the restore and must not exist; nothing is ever replaced.
Deployments and StatefulSets come back at **zero replicas** (the old count is in the
`zyvor.dev/original-replicas` annotation) so a copy does not start talking to production
endpoints; `"start_workloads": true` keeps the captured counts. Cluster IPs, node ports and
external IPs are not carried over. Each PVC is filled from a pre-provisioned snapshot imported into
the new namespace. A `201` means the objects were created, not that the PVCs have bound or the
application works. A failure part way leaves the namespace as it is; retry into another name.

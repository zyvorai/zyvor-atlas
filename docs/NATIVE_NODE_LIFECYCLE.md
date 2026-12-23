<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# atlas-native data-node lifecycle: design

**Status: design only. None of this is implemented.** It covers rank 3 of the roadmap in
[NATIVE_VS_CEPH](NATIVE_VS_CEPH.md): add, drain, remove and rebalance data nodes without restarting
metadata pods, and keep writing while a node or disk is replaced.

## Where the code stands

Found by reading the source, not by running it.

| Area | Today | Missing |
|---|---|---|
| Set of data nodes | `metadata.data_nodes`, read at start into `NativeEngine::nodes` (a fixed `Vec`) | Any change needs every metadata node restarted |
| Drain | `metadata.drain_nodes`, moves in `engine/balance.rs` | Set by config and restart, not at run time |
| Rebalance | `metadata.rebalance_threshold_percent`, by configured `free_bytes` and catalog bytes | Does not go by how full disks are |
| Removed node | `lost_nodes` only looks at configured nodes | Parts on a node no longer configured are not rebuilt by the rebuild path or counted as degraded |
| Disks | Devices are probed one by one; failed ones are skipped and their parts moved; `rejoin` accepts a replaced one back | `devices` is a config count; no add or retire of one disk |
| Repair and moves | One at a time under `repair_lock`; `write_lock` is held while the replacement is written | Parallelism; writes continuing during a copy |
| Degraded writes | `metadata.min_replicas` | Off by default |
| Rolling restart | PodDisruptionBudget; readiness asks only for a metadata leader | Nothing waits for redundancy |

## Goals

1. Add, drain and remove a data node with API calls, with no metadata restart.
2. Never lose track of a part: a part on a node that is gone is degraded until rebuilt.
3. Writes continue while one node or disk is out, given a spare node or `min_replicas`.
4. Repair and moves do not hold writes for the length of a copy.

Not in scope: separating metadata voters per group (roadmap rank 6), changing the voter set (that is
`POST /v1/members`), and failure domains from Kubernetes labels (rank 2's remaining part).

## 1. Data-node registry in metadata

Each group's catalog gains a map from data-node id to a record:

```text
DataNode { id, addr, zone, rack, host, weight, devices, state }
state: active | draining | removed
```

- `metadata.data_nodes` becomes the seed. A group's first leader that finds an empty registry writes
  the configured nodes to it. From then on the registry wins, and a configured node that disagrees
  with it is logged.
- Ids are never reused. `removed` is a tombstone that is kept, so an old pod coming back under the
  same name is refused and a replacement needs a new id (or a new incarnation suffix).
- New commands: `put_data_node` and `set_data_node_state`. A build without them cannot replay a log
  that holds them, so they are gated the way `allow_degraded_writes` is: the leader writes the first
  one only once every metadata node says it decodes it. No downgrade afterwards.
- The catalog store and Raft snapshots must carry the map.

Groups have separate logs, so a change is written to each group. The API call is idempotent and
reports each group's result; a partial change is finished by repeating it. Until then groups may
disagree, which is safe: each places only its own extents, and data nodes are fenced per group.

## 2. Engine

`NativeEngine::nodes` becomes a swappable snapshot, `RwLock<Arc<Vec<Arc<NodeRuntime>>>>`. Each
operation takes the `Arc` once and uses it throughout. Applying a registry command rebuilds the
snapshot, keeping the existing `NodeRuntime` (health, device state) of unchanged nodes. A follower
does the same, so reads resolve new nodes.

A replica naming a node absent from the snapshot, or `removed`, counts as lost at once: in
`lost_nodes`, the degraded gauges and the rebuild queue.

## 3. API

Administrator token only.

| Call | Effect |
|---|---|
| `POST /v1/data-nodes` | Register. The node must answer, with TLS identity matching the id |
| `POST /v1/data-nodes/{id}/drain`, `.../undrain` | Set `draining` or `active` |
| `GET /v1/data-nodes/{id}` | State, room, extents and bytes still held, blocked count |
| `DELETE /v1/data-nodes/{id}` | Set `removed`. Refused while it holds parts |
| `DELETE /v1/data-nodes/{id}?lost=true` | Same for a dead node: its parts become degraded. Refused if any extent would have no readable copy |

`drain` is refused (or needs `?force=true`) when the other nodes cannot hold every part under the
host rules, or lack the room below the full limit.

In the Helm chart, scaling up must register the new pods: a post-upgrade Job calling the API is the
small option. Scaling down must drain first; the chart should refuse a lower `replicas` while the
registry says a removed ordinal still holds parts.

## 4. Disks

- `devices` moves into the record and can be raised at run time once the data node serves them.
- A device gets a `retired` mark, keeping its index (replicas record positions). Its parts are
  moved, as a failed device's are now.
- Replacing a disk: retire, swap, `rejoin`. Retiring is what removes the restart.

## 5. Repair and moves in parallel, without the write lock

Today the replacement is written under `write_lock`. The plan:

1. Claim the extent id in an in-memory set (replaces `repair_lock`).
2. Read and verify the part, then write the replacement under an in-flight lease, holding no lock.
3. Take `write_lock` only to commit `replace_replica`, which already rejects an extent whose replica
   list no longer holds the old part.

**To settle before coding:** step 3 is only safe if nothing changes an extent's bytes in place while
it is copied. Delta writes and folding must be checked for this; if they can, the command needs an
extent generation to compare, which is another log format change.

Then run N repairs at once (default 4), at most one per target node, under the existing byte pacers,
ordered as now with the fewest spare parts first.

## 6. Health-gated rolling restart

- `GET /v1/safe-to-stop?node=ID` on a metadata leader: safe only if, with that node gone, every
  extent stays readable, a new write can still be placed (spare node or `min_replicas`), and each
  group keeps a metadata quorum. It must ask every group.
- The pod's readiness does not turn ready again until its data node answers and repair of short
  writes is done, so a StatefulSet rolling update waits.
- A `preStop` hook cannot veto termination, so the gate for planned maintenance is the operator or
  upgrade script calling `safe-to-stop`.
- The chart warns when `replicas` equals `replicationFactor` and `min_replicas` is unset: no restart
  is then free of a write outage.

## Order of work

| Step | Content | Depends on |
|---|---|---|
| 1 | Count parts on unconfigured nodes as lost | none; small, useful alone |
| 2 | `safe-to-stop` and the chart warning | none |
| 3 | Parallel repair outside the write lock | the in-place question in section 5 |
| 4 | Registry, commands, engine snapshot | none |
| 5 | API, chart scale up and down | 4 |
| 6 | Device add and retire | 4 |

## Tests needed

In process: add, drain and remove with writes running; leader change in the middle of each; a partial
change across groups; a removed node returning; replay and snapshot install holding the new
commands; repair racing overwrite, truncate, delete and delta folding. On hardware (rank 5): replace
a node and a disk under load on four or more hosts, with no write errors.

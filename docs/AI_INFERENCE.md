<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Inference KV-cache storage on Atlas

Status: **a compatibility recipe and a smoke test, not a connector.** Atlas has not been run against LMCache,
NVIDIA Dynamo, vLLM or any other inference engine, and no speed-up or throughput is claimed anywhere on this page.

## What inference engines ask of storage

Inference engines can spill KV-cache blocks from GPU and CPU memory to a lower tier. From the vendors' own
documentation (read as search results, not tested by us), the lower tier is reached through one of:

| Path | Where it appears |
|---|---|
| Files on a POSIX or NFS mount | Dynamo KV Block Manager (local and remote file targets), LMCache local-disk and NIXL POSIX backends |
| S3-compatible object store | Dynamo KV Block Manager, NIXL object plugin |
| NIXL storage plugins (POSIX, object, GPUDirect Storage, HF3FS) | Dynamo and the LMCache NIXL L2 adapter; GDS plugins need CUDA and cuFile |
| A connector class inside the engine | vLLM's KV connector interface, which the engines above implement |

Sources: Dynamo KVBM architecture (docs.nvidia.com/dynamo/v-0-8-0/components/kvbm/architecture), LMCache NIXL L2
storage (docs.lmcache.ai/mp/l2_storage/nixl.html). NVIDIA's own pages on GPUDirect Storage filesystem
requirements and on NFS or S3 over RDMA were not checked, so they are not relied on here.

## What Atlas offers on those paths

The atlas-native cluster already serves the first two paths:

| Interface | Component | Notes |
|---|---|---|
| POSIX mount | `atlas-native-mount` (FUSE), the CSI driver | `O_DIRECT` is supported through FUSE with no alignment requirement ([NATIVE_FS.md](NATIVE_FS.md#direct-io)) |
| NFS | `atlas-native-nfs` ([NATIVE_NFS.md](NATIVE_NFS.md)) | NFSv4.1 and v4.2 |
| S3 | `atlas-native-s3` ([NATIVE_S3.md](NATIVE_S3.md)) | multipart and ranged `GetObject`; the bucket is a filesystem |

The engine owns tensor serialisation, block sizing and eviction. Atlas stores and returns bytes.

The engine-neutral `KVAdapter` in `tools/atlas_data/client.py` ([AI_DATA_SERVICES.md](AI_DATA_SERVICES.md#prefix-blocks))
is a separate, content-addressed store with tenant-scoped keys. It is not a vLLM or Dynamo connector.
`KVConnector` (same file) wraps it in the `exists` / `get` / `put` / `prefix_hit_blocks` shape remote KV tiers ask for.
It is unit tested over a fake client only; it has not been run against vLLM, LMCache or Dynamo, and no speed-up is claimed.

## Pointing an engine at Atlas

These are the steps an operator takes. The engine-side settings are the engine's, so follow its documentation;
none of this has been exercised against a real engine.

1. Create a filesystem volume (`atlasctl create-volume kv-cache --kind filesystem --backend bkd_native`).
2. Put it where the engine runs: mount it on the GPU node with `atlas-native-mount`, a CSI `PersistentVolumeClaim`,
   or an NFS export. For an S3-based tier, add the filesystem as a bucket in the S3 gateway.
3. Give the engine that directory (file backend) or bucket (S3 backend) as its cache location.
4. Run the smoke test below against the same path before trusting it.

For LMCache's `fs` and `s3` L2 adapters specifically (their configuration keys, the S3 adapter's virtual-hosted-only
addressing, and what the filesystem adapter does to the directory), see [AI_STORAGE_RECIPES.md](AI_STORAGE_RECIPES.md).

## Managing a cache location

A **KV-cache location** is a key prefix inside a bound Atlas bucket (`POST /buckets`) that an engine's S3
tier writes to. Registering one deletes nothing. This covers S3 buckets only: a filesystem tier (the mount
path above) is not managed, and neither are buckets the native S3 gateway serves, which are not in Atlas's
bucket inventory.

```bash
atlasctl kv-cache-add llama --bucket-id bkt_... --prefix lmcache/ \
    --max-bytes 500000000000 --max-age-secs 86400
atlasctl kv-cache-usage kvc_...
atlasctl kv-cache-cleanup kvc_...            # dry run
atlasctl kv-cache-cleanup kvc_... --apply    # delete
```

The console has the same under **Buckets → KV cache**.

- **Eviction** removes objects written longer ago than `max_age_secs`, then the oldest of the rest until the
  location is within `max_bytes`. S3 records write times, not read times, so this is not LRU.
- **Manual cleanup is a dry run by default.** One call deletes at most 1000 objects; repeat until
  `remaining_planned` is 0.
- **Scheduled cleanup is opt-in per location and off by default**
  (`atlasctl kv-cache-set kvc_... --auto-cleanup true --cleanup-interval-secs 3600`). It deletes without
  asking, so run the dry run first. The first run is one interval after switching it on. Each run deletes at
  most 1000 objects, so a large backlog takes several intervals. Only the leader replica runs it. A run that
  deletes is audited before (`kv_cache.cleanup.started`, without which nothing is deleted) and after
  (`kv_cache.cleanup`, actor `system:kv-cache-cleanup`); a failed run is audited too. A run that finds nothing
  to delete writes no record. Switching it off stops runs that have not started deleting.
- **`max_bytes` is a cleanup target, not a limit on writes.** The engine writes straight to S3, so Atlas is not
  in the write path and a location can exceed it between runs.
- **A hard limit is the RGW quota of the whole bucket**, not of the prefix
  (`atlasctl kv-cache-hard-limit-set kvc_... --max-bytes N`, platform admin). RGW then refuses writes over it;
  what an engine does with that error has not been tested. Atlas sets it only on a Ceph RGW bucket with exactly
  this one location and no backups, then reads it back and fails if RGW does not report it. Other objects in
  the bucket count against it, a location registered later shares it, RGW may overshoot briefly, and a tier
  full to the cap rejects new blocks until cleanup frees room, so set it well above `max_bytes`.
  `kv-cache-hard-limit` reads the quota live, because Rook or an operator can change it outside Atlas;
  `kv-cache-hard-limit-remove` switches the bucket quota off, including one set at bucket creation.
  Setting it has not been run against a real RGW. Other S3 backends get no hard limit from Atlas.
- **Scope.** Only keys under the registered prefix are deleted. The prefix cannot be empty or overlap another
  location, keys with `.` or `..` segments or backslashes are skipped (a URL would resolve them elsewhere),
  and a bucket holding Atlas backups is refused. On a versioned bucket a delete leaves the old version and
  frees no space.
- **Large locations.** One call lists at most 500,000 objects; beyond that the report says `truncated`, only
  the age rule applies and the totals are lower bounds.
- **The engine keeps its own index.** An evicted object should be a cache miss, but how LMCache or any engine
  reacts to objects disappearing under it has not been tested.

### Hit rate

Atlas cannot see cache lookups, so the only source is the engine. A platform admin can set `metrics_url` on a
location (for vLLM, `http://<host>:8000/metrics`); `GET /kv-cache/{id}/hit-rate` then reports
`vllm:external_prefix_cache_hits_total / vllm:external_prefix_cache_queries_total`. These count tokens since
the engine started, over everything behind its KV connector (LMCache's CPU tier included), not this location
alone. Without the URL or the counters the answer is `available: false`, never a number. The metric names were
read from vLLM's `vllm/v1/metrics/loggers.py`; this has not been run against a live engine.

## Smoke test

With LMCache installed, `deploy/native/lmcache-smoke.py` drives LMCache's own `fs` or `s3` adapter against the same
path or bucket ([AI_STORAGE_RECIPES.md](AI_STORAGE_RECIPES.md#smoke-test-with-lmcaches-own-benchmark)). It has not yet
been run against a real LMCache. The engine-independent test below needs no LMCache.

`deploy/native/kvcache-smoke.sh <dir>` exercises the I/O pattern of a KV-cache tier against any directory, and
optionally the S3 gateway:

- direct-I/O write of many multi-MiB block files, published by rename;
- byte-exact read-back, both direct and buffered;
- concurrent readers over random blocks;
- a block replaced by rename is never seen half-written;
- delete removes a block;
- with `S3_ENDPOINT`, `S3_BUCKET`, `S3_ACCESS_KEY` and `S3_SECRET_KEY`: a put and get, and a ranged get, byte-exact.

It prints one `PASS`, `FAIL` or `SKIP` line per check and measures no throughput. On the lab,
`scripts/lab-kvcache-remote.sh <host> <user>` starts a throwaway three-node cluster, mounts it over FUSE, serves it
as an S3 bucket and runs the smoke test over both.

## Lab result (2026-11-01)

`scripts/lab-kvcache-remote.sh` on the shared lab host: three metadata nodes and three data nodes (debug build, one
container, replicas 3, cluster `extent_bytes` 4 MiB), an `atlas-native-mount` FUSE mount and the S3 gateway on the same
filesystem. 64 blocks of 2048 KiB. Raw output:

```
PASS   direct-I/O write + rename of 64 blocks of 2048 KiB
PASS   no temp files left after rename
PASS   direct read-back is byte-exact
PASS   buffered read-back is byte-exact
PASS   8 concurrent readers read every block byte-exactly
PASS   rename-over replacement never exposes a partial block
PASS   unlink removes a block
PASS  S3 put + get is byte-exact
PASS  S3 ranged get returns the requested bytes
ALL CHECKS PASSED
```

This shows the interfaces behave correctly for a KV-cache I/O pattern on one host. It is not a performance result, not a
multi-host result, and no inference engine was involved.

Earlier runs of the same test failed, and the cause was the test setup, not the data path:

- With the lab's usual 4 KiB cluster extent size, every 2 MiB block became 512 replicated extents. After about 115 MiB
  the metadata group stopped holding a leader (term 324, no leader) and writes failed with `EIO` (S3: HTTP 500). Use the
  default extent size for large blocks; do not copy the 4 KiB lab setting. That the metadata group loses its leader
  under this much metadata churn on a loaded debug build is a robustness limit we saw but did not investigate.
- Clients started with only the first leader's URL get `421 not_leader` after leadership moves. Give the mount and the
  S3 gateway every metadata node: `--endpoint http://m1:7400,http://m2:7400,http://m3:7400`.

## Single-copy profile for cache data

`deploy/helm/atlas-native/values-cache.yaml` keeps three pods and three metadata voters but stores one copy of
each extent (`node.replicationFactor: 1`), for data that can be recomputed. Losing a pod or its disk loses the
blocks stored on it, so reads of those fail and the engine has to treat them as a miss. Do not put anything here
that cannot be rebuilt. Scrub finds corruption but has nothing to repair from, so the profile runs it daily.

Lab result (2026-11-01): the same smoke test with `RF=1 scripts/lab-kvcache-remote.sh <host> <user>` (three
metadata nodes and three data nodes, one copy per extent) passed all 9 checks. That shows the single-copy cluster
is correct while healthy. It does not test what happens when a node is lost, it does not measure the space or
speed gained, and whether a cache tier should skip replication is the engine vendors' argument, not ours.

## Not done, and why

- **No engine has been run against Atlas.** The smoke test checks the storage behaviour an engine needs, not the engine.
- **No performance numbers.** The lab is a shared CPU host with no GPU or RDMA NIC. GPUDirect Storage has no code in Atlas
  ([STATUS.md](STATUS.md)).
- **Single-copy profile is opt-in and only smoke tested.** KV-cache blocks can be recomputed, so some vendors argue they do not need
  replication; that is their argument, not something Atlas has measured. Today a KV-cache filesystem is replicated
  like any other unless you opt into the single-copy profile above.
- **No vLLM connector tested against vLLM.** A dependency-free `KVConnector` class over `KVAdapter` exists in `tools/atlas_data/kv_connector.py` (unit tested locally against the data service only; see AI_DATA_SERVICES.md). **Original note:** Writing one over `KVAdapter` makes sense only if the file or S3 path proves insufficient.

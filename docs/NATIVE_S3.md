<!-- Copyright (c) 2027 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# atlas-native S3 gateway

The S3 gateway serves atlas-native filesystems ([`NATIVE_FS.md`](NATIVE_FS.md)) over the S3 API.
A bucket is one filesystem, or a snapshot of one; an object is a file. The objects are the same
files that FUSE mounts, the CSI driver and the NFS gateway ([`NATIVE_NFS.md`](NATIVE_NFS.md)) see.
Write `logs/2026/app.log` through S3 and it is the file `logs/2026/app.log` on every mount, and
the reverse.

`atlas-native-s3` (`crates/atlas-native-s3`) is a single binary built on
[s3s](https://github.com/s3s-project/s3s) (Apache-2.0). It talks to the cluster over its HTTP API
with the same client layer as the FUSE mount, so it needs no FUSE device and no privileges. The
image is `Dockerfile.native-s3`.

## Install

Create the filesystems first (`POST /v1/fs`, `atlasctl create-volume --kind filesystem --backend
bkd_native`, or a CSI PVC, whose PV `volumeHandle` is the filesystem id). Put the access keys in a
Secret, then enable the gateway in the `atlas-native` chart:

```sh
cat > credentials.json <<'EOF'
[
  {"access_key": "team-admin", "secret_key": "<at least 16 bytes>"},
  {"access_key": "team-reader", "secret_key": "<...>", "buckets": ["team-share"], "read_only": true}
]
EOF
kubectl -n atlas-native create secret generic atlas-s3-keys --from-file=credentials.json
```

```yaml
s3:
  enabled: true
  replicas: 2
  credentials:
    existingSecret: atlas-s3-keys
  buckets:
    - bucket: team-share
      fs: team-share
    - bucket: team-share-monday      # a snapshot, by id: always read-only
      fs: team-share
      snapshot: monday
    - bucket: team-share-ro          # a live filesystem served read-only
      fs: team-share
      read_only: true
  # tls: { existingSecret: atlas-s3-tls }   # tls.crt / tls.key: serve HTTPS
  # domains: [s3.example.com]               # virtual-hosted style: <bucket>.s3.example.com
```

```sh
aws --endpoint-url http://<service>:9000 s3 cp model.bin s3://team-share/models/model.bin
```

The chart adds a ConfigMap with the buckets, a Deployment of `s3.replicas` pods (non-root,
read-only root filesystem, all capabilities dropped) and a Service on port 9000. The gateway reaches
the storage nodes with the release's API token; with `httpTls.enabled` it trusts the Secret's
`ca.crt`. With `httpTls.requireClientCert` the chart also needs a client certificate for the gateways: `httpTls.client.existingSecret` (`tls.crt`/`tls.key`, signed by the CA in the `httpTls` Secret's `ca.crt`) or `httpTls.client.certManager.enabled` with an `issuerRef` for that CA; without one the render fails. The binary takes it as `--identity-file` (one PEM with both, or the flag twice: certificate, then key). See [`NATIVE_NODE.md`](NATIVE_NODE.md#client-certificates-for-the-gateways). `s3.credentials.keys` takes the same list inline and renders it into a Secret,
so the secrets end up in the Helm release; prefer `existingSecret`.

Every request's state, multipart uploads included, lives in the filesystem, so any replica can
serve any request and the Deployment rolls like any stateless service. A bucket list or key file
the gateway can't use (a duplicate bucket, an unknown filesystem, a key granted a bucket that isn't
configured) stops the new pod at startup, and the rollout keeps the old pods serving.

## Direct reads and writes (off by default)

By default every object byte passes through the metadata leader over HTTP. The gateway has the
same two options as `atlas-native-mount` to move data between itself and the data nodes instead
([`NATIVE_FS.md`](NATIVE_FS.md), "Direct writes"). **Neither has been measured through the
gateway, and neither has run outside in-process tests, so there is no performance claim.**

| Binary | Chart | |
|---|---|---|
| `--direct-reads` | `s3.directReads` | Object data is read from the data nodes and verified against the extent checksum. |
| `--direct-writes` | `s3.directWrites` | Whole extents go to the data nodes under a write grant; the leader allocates and commits. |
| `--rdma`, `--rdma-gid-index` | `s3.rdma` | RDMA for the two above (below). |
| `--prefer-host` | none | Read full copies on this data-node host first. |
| `--data-ca-file`, `--data-identity-file` | `s3.dataNodeTls.existingSecret` | mTLS to the data nodes, if it differs from the API's `--ca-file` and `--identity-file`, which are used otherwise, as by a mount. |
| `--data-plaintext` | set by the chart without `tls.enabled` | No TLS to the data nodes even though the API uses mTLS. |
| `--data-timeout-secs` (10) | none | How long a data-node connect or request may take before the leader is used. |

```yaml
grantKey:
  enabled: true          # or existingSecret, with key `grant-key`
s3:
  directReads: true
  directWrites: true
  # with tls.enabled:
  dataNodeTls:
    existingSecret: atlas-s3-data-tls   # ca.crt, tls.crt, tls.key
```

What they need:

- **A write-grant key** for direct writes (`grant_key_file` on every node; `grantKey` in the
  chart, which refuses `s3.directWrites` without it). The gateway never holds the key. Enabling it
  makes data nodes refuse unsigned writes, so while the pods roll, a leader that has no key yet
  cannot write to a data node that has one: expect failed writes and do it in a maintenance window.
- **Network access** from the gateway pods to every node pod on TCP 7481. The chart renders no
  NetworkPolicy; if you have one, allow it.
- **A client certificate signed by the cluster CA** when the data nodes use mTLS (`tls.enabled`).
  Issue one for the gateways, with a name that is no node's id; don't hand them the nodes' Secret.

**This widens what the gateway can reach.** Data nodes have no per-filesystem roles: whoever they
accept can read any extent of any filesystem, whatever the gateway's scoped API token is limited
to, and, without a grant key, overwrite any, retention-locked and snapshot data included. Enable a
grant key even for direct reads alone.

What goes direct:

- Writes of whole extents of the filesystem's `extent_bytes`. The gateway hands the cluster 4 MiB
  aligned pieces, so with an extent size that divides 4 MiB (the default) everything but an
  object's last partial extent goes direct, for `PutObject`, parts, copies and multipart
  completion. Smaller objects, and filesystems with extents over 4 MiB, use the leader. So do
  clusters with compression or deduplication, and extents that are erasure coded.
- Reads of any range. A part-extent range fetches and verifies the whole extent.

What does not change: the temporary file and rename (no partial object is ever visible),
`If-None-Match` and `If-Match`, retention locks, `Content-MD5` and request checksums, ETags
(computed from the bytes the gateway received), quotas (the direct commit is refused, the leader
path refuses it again, and the answer is `507 QuotaExceeded`) and the removal of the temporary
file when a client disconnects.

What does:

- **No entropy sample.** Direct commits record write volume in the activity windows but sample no
  data, so the ransomware assessment is blinder for everything written this way.
- The extent checksum in a direct commit is computed by the gateway, not by the leader; scrub
  checks the replicas against it.
- Space appended on a data node by a direct write that is never committed (a refused quota, a
  gateway that dies) is not reclaimed, as with a failed leader-side write.

Fallback: any failure of a direct read or write (a data node down or unreachable, a refused or
expired lease, a leader change, a checksum that does not match) is retried through the leader, so
the request still succeeds if the leader path would. The gateway warns every 30 s while this
happens (`direct data-node I/O fell back to the metadata leader`). There is no circuit breaker:
where packets to the data nodes are silently dropped, requests pay `--data-timeout-secs` again and
again, possibly more than once per extent, and clients may give up first. Fix the network or turn
the options off.

### RDMA

`--rdma` asks each data-node connection to switch to RDMA and falls back to TCP per connection, as
for a mount ([`NATIVE_FS.md`](NATIVE_FS.md), "RDMA to the data nodes"). **It has never run on RDMA
hardware, and not at all through the gateway.** The gateway's API to S3 clients stays HTTP: this is
not S3 over RDMA.

- RDMA is plaintext: `--rdma` with TLS to the data nodes is refused at startup, and the chart
  refuses `s3.rdma.enabled` with `tls.enabled`.
- The gateway and the nodes must be built with `--features rdma` (Linux, libibverbs). The
  published images are not; build your own, with `libibverbs1` and `ibverbs-providers` in the
  runtime stage. The bindings do not currently compile with libclang 21 (Ubuntu 26.04); CI builds
  on 24.04.
- Nodes need `ATLAS_NATIVE_RDMA=1` (`node.rdma`).
- Both ends need the RDMA device in the pod (usually a device plugin: request its resource in
  `s3.resources` and `resources`) and usually a secondary network. The chart sets up neither.
- **Locked memory.** Each connection pins about 1 MiB on each end. Kubernetes has no field for
  `RLIMIT_MEMLOCK`, and adding `IPC_LOCK` does not help these non-root pods, so raise the limit in
  the container runtime. Under a low limit the gateway keeps fewer RDMA connections and uses TCP
  for the rest.

## Mapping

| S3 | Filesystem |
|---|---|
| Bucket | One filesystem, or `fs@snapshot` (read-only) |
| Object `a/b/c` | File `c` in directory `a/b`; missing directories are created (mode 0755) |
| Key ending in `/` (`a/b/`) | Directory marker: the directory `a/b`, listed as an empty object |
| ETag, `Content-Type`, `Cache-Control`, `Content-Encoding`, `Content-Disposition`, `Content-Language`, `x-amz-meta-*` | Extended attribute `user.atlas.s3` on the file |
| Object tags | Extended attribute `user.atlas.s3.tags` on the file |
| Noncurrent version, delete marker | A file in `.atlas_s3_versions/<SHA-256 of the key>/` (mode 0700) |
| In-progress multipart upload | Directory `.atlas_s3_uploads/<id>` (mode 0700), one file per part |
| Bucket creation date | Stamped on the root (`user.atlas.s3.created`) the first time a gateway serves it writable |

- **Atomic writes:** a PUT writes a hidden temporary file next to the object and renames it into
  place. S3, NFS and FUSE readers see the old object or the new one, never part of one. A failed or
  interrupted upload (bad checksum, quota, client gone) removes its temporary file; if the cluster
  cannot be reached for that, the gateway tries again every 30 s and when it shuts down. A gateway
  that is killed, or stops while the cluster is still unreachable, leaves its hidden
  `.atlas_s3_tmp_*` files behind. Nothing removes those: they cannot be told from uploads another
  gateway has in progress. With every gateway of a bucket stopped, they can be deleted through a
  mount.
- **Files written by other protocols** are objects too. Their ETag is derived from the inode, size
  and mtime (not an MD5) and changes whenever the file does. The gateway's own ETag (the MD5, or
  `<md5 of part MD5s>-<parts>` for multipart) is kept only while the file's size and mtime still
  match what the gateway recorded, so a file changed through NFS or a mount never carries a stale
  ETag.
- **Deletes prune:** deleting the last object under `a/b/` removes the now-empty directories `a/b`
  and `a`, up to the first one that still has entries or is a directory marker.
- **Listings** are in S3 key order (UTF-8 bytes; a directory sorts as its name plus `/`), with
  `prefix`, any `delimiter`, `start-after`/`marker`, continuation tokens, `max-keys` (up to 1000)
  and `encoding-type=url`. A page walks only the directories the prefix and resume point need.
  Names starting with `.atlas_` are hidden.
- **Read-only buckets** (`read_only: true`, or any snapshot) refuse every write with
  `AccessDenied`.

## Supported operations

- **Objects:** `PutObject` (`Content-MD5`; CRC32/CRC32C/CRC64NVME/SHA-1/SHA-256 checksums,
  including streaming trailers), `GetObject` (ranges), `HeadObject`, both with
  `If-Match`, `If-None-Match`, `If-Modified-Since` and `If-Unmodified-Since`; `DeleteObject`,
  `DeleteObjects` (up to 1000 keys, quiet mode), `CopyObject` (`COPY` or `REPLACE` metadata and
  tags, within or across buckets, `x-amz-copy-source-if-*`).
- **Conditional writes:** `If-None-Match: *` and `If-Match: <etag>` on `PutObject`, `CopyObject`
  and `CompleteMultipartUpload` ([below](#conditional-writes)).
- **Conditional deletes:** `If-Match` on `DeleteObject`, `ETag` in a `DeleteObjects` entry
  ([below](#conditional-deletes)).
- **Bucket tagging:** `PutBucketTagging`, `GetBucketTagging`, `DeleteBucketTagging`
  ([below](#bucket-tagging)).
- **Object tagging:** `PutObjectTagging`, `GetObjectTagging`, `DeleteObjectTagging`, and
  `x-amz-tagging` on `PutObject`, `CopyObject` and `CreateMultipartUpload`
  ([below](#object-tagging)).
- **Multipart:** `CreateMultipartUpload`, `UploadPart`, `UploadPartCopy` (with ranges),
  `ListParts`, `ListMultipartUploads`, `CompleteMultipartUpload`, `AbortMultipartUpload`. Parts are
  numbered 1–10000; every part but the last must be at least 5 MiB.
- **Buckets:** `ListBuckets` (only the buckets the key may use), `HeadBucket`,
  `GetBucketLocation`, `ListObjects` and `ListObjectsV2`.
- **Default encryption:** `PutBucketEncryption`, `GetBucketEncryption` and
  `DeleteBucketEncryption`, SSE-S3 only ([`NATIVE_S3_SSE.md`](NATIVE_S3_SSE.md#default-bucket-encryption)).
- **Versioning:** `PutBucketVersioning`, `GetBucketVersioning`, `ListObjectVersions`, and
  `versionId` on `GetObject`, `HeadObject`, `DeleteObject`, `DeleteObjects`, the tagging,
  retention and legal-hold operations, and `x-amz-copy-source` ([below](#versioning)).
- **Object Lock:** `PutObjectLockConfiguration`, `GetObjectLockConfiguration`,
  `PutObjectLegalHold`, `GetObjectLegalHold`, and the `x-amz-object-lock-*` headers on
  `PutObject`, `CopyObject` and `CreateMultipartUpload` ([below](#object-lock)).
- **Object retention:** `PutObjectRetention` / `GetObjectRetention`, `Mode=COMPLIANCE` only.
  While the retention date is in the future the object cannot be deleted (`DeleteObject`,
  `DeleteObjects`) or overwritten (`PutObject`, `CopyObject`, multipart completion): `403
  AccessDenied`. A date can be extended, never shortened, and no S3 call removes it. GOVERNANCE is
  refused. The date lives in the object's xattr `user.atlas.s3.retain`. A write checks it again as
  it is published, in the same replicated step as the rename, so no write through any gateway
  replaces an object after its lock was confirmed. Deletes, concurrent retention changes and some
  other cases are not atomic in that way, so the guarantee has gaps (see [Limits](#limits)). Tags
  are not object data: a locked object can be tagged, as in AWS. See [`WORM.md`](WORM.md).
- **Lifecycle:** `PutBucketLifecycleConfiguration`, `GetBucketLifecycleConfiguration` and
  `DeleteBucketLifecycle` ([below](#lifecycle)).
- **Auth:** AWS Signature V4 (headers, presigned URLs and streaming payloads), checked by s3s
  against the configured keys; s3s also accepts Signature V2 (untested here). Unsigned requests
  are refused.

Everything else (bucket creation and deletion, MFA delete, bucket policies and ACLs,
SSE-KMS (per request or as a bucket default), the bucket notification API, website
hosting) returns `NotImplemented`. Buckets are added and removed in the gateway's bucket list, not
over S3.

**Server-side encryption** (SSE-S3 and SSE-C) is available and off by default. Encrypted objects
are ciphertext to mounts and NFS. See [`NATIVE_S3_SSE.md`](NATIVE_S3_SSE.md).

**Upgrading.** A gateway from before default bucket encryption ignores the setting and stores writes
in the clear. Upgrade every gateway replica before setting a default, and do not roll back while one
is set.

## Conditional writes

| Request | Condition holds when | Otherwise |
|---|---|---|
| `If-None-Match: *` | There is no object at the key | `412 PreconditionFailed` |
| `If-Match: "<etag>"` | The object's ETag is `<etag>` (quotes optional; a weak ETag never matches) | `412 PreconditionFailed`; `404 NoSuchKey` if there is no object |

Any other form (`If-Match: *`, `If-None-Match` with an ETag, both headers, a conditional copy of an
object onto itself) is `501 NotImplemented`: no condition is ever ignored. Deletes are
[below](#conditional-deletes).

The check and the publish are one step, whichever gateway replica handles each writer. The gateway
judges the object, then asks the cluster to rename its temporary file over the key only if the key
is still what was judged (absent, or the same inode with the same size, modification time and
recorded metadata) and not retention-locked. The metadata leader applies that as one Raft entry
(`POST /v1/fs/{fs}/rename-if`). If the key changed in between, the gateway judges again; so of any
number of concurrent `If-None-Match: *` writers exactly one succeeds, and a read-modify-write loop
with `If-Match` loses no update. A key that keeps changing for 16 attempts gets
`409 ConditionalRequestConflict`.

- A condition that fails before the body is read (PUT) or the parts are copied (multipart) gets the
  status above. A multipart completion that loses the race afterwards keeps the upload, and
  reports the error as any late completion error does: inside its `200` response in an unversioned
  bucket, with the error's status in a [versioned](#versioning) one.
- Directory markers (`a/b/`) are conditional through the marker attribute's create or replace.
- If the answer to a write's rename is lost (a leader change, say), the gateway repeats it, and the
  repeat is recognised. If the key was replaced or deleted again in between, the repeat finds
  neither; the gateway then confirms that its temporary file is gone and reports success, since
  only that rename moves the file. The repeat changes nothing, so it cannot undo a later write or
  lock. This relies on nothing else removing `.atlas_s3_tmp_*` files: a mount or NFS client that
  deletes one during exactly such a lost answer would see the write reported as done.
- Writes through mounts or NFS are not conditional, but a conditional S3 write sees their effect:
  a changed size or modification time changes the ETag.

**Upgrading.** The compare-and-swap is a new command in the metadata log.

| Cluster | Conditional writes | Other writes |
|---|---|---|
| Leader from an older release | `501 NotImplemented` | As before |
| New leader, some metadata node older (or, before first use, not heard from since the election) | `503 ServiceUnavailable` | As before; the retention check is not atomic with the rename |
| Every metadata node upgraded | Work | Check retention atomically |

Once the cluster has applied one such rename, which the first S3 write after the upgrade does, a new
leader no longer waits to hear from a metadata node that is down. **From then on do not downgrade
a metadata node, or add an older one**: older releases cannot decode the command. (Going back would
need the gateways downgraded first and the Raft log compacted past the last such entry; Atlas does
not enforce this and it has not been tested.) Upgrade **every gateway replica** before
relying on conditions: an older gateway checks `If-None-Match: *` before the write only, and ignores
conditions on copies, multipart completions and deletes.

## Conditional deletes

`If-Match` on `DeleteObject`, or an `ETag` element in a `DeleteObjects` entry, with an ETag or `*`
(any object). As in AWS, only the current object is judged.

| At the key | Answer (per entry in `DeleteObjects`) |
|---|---|
| An object that satisfies the condition | Deleted as without a condition: removed, or in a [versioned](#versioning) bucket kept behind a delete marker |
| An object with another ETag (or a weak ETag was sent) | `412 PreconditionFailed` |
| A delete marker | `412 PreconditionFailed`; no second marker is added |
| Nothing | `404 NoSuchKey` |

Refused with `501 NotImplemented`, deleting nothing:

- A condition together with a `versionId`: judging the current object and removing another version
  cannot be one step.
- A key ending in `/` (a directory marker), which the cluster cannot remove conditionally.
- `x-amz-if-match-size` and `x-amz-if-match-last-modified-time` (`Size` and `LastModifiedTime` in an
  entry), which AWS offers for directory buckets only. In a `DeleteObjects` request these refuse
  the whole request.

**Atomicity.** The gateway judges the file, then has the metadata leader remove that name only if it
is still the same inode with the same size, modification and change time, in one Raft entry
(`POST /v1/fs/{fs}/unlink-if`, as lifecycle expiry does). So an overwrite, an in-place write through
a mount, a retention lock or a legal hold that lands in between stops the removal, and the delete
is judged again. A key that keeps changing for 16 attempts gets `409 ConditionalRequestConflict`.
A retention-locked or held object that the delete would destroy (unversioned, or the `null` version
while suspended) gets `403 AccessDenied`; unlike an unconditional delete, this check cannot be
raced. There is no fallback: a leader from an older release answers `501`, and a cluster not yet
known to support the command `503`.

- In a versioned bucket the file is first hard-linked into the version store, then removed from the
  key, then the delete marker is added. Until the marker is there, a reader sees no object and no
  marker, as during an unconditional delete.
- Comparing an ETag tells the caller something about the content, so with a
  [policy](NATIVE_S3_ACCESS.md) it needs `s3:GetObject` besides `s3:DeleteObject`; `*` does not.
- Upgrade every gateway replica first: an older one answers `501` to a conditional delete.

## Versioning

A bucket is unversioned until `PutBucketVersioning` enables it; after that it is `Enabled` or
`Suspended`, never unversioned again. The state is the xattr `user.atlas.s3.versioning` on the
filesystem's root, so every replica follows it. It needs no configuration in the gateway, and any
access key that may write the bucket may change it. An unversioned bucket behaves as before.

**What a mount or NFS client sees.** The current version is the file at its key, as before. A
deleted object is gone from the directory tree. Noncurrent versions and delete markers are files
in the hidden directory `.atlas_s3_versions` at the root (owned by `s3.uid`, mode 0700). Leave it
alone: the gateway trusts its contents.

| | Enabled | Suspended |
|---|---|---|
| Write | New version id; the replaced version is kept | Version `null`, replacing any `null` version; other versions are kept |
| Delete without `versionId` | A delete marker; the object is kept | A `null` delete marker replaces any `null` version |
| Delete with `versionId` | That version or marker is removed for good | The same |

- Objects from before versioning, and files created through a mount, are version `null`.
- A version id is 32 hex characters; versions of a key list newest first.
- Removing the latest version or delete marker makes the newest remaining version current again.
- A write keeps the version it replaces by hard-linking its file, without copying data, and
  publishes with the same compare-and-swap as [conditional writes](#conditional-writes). So every
  write to a versioned bucket needs a cluster that supports it: an older leader answers
  `501 NotImplemented`, and a partly upgraded cluster `503`.
- Every version's bytes count against the filesystem's quota until the version is removed, by a
  client or by a [lifecycle rule](#lifecycle).
- Copying an object onto itself creates a new version.
- Directory markers (`a/b/`) are not versioned: they are always version `null`.
- `CompleteMultipartUpload` answers with `x-amz-version-id`. To send that header, a bucket with
  versioning enabled or suspended is answered only once the object is assembled, with no
  [keep-alive](#limits).

**Writes through mounts and NFS are not versioned.** Overwriting a file in place changes the
current version itself (it keeps its id). Replacing a file by rename, or removing it, loses the
current content: no version and no delete marker is recorded. Versions already noncurrent are
unaffected.

**Upgrading.** A gateway from before versioning ignores the bucket's state: it overwrites and
deletes without keeping anything, and ignores legal holds. Upgrade every gateway replica before
enabling versioning, and do not roll back afterwards.

## Object Lock

Only `COMPLIANCE` mode exists. `GOVERNANCE` is refused.

- `PutObjectLockConfiguration` needs versioning enabled. It cannot be turned off again, and
  versioning can then no longer be suspended. A rule sets a default retention of 1–36500 days or
  1–100 years (of 365 days); sending no rule clears the default.
- New versions get the default retention, or the one in their `x-amz-object-lock-*` headers, before
  they become visible. A multipart upload is locked from when it completes. Lock headers on a
  bucket without Object Lock are `400 InvalidRequest`.
- A retained or held **version** cannot be removed (`403 AccessDenied`). Writing the key again or
  deleting it without a `versionId` still succeeds, as in AWS, and leaves the locked version in
  place behind the new version or delete marker.
- A version is removed by renaming an empty tombstone over it, which the metadata cluster refuses
  in the same replicated step if the file is retained or its legal hold changed. A retention or
  hold confirmed before that step holds.
- Legal hold (`ON`/`OFF`, no expiry) needs Object Lock. Retention set with `PutObjectRetention`
  still works without it, as before.
- Directory markers get no default retention and take no lock headers or legal hold.

Locks are enforced by the S3 gateway. A mount or NFS client with access to the filesystem can
change or remove locked files, the version store included (see [`WORM.md`](WORM.md)).

## Object tagging

Up to 10 tags per object; keys of 1–128 characters, unique and case sensitive; values of up to 256
characters; letters, numbers, spaces and `_ . : / = + - @`; keys starting with `aws:` are refused.
A violation is `400 InvalidTag` and changes nothing.

- `x-amz-tagging` (URL encoded, `k1=v1&k2=v2`) on `PutObject` and `CreateMultipartUpload` is
  published with the object, atomically. An overwrite replaces the tags with its own (none if it
  has no header).
- `CopyObject` keeps the source's tags unless `x-amz-tagging-directive: REPLACE`.
- Changing tags changes neither the ETag nor the modification time, and never fails an `If-Match`.
- Tags live in the xattr `user.atlas.s3.tags`: they follow the file through renames, snapshots and
  replication, and a mount can read or change them (a value that isn't a tag list reads as no tags).
- Each version has its own tags.
- Not provided: the `x-amz-tagging-count` header, and anything that acts on tags (policies;
  [Lifecycle rules](#lifecycle) can filter on tags).

## Bucket tagging

`PutBucketTagging` replaces the bucket's tag set, `DeleteBucketTagging` removes it, and
`GetBucketTagging` returns it or `404 NoSuchTagSet`. Up to 50 tags, with the characters and lengths
of [object tags](#object-tagging); a violation is `400 InvalidTag` and changes nothing. An empty tag
set removes the tags.

- The tags are the xattr `user.atlas.s3.bucket.tags` on the filesystem's root, so they belong to the
  filesystem, not to the bucket's name, and every replica sees them.
- One xattr holds at most 64 KiB, so a set near all of AWS's limits at once, in characters of three
  or four bytes, is refused with `InvalidTag`.
- Nothing acts on them: no policy condition, billing or lifecycle rule reads bucket tags.
- Reading needs read access to the bucket; changing them needs write access, so read-only and
  snapshot buckets take no changes.

## Lifecycle

`PutBucketLifecycleConfiguration`, `GetBucketLifecycleConfiguration` and `DeleteBucketLifecycle`
store rules; a separate pass applies them. **The pass is off by default**: without it rules are
stored and returned, and nothing is deleted.

```sh
atlas-native-s3 ... --lifecycle-interval-secs 3600 --lifecycle-dry-run   # log, delete nothing
atlas-native-s3 ... --lifecycle-interval-secs 3600                       # delete
```

In the `atlas-native` chart: `s3.lifecycle.intervalSecs` and `s3.lifecycle.dryRun` (a gateway image
newer than 0.13.7).

**What is destroyed.** `Expiration` in an unversioned bucket, `NoncurrentVersionExpiration` and the
removal of delete markers are permanent. `Expiration` in a bucket with [versioning](#versioning)
enabled destroys nothing: the object becomes a noncurrent version behind a new delete marker.

```sh
aws --endpoint-url http://<service>:9000 s3api put-bucket-lifecycle-configuration \
  --bucket team-share --lifecycle-configuration '{"Rules":[
    {"ID":"scratch","Status":"Enabled","Filter":{"Prefix":"tmp/"},"Expiration":{"Days":7}},
    {"ID":"uploads","Status":"Enabled","Filter":{},
     "AbortIncompleteMultipartUpload":{"DaysAfterInitiation":2}}]}'
```

- **Actions:** `Expiration` with `Days`, `Date` (a midnight UTC) or `ExpiredObjectDeleteMarker`,
  `NoncurrentVersionExpiration`, and `AbortIncompleteMultipartUpload`. As in S3, an age in days is added to the object's time and
  rounded up to the next midnight UTC. A `Date` in the past covers every matching object, including
  ones written afterwards.
- **Filters:** `Prefix`, `Tag`, `ObjectSizeGreaterThan`, `ObjectSizeLessThan`, or `And` of them; the
  rule-level `Prefix` form is accepted. Upload aborts take a prefix only. A rule needs a `Filter` or
  a `Prefix`; `<Filter/>` means the whole bucket. `ExpiredObjectDeleteMarker` takes a prefix only,
  and cannot be combined with `Days` or `Date` (`false` beside them is ignored).
- **Refused, never ignored:** `Transition` and `NoncurrentVersionTransition` (`501`), and unknown
  elements (`400`). A refused document changes nothing. At most 1000 rules and 64 KiB as stored.
- **No transitions.** atlas-native can move cold extents to object storage
  ([`NATIVE_NODE.md`](NATIVE_NODE.md), "Tiering"), but by one cluster-wide age and size policy, with
  reads staying transparent. There is no per-object trigger or storage class for a rule to drive.
- **Who:** reading the rules needs read access to the bucket; changing them needs write access.
  They are the xattr `user.atlas.s3.lifecycle` on the filesystem's root, so they belong to the
  filesystem, not to the bucket's name. Read-only and snapshot buckets take no changes and get no
  passes.

**Versioned buckets.**

- **Current objects** (`Expiration`, versioning enabled) get a delete marker, as `DeleteObject`
  without a `versionId` would give them. Retention-locked and held objects get one too, as in S3:
  the version and its lock stay.
  An overwrite that lands first wins. A retag or an in-place write through a mount that races the
  pass does not stop the marker; the changed file is what is kept as the version.
- **Versioning suspended:** current objects are **not expired**, with a warning. S3 would replace
  the `null` version with a `null` delete marker, destroying it. This gateway does not, and does
  not expire the other current objects there either. The other actions apply.
- **`NoncurrentVersionExpiration`** removes a version once it has been noncurrent for
  `NoncurrentDays` and at least `NewerNoncurrentVersions` (1 to 100; needs a `Filter`) newer
  noncurrent versions exist. Delete markers are not counted among those. Noncurrent delete markers
  expire too, under rules that filter by prefix only. Tag and size filters are judged on the
  version itself.
- **Noncurrent since** is the later of when the next newer version was made and when the version's
  own file last changed. S3 uses the first only, so here retagging, locking or releasing a
  noncurrent version restarts its age.
- **Expired delete markers** (all that is left of a key) are removed by a rule with
  `ExpiredObjectDeleteMarker`, or, as in S3, by one whose `Expiration` age or date the marker has
  reached. A marker that becomes the last one during a pass goes in the next.
- **Left alone:** a key whose newest version is data but which has no current file (removed
  through a mount, or a delete or restore half way), a version whose metadata cannot be read or
  is inconsistent (logged and counted as failed), and directory markers.
- A pass judges a key's versions once. A client that permanently deletes a **noncurrent** version
  while the pass is on that key can leave fewer than `NewerNoncurrentVersions` behind. A change to
  the current object stops the work on the key instead.
- Rules using the new actions cannot be read by an older gateway: its pass applies none of them
  and its `GetBucketLifecycleConfiguration` fails. Upgrade every replica first.

What the pass will not delete:

- **Retention-locked objects and versions.** Each removal is one replicated step in the metadata cluster
  (`POST /v1/fs/{fs}/unlink-if`), which removes the file only if it is the one that was judged,
  unchanged in size and in modification and change times, and not locked at that point by the
  metadata leader's clock. An overwrite, retag or lock that lands first wins.
- **Anything, on a cluster that predates that step.** Until every metadata node is upgraded the
  pass fails and logs it; it never falls back to a plain delete.
- **Anything, if the stored rules can't be read** (damaged, or written by a newer release).
- **Directory markers** (keys ending in `/`).
- **Objects and versions under legal hold** (xattr `user.atlas.s3.hold` other than `OFF`).
- **Anything, if the versioning state can't be read** (the pass fails).

**Age** is the object's `Last-Modified` when the gateway wrote it. For a file written or changed
through NFS or a mount it is the later of the modification and change times, so that `cp -p`,
`rsync -a` or an unpacked archive do not bring in files that are already "old"; changing such a
file's tags or permissions restarts its age. A tool that copies the gateway's own xattr along with
the old modification time (`rsync -aX` from another gateway-written file) defeats this. Copying an
object onto itself does **not** restart its age here, unlike S3.

Any number of replicas may run the pass: each object or version is removed once, and replicas start at random
points within the interval. They do duplicate the walk, so enabling it on one replica is enough.
Every pass lists the whole bucket. A running pass stops at its next object once the rules change or
are deleted, or the gateway shuts down; a removal already sent is not undone. Ages are judged by
the gateway's clock, so keep it synchronised. The pass logs each object it removes (with the rule)
and a summary. Passes are counted in the [metrics](#metrics); there is no `x-amz-expiration`
response header.

## Access control

- Each access key may use every bucket, or only the ones in its `buckets` list, and may be
  `read_only`. Anything else is `AccessDenied`; an unknown bucket is `NoSuchBucket`.
- **S3 keys bypass POSIX permissions.** The gateway acts with full access to the filesystems it
  serves; mode bits and POSIX ACLs on files apply to mounts and NFS, not to S3 requests. Files and
  directories it creates are owned by `s3.uid`/`s3.gid` (default root) with modes 0644 and 0755.
  Grant a key a filesystem only if its holder may read and change everything in it.
- Secret keys never appear in logs, errors or API responses; a malformed key file is reported by
  line number only.
- Optional per-key and per-bucket policies, temporary credentials from an OIDC token and a request
  audit log: [`NATIVE_S3_ACCESS.md`](NATIVE_S3_ACCESS.md). With a policy, bucket policies are
  supported in part and are set in the gateway's file, not over S3.

## S3 over RDMA (protocol only, no transport)

**The gateway cannot move data over RDMA.** It has no transport (no cuObject, NIXL or verbs code),
and no flag, setting or build feature that adds one. What exists is the transport-independent half:
the negotiation, a trait a transport implements (`atlas_native_s3::rdma::ObjectTransfer`), and the
GET and PUT paths over it, tested with an in-memory fake that is part of the tests only.

What a gateway does today with `x-amz-rdma-token`, so that a client with RDMA enabled stays safe:

| Request | Answer |
|---|---|
| Any request with a token that is not among its signed headers | `403 AccessDenied` |
| `PutObject`, `UploadPart` | `501 NotImplemented` with `x-amz-rdma-reply: 501`; nothing is stored. Send the data in the body, without the token. |
| `GetObject` | The object over HTTP as usual (200 or 206), with `x-amz-rdma-reply: 501`. |

Before this, the token was ignored, so an empty-body RDMA PUT stored an empty object over the key,
unless it carried a checksum of the data (which then failed with `BadDigest`).

The header names are those of NVIDIA's
[cuObject documentation](https://docs.nvidia.com/gpudirect-storage/cuobject/technical-specifications-and-protocols.html).
The reply values and fallback rules follow a draft "S3 RDMA Protocol Specification", not a
published AWS standard; vendors differ (some answer a declined GET with an error instead).
`x-amz-rdma-bytes-transferred` is a vendor convention. No client has been run against this.

With a transport (only possible by writing code that calls `Gateway::with_object_transfer`):

- The token must be among the request's signed headers (`403` otherwise). It is never logged or
  echoed.
- Encrypted data does not move over RDMA: a PUT that asks for encryption is declined (`501`), and an
  encrypted object is returned over HTTP with `x-amz-rdma-reply: 501`.
- Signature, the key's grant, read-only buckets, write conditions and retention are checked before
  the client's memory is touched. Conditions and retention are judged again at publish, and the
  object still appears by rename.
- `PutObject` needs an `x-amz-checksum-*` header, verified over the received bytes before publish
  (`Content-MD5` too, if sent). The body must be empty, the size is that of the client's memory
  (1 byte to 5 GiB), and keys ending in `/` are refused.
- A GET, ranged or not, is written from the start of the client's memory, which must hold it. It
  answers with an empty body, `x-amz-rdma-reply` `200` or `206`. If the transfer fails, the answer
  is an error and the memory may hold part of the object.
- Data moves in 4 MiB chunks. An abandoned request stops after the chunk in progress; an upload
  publishes nothing and its temporary file is removed.
- Not implemented: multipart parts over RDMA.

## Event notifications

The gateway can POST a record to a webhook when an S3 request creates or removes an object. It is
off unless `--notifications-file` (chart: `s3.notifications.existingSecret`) is set.

```json
{
  "destinations": [
    {
      "id": "ingest",
      "url": "https://hooks.example.com/s3",
      "bucket": "team-share",
      "events": ["s3:ObjectCreated:*"],
      "prefix": "incoming/",
      "suffix": ".parquet",
      "secret": "<16-256 bytes>"
    }
  ],
  "queue_capacity": 1000,
  "max_attempts": 8,
  "timeout_secs": 10
}
```

```sh
kubectl -n atlas-native create secret generic atlas-s3-notifications --from-file=notifications.json
```

**Destinations come only from this file.** `PutBucketNotificationConfiguration` is not
implemented, so no S3 request can add or change a URL. Redirects are not followed, proxy
environment variables are ignored, the URL may not carry a user or password, and `http://` needs
`"allow_http": true` on that destination. The gateway does not restrict which addresses a listed
name resolves to: list only hosts you trust. Webhook certificates are checked against the system
trust store. The file is read at startup; restart the gateway to apply a change.

Events: `s3:ObjectCreated:Put`, `:Copy`, `:CompleteMultipartUpload`, `s3:ObjectRemoved:Delete`, and
the `*` of either family. Tagging and retention changes send nothing.

**The request** is one record in the layout AWS documents for S3 event notifications (version 2.1),
with these differences: `eventSource` is `atlas:s3`, `awsRegion` is empty, there is no
`requestParameters` or `ownerIdentity`, and `x-amz-request-id` is the delivery id, not the S3
request's. The object key is form encoded (a space is `+`).

| Header | Value |
|---|---|
| `x-atlas-delivery` | The same on every attempt at one event: use it to discard duplicates |
| `x-atlas-timestamp` | Unix seconds of this attempt |
| `x-atlas-signature` | `sha256=` and the hex HMAC-SHA256, keyed with `secret`, of `<timestamp>.<delivery>.<raw body>` |

A receiver should compute the signature over the raw bytes, compare it in constant time and refuse
timestamps far from its own clock.

**Delivery is best effort. Do not use it where a missed event matters** without also reconciling
against a listing.

- An S3 request never waits for a webhook. Each destination has a queue of `queue_capacity` events
  in memory; when it is full, new events are dropped.
- A `2xx` answer is success. A timeout, connection error, `408`, `425`, `429` or `5xx` is retried
  after 1, 2, 4, ... seconds (at most 60) until `max_attempts`, then dropped. Other answers,
  redirects included, drop the event at once. With the defaults an outage of about two minutes is
  ridden out for the oldest event.
- Queues are not persisted. A crash loses them; a clean shutdown gives them 10 s.
- A webhook can receive an event twice (its answer was lost, say).
- Each gateway replica sends one event at a time to a destination, in the order it queued them, so
  a slow webhook delays everything behind it. There is no order across replicas; the `sequencer`
  is the replica's wall clock and only roughly orders events for a key.
- Only changes made through S3 are reported. Writes and deletes through FUSE, NFS, SMB or
  replication are not.
- Deleting a key that does not exist sends nothing. The gateway looks before it deletes, so
  requests racing on one key can produce a missing or extra `ObjectRemoved` event.
- Drops are logged with the destination id (queue overflow: the first, then every hundredth).
  They are counted in the [metrics](#metrics).

## Metrics

Off by default. `--metrics-listen <address:port>` (or `ATLAS_NATIVE_S3_METRICS_LISTEN`; chart:
`s3.metrics.enabled`) serves Prometheus text at `GET /metrics` on a listener of its own, never on
the S3 port. It is plain HTTP without authentication: bind it where only Prometheus can reach it.
The chart puts it behind a separate ClusterIP Service, but any pod that can reach the gateway pods
can read it unless a NetworkPolicy says otherwise.

| Metric | Labels | Meaning |
|---|---|---|
| `atlas_s3_requests_total` | `operation`, `status` | Requests. `status` is `2xx` ... `5xx`, or `aborted` (the client left first). `operation` is `unknown` when refused before one was established (a bad signature, say). |
| `atlas_s3_request_duration_seconds` | `operation` | Histogram, up to the response headers: a download's transfer time is not in it. |
| `atlas_s3_request_bytes_total` | | Request body bytes read, as sent (chunk framing included). |
| `atlas_s3_response_bytes_total` | | Response body bytes handed to connections. |
| `atlas_s3_direct_read_fallbacks_total`, `atlas_s3_direct_write_fallbacks_total` | `bucket` | Direct I/O that went through the metadata leader instead. |
| `atlas_s3_direct_writes_total` | `bucket` | Runs of extents written straight to the data nodes. |
| `atlas_s3_lifecycle_passes_total` | `bucket`, `result` | `ok`, `failed` or `panicked`. All lifecycle series need `--lifecycle-interval-secs`. |
| `atlas_s3_lifecycle_actions_total` | `bucket`, `action` | What completed passes did (`failed`: objects they could not remove). |
| `atlas_s3_lifecycle_expired_bytes_total` | `bucket` | Bytes of expired objects and versions. |
| `atlas_s3_lifecycle_last_success_timestamp_seconds` | `bucket` | 0 until a pass succeeds. |
| `atlas_s3_lifecycle_dry_run` | | 1 under `--lifecycle-dry-run`: actions and bytes are what would happen. |
| `atlas_s3_notifications_queued` | `destination`, `bucket` | Waiting, not counting the event being sent. |
| `atlas_s3_notifications_delivered_total`, `atlas_s3_notifications_dropped_total` | `destination`, `bucket` | Accepted by the webhook; lost to a full queue or given up. |
| `atlas_s3_audit_write_failures_total` | | Lost audit records; present with `--audit-log`. |

Counters are per gateway process and start again at zero when it restarts. No label holds an object
key, access key, path, address or URL.

## Replication

For a second copy on another atlas-native cluster use
[asynchronous replication](NATIVE_REPLICATION.md). It replicates the filesystem behind a bucket,
objects, metadata and tags included, from snapshots, whichever protocol wrote them.

Replication to another S3 endpoint is **not provided**. Driving it from the event queue above would
silently lose objects on a crash or a long outage and would miss everything written through mounts
or NFS. Doing it reliably needs a job that works from snapshot differences and records its
progress, which does not exist yet. Meanwhile a scheduled `aws s3 sync` or `rclone sync` from the
gateway (a snapshot bucket gives a consistent source) covers periodic copies.

## Errors that come from being a filesystem

| Situation | Response |
|---|---|
| `a/b` exists as a file and a PUT targets `a/b/c` (or the reverse: `a/b` is a directory) | 409 `ObjectConflict` |
| Key with an empty segment (`a//b`), a `.` or `..` segment, a segment over 255 bytes, NUL, or a segment starting with `.atlas_`; key over 1024 bytes | 400 `InvalidArgument` |
| Filesystem quota exhausted | 507 `QuotaExceeded` (the partial object is removed) |
| Body sent with a key ending in `/` | 400 `InvalidArgument` |

S3 over RDMA is not supported. `PutObject` and `UploadPart` with `x-amz-rdma-token` are refused
with 501 and `x-amz-rdma-reply: 501`, and nothing is stored.

## Limits

- **Completing a multipart upload copies the parts** into the final object, so every byte is
  written twice and completion takes time in proportion to the object's size. In an unversioned
  bucket s3s keeps the connection alive with whitespace until it's done (the response is a 200
  whose body reports success or the error, as S3 does). A completion keeps running if the client
  disconnects. Parts count against the filesystem's quota until the upload completes or is
  aborted.
- **In a versioned bucket a completion sends nothing until it is done**, because
  `x-amz-version-id` is a header. For large objects, raise the client's read timeout (60 s by
  default in the AWS CLI and SDKs) and any proxy's idle timeout. A client that gives up does not
  stop the completion; its retry gets `NoSuchUpload` if the first has finished, and if it is still
  running can write a second version with the same content.
- A completion that reads the versioning state just before versioning is first enabled can write a
  version without naming it in a header.
- `ListObjectVersions` reads the list of every key that has history for each page, so it slows
  as that number grows.
- A removal of the latest version that races a new delete marker for the same key can leave the
  object visible above the marker. A removal that stops half way (gateway killed) can leave a
  version listed; remove it again. If restoring a version is impossible because a file now holds
  one of its key's directories, it stays noncurrent.
- A write that reads the bucket's versioning state just before it is first enabled can still
  replace an object without keeping it.
- **Abandoned multipart uploads stay** until aborted, by a client or by a [lifecycle rule](#lifecycle)
  with the lifecycle pass switched on. `ListMultipartUploads` finds them.
- Retention is enforced atomically only against writes that publish by rename (`PutObject`, a copy
  to another key, multipart completion), and only once every metadata node is upgraded. Otherwise:
  - A `DeleteObject` (or `DeleteObjects` entry) without a [condition](#conditional-deletes) racing
    the `PutObjectRetention` that locks its object can still delete it.
  - Two concurrent `PutObjectRetention` calls can leave the earlier date.
  - A directory marker's lock is checked before, not with, a change to or removal of the marker,
    including the pruning of directories a delete leaves empty.
  - A copy of an object onto itself checks the lock before it rewrites the headers and tags.
  - If the object also has a hard link made through a mount, a `PutObjectRetention` racing an
    overwrite of the key can lock the replaced file, which the link keeps alive, and still answer
    `200`, leaving the new object unlocked. Read the retention back after setting it.
- A `GET` or `HEAD` that races an overwrite of the same key can fail (`NoSuchKey`, or a broken
  response body): the replaced file is removed, not kept open for readers. Retry it.
- Copying an object onto itself rewrites its headers and tags in place, in separate steps.
- One bucket per filesystem; objects can't be larger than the filesystem allows, and a key's
  directories are real directories (see the table above).
- Virtual-hosted-style addressing (`s3.domains`, `--domain` on the binary) is implemented. The lab runs used
  path-style requests, except one on 2026-11-08: `deploy/native/s3-pattern-probe.py` sent `PUT`, `HEAD`, ranged `GET`,
  `ListObjectsV2`, multipart and `DELETE` with `Host: <bucket>.<domain>:<port>` to a plain-process gateway started with
  `--domain`, and all passed ([AI_STORAGE_RECIPES.md](AI_STORAGE_RECIPES.md)). Not verified: the Helm chart's `s3.domains`,
  wildcard DNS, HTTPS, or an AWS SDK or CRT client in this mode.
- Throughput is bounded by the gateway pod's cluster client: reads are fetched in 4 MiB chunks and
  writes go through the client's write-back path, as for a FUSE mount. Without the
  [direct options](#direct-reads-and-writes-off-by-default) all of it passes through the leader.

## Verification

`scripts/s3bench.py` benchmarks PUT and GET and compares gateway configurations on a local cluster
([NATIVE_HWBENCH](NATIVE_HWBENCH.md#s3-gateway-scriptss3benchpy)); it makes no performance claim.

Notifications are tested by the unit tests in `src/notify.rs` and by `tests/notify.rs`, which runs
the gateway against an in-process cluster and a local plain-HTTP receiver. They have not been run
against a real webhook over HTTPS or deployed with the chart.

Integration tests (`crates/atlas-native-s3/tests/s3.rs`) run the gateway against an in-process
3-metadata, 3-data-node cluster: signed and unsigned access, per-key grants, a 12 MiB multipart
upload, listing order and paging across delimiters and prefixes, headers, ranges, copies,
conditional requests, conflicts and refused keys, directory pruning, files written through the
filesystem client served as objects, and read-only buckets. For conditional writes: two gateways
with their own cluster sessions racing creates (one winner per key), an `If-Match` counter with no
lost increment and racing multipart completions; retention locks against concurrent writers; the
behaviour against a cluster that refuses the compare-and-swap (through a proxy standing in for an
older node, not an older binary); and tagging with its limits. `tests/conditional_delete.rs`
covers conditional deletes (unversioned, enabled, suspended, locks, batches, two gateways racing
writes, a change forced between the judgement and the removal through a proxy, and a proxied
cluster without the command) and bucket tagging with its policy actions. The metadata capability gate and the
retry of an applied rename are tested in `crates/atlas-native/tests/conditional_rename.rs`.

With direct reads and writes on, the same in-process cluster checks that PUT and multipart objects
read back the same directly and through the leader, with the same ETags; conditional writes,
retention, a wrong `Content-MD5`, a quota and a disconnected upload; and fallback without a grant
key and with the data nodes unreachable. These tests use plaintext data nodes; direct I/O over
mTLS is covered by the client's tests, not through the gateway, and RDMA not through the gateway at
all. The chart values are render-tested only (`scripts/helm-native-s3-direct-check.sh`).

Lifecycle (`tests/lifecycle/mod.rs`, run as part of `s3.rs`): the configuration calls and refusals,
passes judged at chosen times (boundaries are unit tests in `src/lifecycle.rs`), dry runs,
retention locks, foreign files with old modification times, stale or locked removals, two gateways
passing at once, upload aborts, and a proxy standing in for a cluster without the conditional
unlink. For versioned buckets: delete markers from expiry, noncurrent age and count with retention
and legal hold, expired delete markers, unreadable version metadata, and passes running beside
writes and restores. Not tested: the `atlas-native-s3` binary's timer and flags, a rolling upgrade with real older
binaries, or a large bucket.

On 2026-11-28 `deploy/native/s3-conditional-check.sh` passed 43 of 43 checks with aws-cli 2.42.5 on the
lab host: conditional puts and multipart completion, three rounds of 8 concurrent creates through two
gateways (one winner each), tagging, a multipart `aws s3 cp` keeping tags, and retention. The cluster
was three metadata and three data nodes as plain processes in one container (debug build), with the
two gateways beside them; not the Helm chart, separate hosts or an upgrade from an older release.

Verified on the lab k3s (single node, one data node on the host's shared HDD) through the Helm
chart with two gateway replicas and aws-cli 2.37:

- A 200 MiB multipart upload (aws-cli's default 8 MiB parts) downloaded with the same SHA-256; the
  ETag carries the part count. `aws s3 sync` of a tree, then recursive, delimited and paged
  listings; headers and user metadata, ranges, server-side copies, `ObjectConflict`, 404s.
- A read-only key reads but can't write, sees only its bucket, and gets `AccessDenied` elsewhere;
  a wrong secret gets `SignatureDoesNotMatch`; a read-only bucket refuses writes and serves the same
  files. Presigned GET URLs work and stop working once altered.
- A 100 MiB upload into a filesystem with a 64 MiB quota fails with `QuotaExceeded`, leaving no
  object and no upload behind.
- One multipart upload created on one replica, parts uploaded to both, and listed and completed on
  the other, reads back intact.
- A snapshot bucket lists the snapshot's objects, refuses writes, and still serves an object
  deleted from the live bucket afterwards.
- Conditional requests: `If-None-Match` with the current ETag gets 304, a wrong `If-Match` 412, a
  wrong `x-amz-copy-source-if-match` 412.
- With `s3.tls` (a self-signed certificate for the Service name, trusted through
  `AWS_CA_BUNDLE`), a 20 MiB upload and download round-trip over HTTPS; plain HTTP to the port is
  refused.
- `aws s3 rm --recursive` removes the emptied directories; bucket creation dates stay fixed across
  writes; neither secret key nor any request signature appears in the gateway logs.

Throughput on this lab is bound by the shared HDD (the storage engine alone writes 4–6 MiB/s
there, see `NATIVE_FS.md`), so these numbers measure the disk, not the gateway: 200 MiB uploaded
in 32–71 s and downloaded in 1.5–5.4 s across two runs; a 64 MiB single PUT took 4.2 s, the same
64 MiB as a multipart upload 8.0 s (completion writes it again). There are no NVMe numbers yet.

<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# atlas-native S3: policies, temporary credentials, audit log

Three optional additions to the S3 gateway ([`NATIVE_S3.md`](NATIVE_S3.md)), all off by default:

| Flag of `atlas-native-s3` | What it adds |
|---|---|
| `--iam-file <json>` | Access policies for keys and buckets; OIDC roles |
| `--sts-key-file <file>` | The signing key of temporary credentials (needed with `oidc`) |
| `--audit-log <path or ->` | One JSON record per request |

In the `atlas-native` Helm chart (a gateway image newer than 0.13.7): `s3.iam.existingSecret` (a
Secret with `iam.json`, plus any `jwks_file` or `ca_file` it names by a relative path),
`s3.sts.existingSecret` (a Secret with `sts.key`) and `s3.auditLog.enabled` (standard output).

## Policies

A policy can only **narrow** what a key may do. The key's `buckets` and `read_only` in the
credentials file are checked as before; a policy can refuse what they allow and can never add to it.

```json
{
  "keys": {
    "team-reader": { "Version": "2012-10-17", "Statement": [
      { "Effect": "Allow", "Action": ["s3:GetObject", "s3:ListBucket"],
        "Resource": ["arn:aws:s3:::team-share", "arn:aws:s3:::team-share/*"] },
      { "Effect": "Deny", "Action": "s3:GetObject",
        "Resource": "arn:aws:s3:::team-share/payroll/*" }
    ] }
  },
  "buckets": {
    "team-share": { "Statement": [
      { "Effect": "Allow", "Principal": "*", "Action": "s3:*", "Resource": "*" },
      { "Effect": "Deny", "Principal": "*", "Action": "s3:*", "Resource": "*",
        "Condition": { "NotIpAddress": { "aws:SourceIp": "10.0.0.0/8" } } }
    ] }
  }
}
```

The file is read at start. A key or bucket it names that is not configured, or anything in it the
gateway does not understand, stops the start.

### How a request is decided

1. The signature, then the key's grant (`buckets`, `read_only`), as without policies.
2. If the key (or role) has a policy, a statement must `Allow` the request and none may `Deny` it.
3. If the bucket has a policy, the same, separately.

A key and bucket without a policy behave exactly as before.

**Difference from AWS:** a bucket policy here is a filter, not a grant. Once a bucket has one, only
what it allows gets through, for every caller. To only deny some things, add an `Allow` for `"*"`
as in the example.

### Language

- `Version` (optional, `2012-10-17`), `Id`, `Sid`, `Statement` (a list), `Effect`, `Action`,
  `Resource`, `Condition`, and in bucket policies `Principal`.
- `Principal`: `"*"` or `{"AWS": [...]}` naming access keys, or `role:<name>`.
- `Resource`: `"*"` or `arn:aws:s3:::<bucket>[/<key>]`; `*` and `?` are wildcards, and `*` also
  matches `/`. A bucket policy's resources must be within its bucket.
- `Action`: names from the table below, with wildcards, without case. A pattern matching none of
  them is an error, so a misspelled `Deny` cannot be silently void.
- Not supported, and refused at start: `NotAction`, `NotResource`, `NotPrincipal`, policy variables
  (`${...}`), other condition operators or keys, `...IfExists` and `ForAllValues` forms.

| Condition operator | Keys |
|---|---|
| `StringEquals`, `StringNotEquals`, `StringLike`, `StringNotLike` | `aws:username` (the access key or `role:<name>`), `s3:prefix` |
| `IpAddress`, `NotIpAddress` | `aws:SourceIp` |
| `Bool` | `aws:SecureTransport` |

All conditions of a statement must hold; several values of one key are alternatives. When a request
has no value for a key, the condition holds in a `Deny` and fails in an `Allow`, also for the
negated operators (stricter than AWS). `s3:prefix` has a value only for listings, where no prefix
counts as the empty string.

`aws:SourceIp` is the address of the TCP peer and `aws:SecureTransport` says whether that
connection is the gateway's own TLS. Behind a proxy or a load balancer that does not preserve the
client address, both describe the proxy. `X-Forwarded-For` is not read.

### Actions

| Operation | Action (on) |
|---|---|
| `ListBuckets` | `s3:ListAllMyBuckets` (`*`; bucket policies do not apply) |
| `HeadBucket`, `ListObjects`, `ListObjectsV2` | `s3:ListBucket` (bucket) |
| `GetBucketLocation`, `CreateBucket`, `DeleteBucket` | `s3:GetBucketLocation`, `s3:CreateBucket`, `s3:DeleteBucket` (bucket) |
| `ListObjectVersions` | `s3:ListBucketVersions` (bucket) |
| `ListMultipartUploads` | `s3:ListBucketMultipartUploads` (bucket) |
| `GetObject`, `HeadObject` | `s3:GetObject` |
| `PutObject`, `CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload` | `s3:PutObject` |
| `CopyObject`, `UploadPartCopy` | `s3:GetObject` on the source and `s3:PutObject` on the target |
| `DeleteObject`, `DeleteObjects` (each key separately) | `s3:DeleteObject` |
| `DeleteObject`, `DeleteObjects` entry with an [ETag condition](NATIVE_S3.md#conditional-deletes) other than `*` | also `s3:GetObject` |
| `GetBucketTagging` (bucket) | `s3:GetBucketTagging` |
| `PutBucketTagging`, `DeleteBucketTagging` (bucket) | `s3:PutBucketTagging` |
| `AbortMultipartUpload`, `ListParts` | `s3:AbortMultipartUpload`, `s3:ListMultipartUploadParts` |
| `Get`/`Put`/`DeleteObjectTagging` | `s3:GetObjectTagging`, `s3:PutObjectTagging`, `s3:DeleteObjectTagging` |
| `x-amz-tagging` header on an upload or copy | also `s3:PutObjectTagging` |
| `Get`/`PutObjectRetention`, with or without `versionId` | `s3:GetObjectRetention`, `s3:PutObjectRetention` |
| `Get`/`PutObjectLegalHold`, with or without `versionId` | `s3:GetObjectLegalHold`, `s3:PutObjectLegalHold` |
| `x-amz-object-lock-mode` or `-retain-until-date` header on an upload or copy | also `s3:PutObjectRetention` |
| `x-amz-object-lock-legal-hold` header (`ON` or `OFF`) on an upload or copy | also `s3:PutObjectLegalHold` |
| `Get`/`PutBucketVersioning` (bucket) | `s3:GetBucketVersioning`, `s3:PutBucketVersioning` |
| `Get`/`PutObjectLockConfiguration` (bucket) | `s3:GetBucketObjectLockConfiguration`, `s3:PutBucketObjectLockConfiguration` |
| `GetBucketEncryption` (bucket) | `s3:GetEncryptionConfiguration` |
| `PutBucketEncryption`, `DeleteBucketEncryption` (bucket) | `s3:PutEncryptionConfiguration` |
| `GetBucketLifecycleConfiguration` (bucket) | `s3:GetLifecycleConfiguration` |
| `PutBucketLifecycleConfiguration`, `DeleteBucketLifecycle` (bucket) | `s3:PutLifecycleConfiguration` |

Anything else is refused when a policy applies. That includes browser form uploads (`POST` of a
`multipart/form-data` to a bucket), whose key is in the form.

### Versions

A request that names a version (`versionId`, a copy source with one, a `DeleteObjects` entry with
one) needs the action on versions. This includes the id of the current version, and `null`.

| Request naming a version | Needs `Allow` of | Also refused by a `Deny` of |
|---|---|---|
| `GetObject`, `HeadObject`, the source of a copy | `s3:GetObjectVersion` | `s3:GetObject` |
| `DeleteObject`, a `DeleteObjects` entry | `s3:DeleteObjectVersion` | `s3:DeleteObject` |
| `Get`/`Put`/`DeleteObjectTagging` | `s3:GetObjectVersionTagging`, `s3:PutObjectVersionTagging`, `s3:DeleteObjectVersionTagging` | `s3:GetObjectTagging`, `s3:PutObjectTagging`, `s3:DeleteObjectTagging` |
| `ListObjectVersions` (all of it) | `s3:ListBucketVersions` | `s3:ListBucket` |

An `Allow` of `s3:GetObject` or `s3:DeleteObject` by name reaches no version. Patterns match as in
AWS, so `s3:*`, `s3:Get*`, `s3:GetObject*` or `s3:Delete*` do include the version actions, and `s3:*`
and `s3:Put*` include changing versioning, Object Lock, lifecycle rules and default encryption
(removing it too). **Check such patterns
when upgrading:** earlier releases refused these requests under any policy.

Any other operation sent with `versionId` is refused.

### Stricter than AWS

- The last column above: in AWS a `Deny` of `s3:GetObject` leaves `?versionId=` reads open.
- Lifecycle rules delete objects, versions and unfinished uploads without asking any policy. So
  `s3:PutLifecycleConfiguration` is refused to a caller for whom a `Deny` of `s3:DeleteObject`,
  `s3:DeleteObjectVersion` or `s3:AbortMultipartUpload` could match any object of the bucket,
  whatever the rules say.
- In the same way, `s3:PutBucketObjectLockConfiguration` (which can set a default retention) is
  refused where a `Deny` of `s3:PutObjectRetention` could match.

In both, "could match" counts the statement's principal and conditions for this request, in the
key's or role's policy and in the bucket's. Use a key without such a `Deny` to change the setting.

As in AWS, suspending versioning lets later writes and deletes destroy the `null` version with only
`s3:PutObject` or `s3:DeleteObject`, and a bucket's default retention applies to writers who may not
set retention themselves.

### What policies do not cover

- They apply to S3 requests only. NFS, SMB, FUSE and CSI clients see the same files without them.
- They are about key names. A hard link or symbolic link made through a mount can give a file a
  second name, and two buckets over one filesystem need their policies separately.
- Listing a bucket shows the names of objects the caller may not read, as in AWS. A `Deny` on a
  listing `s3:prefix` does not hide names from a listing with a shorter prefix; allow the wanted
  prefixes instead of denying the others.
- A copy that keeps the source's tags needs no tagging permission.

## Temporary credentials (OIDC)

The gateway answers the STS call `AssumeRoleWithWebIdentity` at `POST /`, so a workload with an
OpenID Connect token (a Kubernetes service account, a CI job, a user of an identity provider) can
get short-lived keys instead of holding a static one.

```json
{
  "oidc": {
    "providers": [
      { "issuer": "https://idp.example.com/realms/ci", "audiences": ["atlas-s3"],
        "jwks_uri": "https://idp.example.com/realms/ci/protocol/openid-connect/certs",
        "algorithms": ["RS256"] }
    ],
    "roles": {
      "ci": {
        "issuer": "https://idp.example.com/realms/ci",
        "claims": { "sub": "repo:acme/app:*" },
        "buckets": ["team-share"],
        "max_session_seconds": 3600,
        "policy": { "Statement": [
          { "Effect": "Allow", "Action": ["s3:GetObject", "s3:PutObject"],
            "Resource": "arn:aws:s3:::team-share/ci/*" }
        ] }
      }
    }
  }
}
```

```sh
head -c 48 /dev/urandom > sts.key      # one key, the same on every replica
atlas-native-s3 ... --iam-file iam.json --sts-key-file sts.key

aws sts assume-role-with-web-identity --endpoint-url https://s3.example.com \
  --role-arn arn:aws:iam::atlas:role/ci --role-session-name build-1 \
  --web-identity-token file://token.jwt
```

**Provider:** `issuer` and `audiences` must match the token's `iss` and `aud`. Keys come from
`jwks_file` (re-read on every exchange) or `jwks_uri` (`https`, or `http` to this host; no redirects;
cached 5 minutes, fetched again for an unknown key id at most every 30 s; `ca_file` adds a private
CA). The gateway does not do OpenID discovery: give the key set's URL. `algorithms` defaults to
`["RS256"]`; `RS*`, `PS*`, `ES256`, `ES384` and `EdDSA` can be listed, `HS*` and `none` never.

**Role:** `issuer` picks the provider. `claims` is required: each named claim must be present and
match one of its patterns (`*`, `?`); for a list claim such as `groups`, one element must. A pattern
of only `*` is refused. `policy` is required; `buckets` and `read_only` work as for a static key.
`max_session_seconds` is 900–43200, default 3600.

**A token is accepted only if** its signature verifies with a key of the role's issuer, its
algorithm is listed, `iss`, `aud`, `exp` and `sub` are present and right, it has not expired and its
`nbf`, if any, has passed (60 s of clock skew), and the role's claims match. A token can be
exchanged more than once until it expires, and the credentials may outlive it, as in AWS.

The answer holds `AccessKeyId`, `SecretAccessKey`, `SessionToken` and `Expiration`; all four are
needed. `DurationSeconds` defaults to 3600. Session policies (`Policy`, `PolicyArns`), `ProviderId`
and other STS actions are refused.

**Revoking:** credentials are stateless, so none can be revoked alone. Removing a role, or changing
its policy, takes effect for credentials already issued when the gateway restarts with the new file.
Changing the signing key invalidates every temporary credential. Treat the signing key like the
static secret keys: whoever holds it can make credentials for any role.

## Audit log

`--audit-log /var/log/atlas-s3/audit.jsonl` (or `-` for standard output; the gateway's own log goes
to standard error) writes one line per request:

```json
{"time":"2026-12-29T10:00:00Z","request_id":"6f1c...","source_ip":"10.0.4.7","method":"GET","path":"/team-share/payroll/a.csv","principal":"team-reader","operation":"GetObject","bucket":"team-share","key":"payroll/a.csv","status":403,"result":"denied","reason":"denied by the caller's policy"}
```

| Field | Meaning |
|---|---|
| `principal` | Access key, or `role:<name>`. Absent when the signature was not verified |
| `session` | The temporary access key id, used or issued |
| `subject`, `issuer` | The token's, when credentials are issued |
| `operation`, `bucket`, `key`, `prefix`, `copy_source` | What was asked |
| `objects` | Each key of a `DeleteObjects` and its `result`, with `version_id` and `delete_marker` as below |
| `version_id` | The version the request named (also when refused) or, if it named none, the one written or read, or the delete marker made |
| `delete_marker` | `true` when a delete made a delete marker, `version_id`; otherwise absent |
| `copy_source_version_id` | The version copied from, by a copy from a versioned bucket |
| `status`, `result` | HTTP status; `allowed`, `denied` (401/403), `error`, or `aborted` (the connection closed first) |
| `reason` | Why a policy or a token exchange refused |

Records never hold secret keys, signatures, tokens, headers or query strings; from the query and
headers only version ids are taken, and only values shaped like one (`null` or 32 hex characters).
They do hold object keys, which may be sensitive themselves.

A delete with a `version_id` and no `delete_marker` asked to remove that version or delete marker
for good; it succeeds also when there is no such version. A delete with neither was made in an
unversioned bucket, or failed.

Limits:

- The status is that of the response's start. A `CompleteMultipartUpload` in an unversioned bucket
  that fails late reports the error inside a `200` and is logged as `allowed`; a `GET` whose body
  breaks off is too.
- A record names a version only if the request did or the response arrived: an `aborted` delete or
  write may have made one that no record names. Lifecycle removals are not requests and are not in
  the audit log.
- A request rejected before authorization (bad signature, malformed) has no `principal` or
  `operation`, only `method`, `path`, `source_ip` and `status`.
- If a record cannot be written the request is still served, and the gateway logs
  `audit record lost`. Records are not signed or chained, and the gateway does not rotate the file
  (it appends, so rotate with `copytruncate`).

## Verification

Unit tests cover the policy language (denials, conditions, everything refused at load). Integration
tests (`crates/atlas-native-s3/tests/s3_access/`) run the gateway over HTTP against an in-process
cluster: grants without policies, denials through every route to an object, the token checks with
tokens signed for the test, temporary credentials on two replicas, and the audit records. Not run
against a real identity provider, with an AWS SDK or CLI, over TLS, or on a deployed cluster.

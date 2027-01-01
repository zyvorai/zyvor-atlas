<!-- Copyright (c) 2027 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Server-side encryption in the S3 gateway

The [S3 gateway](NATIVE_S3.md) can encrypt objects before it stores them: **SSE-S3**, under keys
the operator configures, and **SSE-C**, under a key the client sends with each request. Both are
off by default. Without them, objects are stored as before. A bucket can also
[encrypt by default](#default-bucket-encryption) with SSE-S3.

> **Mounts and NFS see ciphertext.** An encrypted object is an encrypted file. FUSE, CSI and NFS
> clients, snapshots and replicas all get the encrypted bytes; only the gateway decrypts. Do not
> encrypt objects that something needs to read as files.

## Turn it on

SSE-S3 needs one source of keys: a local key file, or [HashiCorp Vault](#keys-in-vault-transit).
With a key file:

```sh
printf '{"active":"k1","keys":{"k1":"%s"}}\n' "$(openssl rand -hex 32)" > sse-keys.json
chmod 600 sse-keys.json
atlas-native-s3 ... --sse-s3-key-file sse-keys.json
```

SSE-C needs the gateway to terminate TLS itself:

```sh
atlas-native-s3 ... --sse-c --tls-cert tls.crt --tls-key tls.key
```

A request with customer-key headers over plain HTTP is refused (`400 InvalidRequest`). Forwarding
headers are not trusted, so TLS that ends at a proxy or ingress does not count. A client that sends
such a request has already sent its key in the clear: treat that key as exposed.

In the `atlas-native` Helm chart (a gateway image newer than 0.13.7): `s3.sse.s3.existingSecret`
names a Secret with the key file as `sse-keys.json`; `s3.sse.customerKeys: true` turns on SSE-C and
needs `s3.tls.existingSecret`.

**Before turning either on, upgrade every gateway replica of the bucket.** A gateway from before
this feature serves an encrypted object's ciphertext as its content, and completes an encrypted
multipart upload wrongly. For the same reason, do not downgrade a gateway once a bucket holds
encrypted objects. A gateway that has the feature but not the keys refuses them
(`403 InvalidObjectState`).

## Use it

```sh
aws s3 cp model.bin s3://team-share/model.bin --sse AES256
aws s3 cp model.bin s3://team-share/model.bin --sse-c AES256 --sse-c-key fileb://my.key
```

| Request | With the header | Without |
|---|---|---|
| `PutObject`, `CreateMultipartUpload` | Encrypted | SSE-S3 if the bucket [encrypts by default](#default-bucket-encryption), else stored in the clear |
| `GetObject`, `HeadObject` | SSE-C: required | SSE-S3: decrypted |
| `UploadPart`, `UploadPartCopy` | SSE-C: the upload's key, required | SSE-S3 follows the upload |
| `CompleteMultipartUpload` | SSE-C: optional, checked if sent | |
| `CopyObject` of an encrypted object | Stored as asked | SSE-S3 if the gateway offers it, else refused |

- A request for encryption the gateway does not offer, or for SSE-KMS, is `501 NotImplemented`. It
  is never stored in the clear instead.
- A copy of an encrypted object is never stored in the clear. `UploadPartCopy` from an encrypted
  object into an unencrypted upload is refused.
- A copy of an object onto itself may change its metadata, not its encryption (`409`). An SSE-C
  object cannot be copied onto itself at all: copy it to a new key to rotate its key.
- A wrong SSE-C key is `403 AccessDenied`; a missing one is `400 InvalidRequest`.
- ETags: an SSE-S3 object's is the MD5 of its content, as in AWS; an SSE-C object's is not.
- Directory markers (`a/b/`) have no content and are refused if a write asks to encrypt one.
- `ListObjects`, `HeadObject` and ranges are in plaintext bytes.

## Default bucket encryption

```sh
aws s3api put-bucket-encryption --bucket team-share \
  --server-side-encryption-configuration \
  '{"Rules":[{"ApplyServerSideEncryptionByDefault":{"SSEAlgorithm":"AES256"}}]}'
aws s3api get-bucket-encryption --bucket team-share
aws s3api delete-bucket-encryption --bucket team-share
```

**Upgrade every gateway replica of the bucket first, and do not roll back while a default is set.**
An older gateway ignores the setting and stores what it is sent in the clear. Give every replica the
same SSE-S3 keys (the same file, or the same Vault key): one without them refuses writes that
would need them.

- The only default is SSE-S3 (`AES256`). `aws:kms`, `aws:kms:dsse`, `BucketKeyEnabled: true` and
  blocking SSE-C are `501 NotImplemented`. So is setting a default on a gateway without a key file.
  A bucket without a default answers `GetBucketEncryption` with
  `404 ServerSideEncryptionConfigurationNotFoundError`.
- The default applies to writes that carry no encryption headers: `PutObject`, `CopyObject`
  (including of an older version, and onto itself) and `CreateMultipartUpload`. A request that asks
  for SSE-C or SSE-S3 gets what it asks for.
- A copy of a plaintext object onto itself (`REPLACE`) writes it again, encrypted. This is how to
  encrypt an existing object. In a versioned bucket the earlier version stays in the clear until it
  is deleted. A retention-locked object cannot be rewritten.
- **RDMA uploads are declined** (`501`, `x-amz-rdma-reply: 501`): send the data over HTTP.
- **A multipart upload created before the default** is in the clear, so it takes no more parts and
  cannot be completed (`InvalidRequest`): abort it and start again. Its stored parts stay in the
  clear until aborted.
- A gateway without the SSE-S3 keys refuses a write that would need the default (`501`). A setting it
  cannot read (damaged, or written by a newer build) refuses these writes (`500`). Neither stores
  anything.
- Keys ending in `/` hold no content and are written as before.
- Objects already stored do not change. Removing the default does not decrypt anything.

The setting is checked when a write starts and again as it is published, so a plaintext write that
is in flight when the default is set is refused. It is not one atomic step with the publish: a
write that passes the last check just as the default is set is stored in the clear.

The setting is the xattr `user.atlas.s3.encryption` on the bucket's root. Anyone who can write the
filesystem through a mount or NFS can remove it, and mounts write plaintext files regardless.

`s3:GetEncryptionConfiguration` reads it. `s3:PutEncryptionConfiguration` sets **and removes** it
([policies](NATIVE_S3_ACCESS.md#actions)). Without a policy, any key that may write the bucket can
do both.

## With the gateway's other features

- **Versioning:** each version keeps its own encryption. An SSE-C version needs the key it was
  written with, and copying a version follows the copy rules above.
- **Lifecycle** size filters and **event notifications** use the size of the content, not of the file.
- **Direct reads and writes** carry the encrypted bytes; encryption happens in the gateway.
- **RDMA** is declined for encrypted data (see [S3 over RDMA](NATIVE_S3.md#s3-over-rdma-protocol-only-no-transport)).

## What it protects, and what it does not

It protects object **content at rest**: someone with a disk, a snapshot, a replica, a backup or a
mount of the filesystem, but not the key, reads nothing. It detects changed, truncated, extended or
reassembled ciphertext, and refuses it.

It does not protect:

- **Names and metadata.** Keys (paths), `Content-Type`, `x-amz-meta-*`, tags, sizes, and an SSE-S3
  object's ETag (the MD5 of its content, which lets a reader of the filesystem confirm a guess) are
  stored in the clear.
- **Against someone who can write the filesystem.** They can delete an object, replace it with a
  plaintext file of their own, or exchange it for another object (a whole file is not bound to its
  name, so renames keep working). While an SSE-C multipart upload is in progress, its directory
  also holds the key that authenticates the finished header: with that, parts could later be
  dropped or reordered. It does not decrypt anything.
- **Against the gateway.** It sees plaintext and keys. So does anyone who can read its memory.
- **In transit** to the cluster: that is the cluster's TLS.

## Mounts, NFS and copies of files

The files are safe to move around, and the gateway does not mistake ciphertext for content:

| Done through a mount or NFS | S3 sees |
|---|---|
| Rename or move | The object, under the new key |
| Copy, with or without extended attributes | The same encrypted object: each file carries its header |
| Change, append to or truncate the file | `403 InvalidObjectState`. Delete or upload it again |
| A copy that was cut short | `403 InvalidObjectState` |

In listings, a copy made without extended attributes shows the file's size (larger than the
content) until it is uploaded again; `GetObject` and `HeadObject` give the right one. A file the
gateway did not write is treated as encrypted when it starts with the 16-byte marker below.

## Format

```
object = header | stream ...          one stream per part, one for a single PUT
header = "\x89ATLAS-SSE\r\n\x1a\n\x00\x01" | u32 length | u8 mode | u8 n | key id (n)
       | u16 m | wrapped data key (m) | u32 parts | parts * (16-byte salt, u64 length)
       | HMAC-SHA256
stream = segments of 64 KiB of plaintext, each AES-256-GCM with a 16-byte tag
```

Integers are big-endian. The cipher, HKDF and HMAC are [`ring`](https://github.com/briansmith/ring)'s;
there is no cryptography of Atlas's own, only this framing.

- Every object, and every multipart upload, gets a random 256-bit **data key**. SSE-S3 wraps it
  with the active key of the key provider (AES-256-GCM, random nonce, bound to the key id). SSE-C
  wraps it with a key derived from the client's key and a random salt (HKDF-SHA256), with a random nonce. The client's
  key is not stored, nor any hash of it.
- Every stream has a random salt, and its key is HKDF of the data key and salt. A part uploaded
  again therefore never reuses a key and nonce.
- A segment's nonce is its index and whether it is the last, so segments cannot be reordered and a
  stream cannot be cut or continued.
- The header's MAC key is derived from the data key. It fixes the order and lengths of the streams.
- A part file in an upload is `"\x89ASPART\x01" | salt | segments`. Completion writes the header
  and copies the segments without decrypting them.

A file costs 16 bytes per 64 KiB, plus the header.

## Keys

`KeyProvider` (`crates/atlas-native-s3/src/sse/keys.rs`) wraps and unwraps data keys and nothing
else. There are two implementations: a local file, which suits development and single-operator
installs, and [Vault Transit](#keys-in-vault-transit). A gateway takes one of them. There is no
cloud KMS provider, and `aws:kms` (SSE-KMS) is not offered with either.

With a key file:

- To rotate, add a key to `keys`, make it `active`, and restart every replica with the same file.
  Keep old keys: objects they wrapped cannot be read without them, and nothing re-wraps objects
  (copying an object to a new key does).
- **Losing the key file loses the objects.** Back it up apart from the data, not in the filesystem
  it protects.
- One key wraps at most about 2^32 objects safely; rotate long before that.

The gateway never logs keys. With `--sse-c` it also holds `s3s`, `hyper` and `h2` logging at `warn`
whatever `RUST_LOG` says, because their finer levels can print request headers.

## Keys in Vault Transit

Vault wraps and unwraps each object's data key; the key-encryption key never leaves Vault. Objects
are still encrypted and decrypted in the gateway.

```sh
vault secrets enable transit
vault write -f transit/keys/atlas type=aes256-gcm96
vault policy write atlas-s3 - <<'EOF'
path "transit/encrypt/atlas" { capabilities = ["update"] }
path "transit/decrypt/atlas" { capabilities = ["update"] }
EOF
atlas-native-s3 ... \
  --sse-s3-vault-address https://vault.example:8200 --sse-s3-vault-key atlas \
  --sse-s3-vault-token-file /run/secrets/vault-token \
  --sse-s3-vault-ca-file vault-ca.crt      # if not a public CA
```

`--sse-s3-vault-mount` names the engine's mount (default `transit`). In the Helm chart:
`s3.sse.s3.vault.address`, `.key`, `.mount`, `.tokenExistingSecret` (a Secret with `token`) and
`.caExistingSecret` (a Secret with `ca.crt`).

**Objects written under a local key file cannot be read by a gateway that uses Vault, or the other
way round** (`403 InvalidObjectState`), and there is no tool that re-wraps them. Choose before
encrypting. To move existing objects, download them through a gateway with the old keys and upload
them through one with the new, into another bucket.

**The token.** The gateway reads the file for every request, so whatever renews or replaces the token
(Vault Agent, a mounted Secret) takes effect without a restart. The gateway does not log in or renew
the token itself: an expired one stops encrypted requests. Give it the policy above and nothing
more; without `create` on the encrypt path, a mistyped key name does not create a new key.

**The connection.** HTTPS is required; plain HTTP is accepted only to a literal loopback address
(`127.0.0.1`, `[::1]`, not `localhost`), for an agent beside the gateway. With a CA file, only its
certificates are trusted. Redirects are not followed and proxy environment variables are ignored,
so the address must be one that answers itself (a standby that redirects rather than forwards does
not work). Vault Enterprise namespaces and client certificates are not supported.

**When Vault is away** or answers anything but what is expected, requests that need it are refused
with `503 ServiceUnavailable` (a damaged or rejected wrapped key: `403 InvalidObjectState`): nothing
is written, in the clear or otherwise. That includes `GET` and `HEAD` of SSE-S3 objects, since data
keys are not cached. Unencrypted and SSE-C objects are not affected. One request to Vault takes at
most 10 seconds (5 to connect) and the gateway does not retry it. It starts without contacting Vault.

**Binding.** As with a key file, a wrapped data key is bound to its key id (`vault:<name>`), through
Transit's `associated_data`. A Vault or key type that ignores that field would not bind it, so
before its first write the gateway encrypts a test value and checks that Vault refuses to decrypt it
under another context; if it does not, writes are refused. Keys created with `derived=true` are not
supported. The binding is to the key, not to the object: it does not stop someone who can write the
filesystem from exchanging two objects.

**Cost.** Each write of an SSE-S3 object, and each read or `HEAD` of one, is a request to Vault;
multipart uploads make one per part and more on completion. Vault's audit log records them.

**Rotation** is Vault's: `vault write -f transit/keys/atlas/rotate`. New data keys use the new
version, and old ones stay readable while Vault allows their version (raising
`min_decryption_version` past them loses those objects, as does deleting the key). The key name
cannot change: objects record it.

## Verification

Unit tests (`src/sse/`) cover every segment boundary, a flipped bit at every header byte, truncation,
extension and reordering. Integration tests (`tests/sse.rs`) run against an in-process cluster:
ranges, multipart and copies in both modes, refusals, and files tampered with through the filesystem
client. The Vault provider and its flags are covered by `tests/sse_vault.rs` against a **fake**
Vault; it has not been run against a real one. Default encryption is covered by `tests/default_encryption.rs`. TLS there is simulated by marking the connection as the binary does; the flags and real TLS
are not covered by these tests. Not tested: AWS SDKs, the Helm chart, a lab cluster, performance.

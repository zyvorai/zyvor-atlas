# Object Lock

S3 Object Lock (WORM retention) on Ceph RGW and any bring-your-own S3 backend.

Object lock can only be enabled at bucket creation time. Once enabled, individual objects can have retention or a legal hold set.

## Named intents

Products can request a named policy instead of specifying mode and days:

| Intent | Mode | Days | Use |
|--------|------|------|-----|
| `immutable-medical-images` | COMPLIANCE | 2555 | DICOM / medical imaging (~7 years) |
| `audit-logs-7y` | COMPLIANCE | 2555 | Audit / compliance logs |
| `clinical-notes-3y` | GOVERNANCE | 1095 | Clinical notes |
| `worm-backup` | GOVERNANCE | 90 | Backup objects |

## Bucket create

```bash
# Intent-based (preferred)
atlasctl create-bucket medical-images --policy immutable-medical-images

# Explicit
atlasctl create-bucket logs --object-lock \
  --object-lock-mode COMPLIANCE \
  --default-retention-days 2555
```

`POST /buckets` accepts the same fields (`policy` or `object_lock` + `object_lock_mode` + `default_retention_days`).

## Bucket status

```bash
atlasctl object-lock-status bkt-123
# GET /buckets/{id}/object-lock
```

## Discover intents

```bash
atlasctl object-lock-intents
# GET /object-lock/intents
```

Returns the built-in named policies with mode, days, and description.

## Lock an object by named policy

```bash
atlasctl object-lock-by-policy bkt-123 dicom/study1.dcm immutable-medical-images
# POST /buckets/{id}/objects/lock-by-policy
# { "key": "dicom/study1.dcm", "policy": "immutable-medical-images" }
```

Computes mode and retain-until from the intent and the current time, then calls `PutObjectRetention`.

## Per-object retention and legal hold

```bash
# Set retention
atlasctl object-retention bkt-123 dicom/study1.dcm COMPLIANCE 2033-01-01T00:00:00Z

# Read retention
atlasctl object-retention-get bkt-123 dicom/study1.dcm

# Legal hold
atlasctl object-legal-hold bkt-123 dicom/study1.dcm ON
atlasctl object-legal-hold-get bkt-123 dicom/study1.dcm
```

Gateway routes:

- `POST /buckets/{id}/objects/retention` — body `{ "key", "mode", "retain_until", "bypass_governance" }`
- `GET  /buckets/{id}/objects/retention?key=...`
- `POST /buckets/{id}/objects/legal-hold` — body `{ "key", "status" }` (`ON`|`OFF`)
- `GET  /buckets/{id}/objects/legal-hold?key=...`

All write operations are audited and require the operator role.

## Notes

- Object lock cannot be enabled on an existing bucket (S3 limitation). The job deletes the unlocked Rook bucket and recreates it with the lock header when `object_lock` or a policy is requested.
- Live verification against a real RGW is still recommended; the current tests cover signing, mode validation, and XML parsing.
- See `CHANGELOG.md` and `docs/STATUS.md` for the current readiness status.

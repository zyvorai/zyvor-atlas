<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Terraform provider for Atlas

Manages Atlas storage through the REST API ([docs/API.md](../../docs/API.md)) using the
[Go client](../go/README.md). It is not published to a registry, and it has not been run against
a live gateway.

| Object | Name |
|---|---|
| Resource | `atlas_volume`, `atlas_snapshot`, `atlas_bucket`, `atlas_snapshot_schedule` |
| Data source | `atlas_pools` |

## Build and use

```bash
cd clients/terraform
go mod tidy          # creates go.sum, which is not committed yet
go test ./...
go build -o terraform-provider-atlas .
```

Point Terraform at the binary with a development override in `~/.terraformrc`, then run
`terraform plan` in [examples](examples/main.tf) (skip `terraform init` for the override):

```hcl
provider_installation {
  dev_overrides {
    "zyvorai/atlas" = "/absolute/path/to/clients/terraform"
  }
  direct {}
}
```

## Configuration

| Argument | Meaning |
|---|---|
| `endpoint` | Gateway URL; defaults to `ATLAS_ENDPOINT`. |
| `token` | Bearer JWT, sensitive; defaults to `ATLAS_TOKEN`. |
| `ca_cert_pem` | Extra CA to trust, for a private or self-signed certificate. |
| `job_timeout` | Wait per job, default `15m`. |

Creating needs the `operator` role; deleting a volume, or `force_destroy` on a snapshot, needs
`admin`. Tokens expire (90 days at most), and the provider does not renew them.

## Behaviour

- Writes wait for their Atlas job. If a create fails or times out, the id stays in state.
- An object Atlas no longer has is removed from state and planned for creation again.
- `atlas_volume.size_bytes` grows in place. Shrinking is a plan error, not a replacement.
- `force_destroy` must be applied before the destroy that needs it.
- A volume with snapshots cannot be deleted. Snapshots made by a schedule are not in Terraform
  state, so delete them yourself before destroying the volume.
- A volume create that matches an existing one (tenant, backend, namespace, name, size,
  StorageClass) returns that volume, so Terraform then manages it.
- Changing any bucket argument **replaces the bucket**. Use `prevent_destroy` where data matters.
- Import by id: `terraform import atlas_volume.db vol_...` (same for the other resources).

## What the API cannot do

- Only volumes can be updated, and only by growing them. There is no rename, and no update for
  snapshots, buckets or schedules.
- Some create arguments are never returned: a volume's `tenant_id`, `policy`, `backend_id`,
  `access_mode`, `volume_mode` and `owner`; a snapshot's `snapshot_class`; a bucket's
  `storage_class`, `max_objects`, `max_size` and `object_lock`. Drift in them is not detected, and
  adding one to an imported resource records it (with a warning) without applying it.
- Volume `name` drift is not detected: discovery can report the backend image name instead.
- Snapshots and schedules have no get-by-id route, so they are found by listing.
- Schedules cannot be disabled, and exist only for PVC-backed volumes.
- A bucket's tenant comes from the token; it cannot be chosen.
- Pools are read-only here. S3 credentials are never returned (see `secret_ref`).

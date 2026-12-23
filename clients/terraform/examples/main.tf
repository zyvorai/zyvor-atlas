# Copyright (c) 2026 ZyvorAI Labs Private Limited.
# SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

terraform {
  required_providers {
    atlas = {
      source = "zyvorai/atlas"
    }
  }
}

# Set ATLAS_TOKEN in the environment rather than writing the token here.
provider "atlas" {
  endpoint = "http://127.0.0.1:5110"
}

data "atlas_pools" "rbd" {
  kind = "rbd"
}

resource "atlas_volume" "db" {
  tenant_id  = "acme"
  name       = "billing-db"
  size_bytes = 10 * 1024 * 1024 * 1024
  policy     = "database"
  namespace  = "default"

  # The "database" policy is a protected class: destroy needs confirm=true.
  # Leave this false until you mean to delete the data.
  force_destroy = false

  owner = {
    product       = "veyron"
    resource_type = "virtual_machine"
    resource_id   = "vm_01"
  }

  lifecycle {
    prevent_destroy = true
  }
}

resource "atlas_snapshot" "before_upgrade" {
  volume_id = atlas_volume.db.id
  name      = "billing-db-before-upgrade"
}

resource "atlas_bucket" "backups" {
  name     = "atlas-backups"
  max_size = "20G"
}

resource "atlas_snapshot_schedule" "hourly" {
  volume_id     = atlas_volume.db.id
  interval_secs = 3600
  keep          = 24
}

resource "atlas_snapshot_schedule" "nightly_backup" {
  volume_id     = atlas_volume.db.id
  kind          = "backup"
  bucket_id     = atlas_bucket.backups.id
  mode          = "data"
  interval_secs = 86400
  keep          = 7
}

output "rbd_pool_names" {
  value = data.atlas_pools.rbd.pools[*].name
}

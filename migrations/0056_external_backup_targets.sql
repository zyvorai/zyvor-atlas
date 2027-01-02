-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- External S3 backup targets: a bucket Atlas did not provision and never deletes. Its credentials
-- stay in the Kubernetes Secret named by secret_ref.
ALTER TABLE storage_buckets ADD COLUMN external INTEGER NOT NULL DEFAULT 0;

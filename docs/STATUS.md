<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Status

Short maturity matrix for Atlas 0.13.0. History and narrative live in [ROADMAP.md](ROADMAP.md).
When the two disagree, this file wins.

A cell is **yes** only for that column. Lab verification is not production support. Nothing
below is bank or enterprise GA.

| Capability | Implemented and unit-tested | Verified on real infrastructure | Production-supported | Experimental | Notes |
|---|---|---|---|---|---|
| Object storage (Ceph RGW default; bring-your-own S3) | yes — incl. full Object Lock: mode + default retention on create, named intents (`immutable-medical-images` etc.), per-object retention/legal-hold CRUD, `GET /buckets/{id}/object-lock` status (unit-tested plumbing, not live RGW) | yes, single-node Rook lab (RGW); object-lock create not lab-verified | no | | live object-lock verification; RustFS was previously a first-party backend — removed; see `docs/RUSTFS.md` and `CHANGELOG.md` |

See the full matrix in the repository. The Object Lock row above is updated for the current work.

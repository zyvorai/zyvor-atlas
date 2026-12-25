<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Licensing

> **Free, with no order** ([Free Use Addendum](https://github.com/zyvorai/zyvor-atlas/blob/main/FREE-USE-ADDENDUM.md)): evaluate on any number of nodes for 60 days (no production use), or run up to 3 nodes for your own internal operations, production included. Where this page says a paid order or licence is needed, it means use beyond these grants.

Atlas is source-available under the **[Zyvor Production Licence v2.0](../LICENSE)**.

- **A commercial license is needed beyond the free grants of the [Free Use Addendum](https://github.com/zyvorai/zyvor-atlas/blob/main/FREE-USE-ADDENDUM.md) to run Atlas** from Zyvor AI Labs Private Limited
  ([sales@zyvor.dev](mailto:sales@zyvor.dev), [zyvor.dev/buy](https://zyvor.dev/buy)). Under the [Free Use Addendum](https://github.com/zyvorai/zyvor-atlas/blob/main/FREE-USE-ADDENDUM.md), evaluation is free for 60 days on any number of nodes (no production use), and use on up to 3 nodes for your own internal operations, production included, is free; beyond that a paid Order is needed. See [the subscription model](SUBSCRIPTION-MODEL.md) for plans.

There is no runtime license key. The license text controls; this page is a summary.

SPDX identifier used in source headers and Cargo/npm metadata: `LicenseRef-Zyvor-Production-2.0` (see
[`LICENSES/LicenseRef-Zyvor-Production-2.0.txt`](../LICENSES/LicenseRef-Zyvor-Production-2.0.txt), [`NOTICE`](../NOTICE)).

Contributions require the [CLA](../CLA.md) and [DCO](../DCO.md) (`git commit -s`). Header checks: `make headers`.

## SQL migrations keep their original headers

The files under `migrations/` and `migrations-postgres/` are licensed under the Zyvor Production Licence v2.0 like everything
else in this repository, but their header comments are frozen: the migration runner (sqlx) records a
checksum of each applied file, so editing even a comment makes existing databases refuse to start. They
are therefore exempt from the SPDX-identifier check (`scripts/check-license-headers.sh`), and must never be
edited after release.

## Older releases

This repository carries a single license: the Zyvor Production Licence v2.0. Releases that were published earlier under
different terms keep the terms they were published with — see the licensing notes at the relevant git
tag and [`CHANGELOG.md`](../CHANGELOG.md).

## Bundled third-party software

The gateway images include, under their own licenses: the Oracle Instant Client (Oracle's
redistributable Basic Lite license) for the DataBridge Oracle connector — see [`NOTICE`](../NOTICE) and the
Dockerfiles. Rust and frontend dependency licenses are policed by `cargo deny` (`deny.toml`) and declared in
`package-lock.json`.

**Contact:** [https://zyvor.dev](https://zyvor.dev)

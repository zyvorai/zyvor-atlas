---
sidebar_position: 1
title: Quickstart
---

<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->

# Quickstart

Run Atlas locally with the fake Ceph driver — no cluster required.

```bash
make run
# Console: http://127.0.0.1:5110
cargo run -p atlasctl -- --base-url http://127.0.0.1:5110 health
```

The console always shows its sign-in page. `make run` listens on loopback with authentication off, so
it signs in `admin` with any password unless `ATLAS_ADMIN_PASSWORD` is set. A gateway that listens
beyond loopback must have authentication on; there is no built-in password (see
[Deployment](./deployment.md)).

## Deploy to k3s

```bash
./scripts/deploy-remote.sh <host> <user>
# NodePort UI: http://<host>:30510
```

See the repo [`README`](https://github.com/zyvorai/zyvor-atlas#readme) and
[Deployment](./deployment.md)
for Rook Ceph and real-Ceph gateway paths.

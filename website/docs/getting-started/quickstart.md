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

The console always shows its sign-in page: use `admin` / `Admin@321`, the development default, or on a
deployment the gateway's `ATLAS_ADMIN_PASSWORD`. The API asks for a token only when
`ATLAS_AUTH_REQUIRED` is on.

## Deploy to k3s

```bash
./scripts/deploy-remote.sh <host> <user>
# NodePort UI: http://<host>:30510
```

See the repo [`README`](https://github.com/zyvorai/zyvor-atlas#readme) and
[Deployment](./deployment.md)
for Rook Ceph and real-Ceph gateway paths.

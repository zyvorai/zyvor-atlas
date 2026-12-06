<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Getting Started (local development)

## Prerequisites

Exact install commands for Ubuntu/Debian, Fedora, the RHEL 9 family and macOS are in the
[README](../README.md#from-source), together with the container and Helm installs.

- Rust: the toolchain is pinned in `rust-toolchain.toml`; rustup selects it automatically.
- A C/C++ compiler, `make` and CMake.
- `protoc` (`protobuf-compiler`): the gRPC crates compile `.proto` files at build time.
- Node.js and npm to build the console (`make run` runs `make ui` first; version in `crates/atlas-gateway/ui/.nvmrc`).
  Use npm 11 or later: older distribution packages of Node.js are too old.
- No database server needed — Atlas uses **SQLite** (file created automatically).
- No Kubernetes/Ceph needed to run the fake path. Creating volumes, snapshots, buckets and backups
  does need a Kubernetes cluster ([what works without one](../README.md#without-a-cluster)).

### Optional packages

Install these only for the feature named. A default build and the fake drivers need none of them.

| For | Ubuntu / Debian | Fedora |
|---|---|---|
| `kafka-lag` cargo feature (`atlas-databridge`) | `libcurl4-openssl-dev` | `libcurl-devel` |
| Mounting a native filesystem (`atlas-native-fuse --features fuse`, Linux) | `fuse3` | `fuse3` |
| `atlas-native-ublk --features ublk` (Linux) | `clang libclang-dev` | `clang clang-devel` |
| `atlas-io --features bpf` (Linux) | `clang libbpf-dev` | `clang libbpf-devel` |
| `rdma` cargo feature (Linux, see [NATIVE_FS.md](NATIVE_FS.md)) | `libibverbs-dev clang libclang-dev` | `rdma-core-devel clang-devel` |
| Real Ceph driver (`ceph`, `rbd`) | `ceph-common` | `ceph-common` |
| Real ZFS driver (`zpool`, `zfs`) | `zfsutils-linux` (Debian: enable `contrib`) | [OpenZFS repository](https://openzfs.github.io/openzfs-docs/Getting%20Started/Fedora/index.html) |
| Real NFS driver (`showmount`) | `nfs-common` | `nfs-utils` |

Match the `ceph-common` major version to your cluster; the distribution package may differ from
the Squid client in `Dockerfile.ceph`. The `oracle` DataBridge feature builds without extra packages
but needs Oracle Instant Client at run time.

## Build

```bash
cargo build --workspace          # or: make build
```

## Run the gateway (fake Ceph driver — no cluster required)

```bash
make run
# equivalent to:
make ui
ATLAS_CEPH_DRIVER_MODE=fake ATLAS_BIND_ADDR=127.0.0.1:5110 \
  cargo run -p atlas-gateway
```

The default listeners are on loopback, where authentication is off. The console still shows its
sign-in page and signs in `admin` with any password unless `ATLAS_ADMIN_PASSWORD` is set. Listening
beyond loopback needs authentication
([CONFIGURATION.md](CONFIGURATION.md#network-listeners-require-authentication)).

On startup the gateway:
1. opens/creates the SQLite DB and runs migrations,
2. registers the Ceph backend (`bkd_ceph_lab`) + its driver,
3. attaches the live Kubernetes driver **if** a cluster is reachable (else logs a warning),
4. runs one discovery pass so inventory is populated immediately.

## Talk to it with `atlasctl`

```bash
cargo run -p atlasctl -- health
# or: make status
#     make deploy-remote H=<host> U=sus
#     make deploy-ceph H=<host> U=sus
#     make help
cargo run -p atlasctl -- discover
cargo run -p atlasctl -- clusters
cargo run -p atlasctl -- pools
cargo run -p atlasctl -- volumes
cargo run -p atlasctl -- metrics
```

Or with `curl`:

```bash
curl -s localhost:5110/health
curl -s -X POST localhost:5110/api/atlas/v1/backends/bkd_ceph_lab/discover
curl -s localhost:5110/api/atlas/v1/pools | jq
```

Expected fake inventory: 3 pools (`rbd-nvme-prod`, `cephfs-data0`, `.rgw.root`),
2 volumes, 6 OSDs.

## Sign in from the CLI or API

When authentication is on (the [container and Helm installs](../README.md#install)), exchange the
admin password for a token. Set `ATLAS_ADMIN_PASSWORD` in your shell to that password first.

```bash
curl -s -H 'Content-Type: application/json' \
  -d "{\"username\":\"admin\",\"password\":\"$ATLAS_ADMIN_PASSWORD\"}" \
  http://127.0.0.1:5110/api/atlas/v1/auth/login
export ATLAS_TOKEN='<the "token" field of the answer>'
cargo run -p atlasctl -- volumes        # atlasctl reads ATLAS_TOKEN
```

The container image also ships the CLI: `docker exec -e ATLAS_TOKEN atlas atlasctl volumes`. If
you run Docker through `sudo`, which drops your environment, keep the variable explicitly:
`sudo --preserve-env=ATLAS_TOKEN docker exec -e ATLAS_TOKEN atlas atlasctl volumes`. Without it
the answer is `401 missing bearer token`.

## Point the live k8s driver at a cluster

Set `KUBECONFIG` (or `ATLAS_KUBECONFIG`) and the `/storage-classes`, `/kubernetes/pvcs`,
`/kubernetes/pvs` endpoints return **real** cluster objects:

```bash
KUBECONFIG=~/.kube/config make run
cargo run -p atlasctl -- storage-classes
```

## Run the tests

```bash
cargo test --workspace          # or: make test
```

What's covered:
- **Unit**: id helpers, Ceph pool-kind/health mapping, Ceph-provisioner detection.
- **Integration** (`crates/atlas-gateway/tests/read_only.rs`): spins up the gateway with the
  fake driver + a throwaway SQLite file and asserts discovery populates inventory, cluster
  health/capabilities resolve, `/metrics/summary` aggregates, audit rows are written, unknown
  volume → 404, and `/storage-classes` without a cluster → 502.

## Lint & format

```bash
make lint         # cargo clippy --workspace --all-targets -- -D warnings  (enforced in CI)
make fmt          # cargo fmt --all, and fuzz/  (CI fails on drift)
make features     # compile-check optional DataBridge connectors
make ui           # React console production build (enforced in CI)
make ci           # headers, clippy, tests, cargo-deny, DataBridge features, UI
make help
make status       # atlasctl health (ATLAS_BASE_URL, default http://127.0.0.1:5110)
make deploy-remote H=<host> U=sus
./scripts/test-all.sh   # full local gate incl. optional connector containers
```

CI (`.github/workflows/ci.yml`) also builds the Docker UI stages and the full `Dockerfile.ceph` image.

## Common env vars

See [.env.example](../.env.example) and the config table in
[ARCHITECTURE.md](ARCHITECTURE.md#configuration). Copy `.env.example` to `.env` to have it
loaded automatically (`dotenvy`).

## Switching to the real Ceph driver locally

`ATLAS_CEPH_DRIVER_MODE=real` makes the driver shell out to `ceph`/`rbd`. You need those CLIs
installed and a reachable cluster with `/etc/ceph/ceph.conf` + keyring. To register a second,
already-running cluster (monitor addresses and a keyring path, not a Rook install Atlas creates),
see [CEPH_EXTERNAL.md](CEPH_EXTERNAL.md). For a full real setup (Rook Squid + CSI drivers + remote
gateway script) see [DEPLOYMENT.md](DEPLOYMENT.md).

Quick remote path once k3s is up:

```bash
cd deploy/rook-ceph-lab && ./up.sh --single-node          # or --cluster-only if operator exists
./scripts/deploy-ceph-gateway-remote.sh <host> <user>     # NodePort 30511
```

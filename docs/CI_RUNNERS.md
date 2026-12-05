<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# CI runners

Where Atlas's CI runs, and how to run its main gates on your own machines.

## GitHub Actions uses GitHub-hosted runners only

Every job in `.github/workflows/` runs on a GitHub-hosted runner (`ubuntu-latest`; the macOS release builds use
`macos-latest`). The workflows have **no self-hosted runner support**: there is no runner variable or label switch.

## Do not attach a self-hosted runner to this repository

This is a public repository. A self-hosted runner attached to it can be made to **run code from a stranger's pull
request** on that machine: a pull request can change the workflow files to target the runner. That code can read what the
runner user can read, reach the machine's network, and leave something behind for later jobs. GitHub's approval setting
for workflows from forks is not a sufficient protection. It is not recommended, and this project does not support it.

If you need Actions on your own hardware, use a private copy of the repository that you control, with a disposable,
isolated machine. That requires changing `runs-on` in the copy.

## Running the gates yourself

### On your machine

```bash
make ci            # headers, format check, clippy, tests, cargo-deny, DataBridge features, UI build
./scripts/test-all.sh   # clippy, tests, feature checks, containerised connector tests; see scripts/README.md
```

Prerequisites are in [GETTING_STARTED.md](GETTING_STARTED.md). `make ci` is not everything `ci.yml` does: see the table
below.

### On a remote host: `scripts/ci-remote.sh`

Copies the working tree to a Linux host over SSH and builds there, so nothing is compiled on your machine. It is run by
hand; GitHub Actions does not call it, and it registers no runner.

```bash
scripts/ci-remote.sh <host> <user>          # Rust and UI gates (default)
scripts/ci-remote.sh <host> <user> rust     # Rust only
scripts/ci-remote.sh <host> <user> ui       # UI only
scripts/ci-remote.sh <host> <user> ceph     # full Dockerfile.ceph image build (not part of the default)
```

Prerequisites:

- locally: `bash`, `ssh` access to the host, and `rsync`;
- on the host: `rsync` and `podman`, network access to pull images and dependencies, and a writable cache directory on a
  data disk. The Cargo target directory can grow beyond 100 GB across feature sets.

The cache directory is `/data/atlas-ci` unless you set `ATLAS_CI_CACHE_DIR` (a path on the remote host) when invoking
the script. The tree is synced to `~/.deployment/atlas-ci` with `rsync --delete`, without `.git`, so uncommitted changes
are included.

| Mode | What runs |
|---|---|
| `rust` | Builds the `builder` stage of `Dockerfile`, then in it: workspace clippy (`-D warnings`), `cargo test --workspace`, and clippy and tests for `atlas-gateway --features mcp` |
| `ui` | In a Node container: `npm ci`, `npm run lint`, `vitest run`, `npm run build` |
| `ceph` | `podman build -f Dockerfile.ceph` |

**Read the output; do not rely on the exit status.** Each step's output is trimmed, and a failing clippy, test, lint or
build command does not by itself make the script exit non-zero. For `rust`, check that `CLIPPY_EXIT`, `TEST_EXIT`,
`MCP_CLIPPY_EXIT` and `MCP_TEST_EXIT` are all `0`; for `ui` and `ceph`, read the log for errors.

## What only GitHub Actions covers

Neither `make ci` nor `scripts/ci-remote.sh` replaces `ci.yml` or the other workflows.

| Check | `make ci` | `ci-remote.sh` |
|---|---|---|
| Clippy and workspace tests | yes | yes |
| License headers, format check, cargo-deny | yes | no |
| Optional DataBridge feature compile checks | yes | no |
| UI production build | yes | yes |
| UI lint and tests | no | yes |
| Migration parity and immutability, Python recovery and data scenarios, live Native recovery | no | no |
| Linux-only features (`linux-features` job: FUSE, io_uring, ublk, cuFile, eBPF) | no | no |
| Postgres test job, UI and website `npm audit` | no | no |
| Docker image builds | no | `ceph` mode: `Dockerfile.ceph` only |
| Fuzzing, load test, CodeQL, dependency review, Scorecard, Go client | no | no |

Releases (including the macOS `atlasctl` and `atlas-mac-agent` archives) and signed container images come only from
the tag workflows: see [RELEASING.md](RELEASING.md).

<!-- Copyright (c) 2027 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Benchmarks: NVMe, RDMA, GPUDirect (`scripts/hwbench.py`) and S3 (`scripts/s3bench.py`)

**Status of `hwbench.py`: never run.** No NVMe, RDMA or GPUDirect hardware was available when it was written. There
are no results. Treat the first run as a test of the script as much as of the hardware.

## Stages

| Stage | What runs | Measures |
| --- | --- | --- |
| `nvme` | fio on a file in `--dir` (and on `--device`, if given): `psync` queue depth 1, `io_uring` depth 1 and 32, `O_DIRECT` | the drive and filesystem, not Atlas |
| `backends` | `deploy/native/bench.sh` with `ATLAS_BENCH_BACKEND=all` and the `io-uring` feature | Atlas `file`, `aligned` and `io_uring` backends, three data nodes in one process, TCP on loopback ([NATIVE_PERF](NATIVE_PERF.md)) |
| `rdma` | fio on an `atlas-native-mount` with direct reads and writes, once over TCP and once with `--rdma` | the client to data node transport |
| `gds` | `gdscheck -p` and `gdsio` (GPUDirect, and storage to CPU to GPU) | the host's cuFile stack. **Not Atlas**: Atlas has no GPU data path ([NATIVE_GPU](NATIVE_GPU.md)) |

All four are selected by default, and the run is refused (exit 3, every unmet prerequisite listed)
unless all their prerequisites are met. Use `--stages` for a host that has only some of the hardware.

## Prerequisites

- Linux, python3, fio with the `io_uring` engine.
- `--dir`: an existing directory on a filesystem backed only by NVMe disks, with room for `--size`
  (default 4G) and for `--bench-mib` (default 1024) times three replicas in each backend.
- `backends`: cargo, or `BENCH_CARGO` as described in `bench.sh`. This stage compiles.
- `rdma`: a hardware adapter (SoftRoCE is refused) with an active port, `ulimit -l` of at least
  64 MiB, FUSE, a built mount binary and a running cluster.
- `gds`: an NVIDIA GPU, the `nvidia_fs` module and the GDS tools (`--gds-tools`).

The script builds no binary itself. Build the two it asks for:

```bash
cargo build --release -p atlas-native --features io-uring,rdma --bin atlas-native-node
cargo build --release -p atlas-native-fuse --features fuse,rdma --bin atlas-native-mount
```

## One command

A host with NVMe:

```bash
scripts/hwbench.py run --stages nvme,backends --dir /mnt/nvme/bench
```

With a GPU, add `gds` to `--stages`. `scripts/hwbench.py check` with the same arguments only tests
the prerequisites.

RDMA needs two hosts. On the storage host (NVMe and RDMA), start a throwaway cluster (one metadata
node, three data nodes on one filesystem):

```bash
scripts/hwbench.py serve --dir /mnt/nvme/bench --node-bin target/release/atlas-native-node \
  --listen-ip 10.0.0.1 --rdma-dev mlx5_0
```

It prints the endpoint, filesystem id and token file (deleted when `serve` stops). Copy the token file to the client host over a
secure channel and run there:

```bash
scripts/hwbench.py run --stages rdma --endpoint http://10.0.0.1:17401 --fs <id> \
  --token-file ./token --mount-bin target/release/atlas-native-mount --rdma-dev mlx5_0
```

The HTTP API (with its token), the data connections and RDMA are **not encrypted**. Use a trusted
storage network. `serve --backend file` measures the buffered backend instead of `io_uring`.
`--gid-index` defaults to 1 and is used by both ends; check `show_gids` on both hosts. Atlas opens
the first device `ibv_devices` lists on each host, port 1.

## Raw devices

Nothing is formatted, and without `--device` no block device is opened by fio.

- `--device /dev/nvmeXnY` only reads it (`fio --readonly`). Reads of trimmed or never-written blocks
  do not reach the flash, so such numbers are not drive read performance.
- `--device ... --write-device` overwrites the first `--size` of it. You must type
  `destroy /dev/nvmeXnY` at a terminal; no flag or variable skips this. It is refused for a device
  that is mounted, used as swap, partitioned, held by another device, or carries a filesystem or
  volume signature. These checks rely on `lsblk` and sysfs: a device used raw by a program (a data
  node, a database) has no signature and is **not** detected. Check before you type.

## The report

`<out>/report.md` (default `./hwbench-<UTC time>/`) holds the environment (commit, kernel, CPU,
memory, drives and PCIe links, adapters, GPUs, binary checksums), failures, notes, fio tables, the
`bench.sh` JSON, `gdsio` output, mount logs and commands. `<out>/raw/` holds the raw outputs. Exit
status 1 means a job failed or a result could not be verified; the report is still written. It can
contain hardware identifiers, so read it before sharing it.

`--rdma` falls back to TCP silently. The script compares the adapter's port counters with the bytes
fio moved and marks a run `verified by port counters`, `NOT RDMA` or `UNVERIFIED`. Do not quote an
RDMA number that is not verified. The counters are per port, so other traffic on the adapter skews
them.

## Limits

- One fio job per test; no multi-client or multi-host scaling.
- The port counters check the `--rdma` run only. That the TCP run used the direct data-node path, not
  the leader, is not checked; read its mount log.
- The `rdma` stage's three replicas share one host and one filesystem.
- A same-host `rdma` run (endpoint on the client) is not a transport comparison and is noted as such.
- Caches are not dropped. `--direct=1` bypasses the client's cache, not a `file` data node's.
- One run each, no repeats or confidence intervals.

Tests (stubbed, no hardware): `python3 -m unittest discover -s scripts -p 'test_hwbench.py' -v`.

## S3 gateway (`scripts/s3bench.py`)

PUT and GET throughput, latency and server CPU time per GiB of the [S3 gateway](NATIVE_S3.md), on a
throwaway cluster of plain processes (the one `hwbench.py serve` starts: one metadata node and three
data nodes, three replicas), all on loopback. Linux or macOS, python3 standard library only. No root,
RDMA or FUSE. The script builds nothing:

```bash
cargo build --release -p atlas-native -p atlas-native-s3 --bin atlas-native-node --bin atlas-native-s3
scripts/s3bench.py
```

**These are not performance claims.** The load processes, the gateway and all three replicas share
one host's CPU, memory and disk, and there is no network between them. A laptop, a virtual machine or
a shared or busy host shows that the script works and, at most, which of two configurations did more
work on that host that day. Do not quote its numbers as Atlas's performance.

### Comparing gateway configurations

Each `--variant NAME=ARGS` starts the gateway with those extra arguments against the same cluster.
The order of the variants alternates from cell to cell, and the report adds ratios to the first one:

```bash
scripts/s3bench.py --repeat 3 --variant leader= --variant "direct=--direct-reads --direct-writes"
```

`--gateway-arg=ARG` (repeatable) adds an argument to every variant; with `--label NAME` it also
serves to run one configuration alone. A gateway build that rejects an argument stops the run before
anything is measured. `--direct-reads` and `--direct-writes` exist only in gateway builds that have
the direct data paths.

### Options

`--sizes` (default `4K,1M,16M,64M`), `--concurrency` (default `1,8`; one load process each),
`--duration` seconds per PUT and per GET cell (10), `--repeat` (1; tables show medians), `--keys`
objects each process cycles through (2), `--max-put-mib` upload limit of one PUT cell (2048),
`--dir` for the cluster's data, `--min-free-gib` (4; cells that would not fit are skipped and a
running cell stops below it), `--backend file|io_uring`, `--base-port` (27600), `--node-bin`,
`--gateway-bin` and `--out`.

### What is measured

- Throughput and latency are taken by the load processes. Objects are written before timing starts
  and the first one is read back and compared. Payloads are random and unsigned
  (`UNSIGNED-PAYLOAD`), over plain HTTP on kept-alive connections. PUT overwrites existing keys.
  p99 is left out below 100 operations.
- CPU seconds per GiB of the gateway, the metadata node and the three data nodes together, from
  `/proc/<pid>/stat` (Linux) or `ps` (macOS). Both count in 10 ms steps; a cell that used under 0.2 s
  is marked `coarse`. Background work of the nodes during the cell (garbage collection, set to every
  2 s here) is included.
- `client cores` is the load processes' own CPU use. Near the concurrency (small objects especially)
  the Python client, not Atlas, may be the limit.
- `leader read share` is the metadata node's `atlas_native_read_bytes_total` growth over the bytes
  the clients got: about 1 when GETs go through the leader, about 0 when they go direct. A direct
  variant that shows about 1 fell back. **There is no such check for PUT**: the node counts committed
  writes on both paths, so look at the metadata and gateway CPU columns and the gateway log.

The report is `<out>/report.md` (default `./s3bench-<UTC time>/`), with every run of every cell in
`results.json` and the node and gateway logs beside it. Exit status 1 means a request failed or a
cell was skipped or cut short. Not covered: multipart, ranged and list requests, TLS, several
gateways, several hosts, and cold caches.

Tests (no cluster): `python3 -m unittest discover -s scripts -p 'test_s3bench.py' -v`.


<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Fuzzing

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets live in `fuzz/`, a workspace of its
own: the fuzzer runtime needs a nightly compiler, the main build does not.

| Target | Input | Fails if |
|---|---|---|
| `posix_acl` | A POSIX ACL extended attribute | it panics, an accepted ACL does not encode back to the same bytes, or an ACL derived from it is refused |
| `extent_compression` | Stored bytes and a raw length; then bytes to compress | it panics, a decompressed extent has the wrong length, or compressed data does not come back unchanged |
| `diskutil_plist` | `diskutil` property lists | it panics |

Run one on Linux or macOS:

```bash
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --locked
cargo +nightly fuzz run posix_acl -- -max_total_time=60
```

A failure leaves the input in `fuzz/artifacts/<target>/`; run it again with
`cargo +nightly fuzz run <target> <file>`. CI runs every target for a few minutes weekly and when
the parsers or targets change (`.github/workflows/fuzz.yml`). Short runs like these find shallow
faults only; they do not show the parsers are correct.

// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! What ships must measure the host: synthetic data is never a deployment default.

const MANIFEST: &str = include_str!("../../../deploy/k8s/atlas-io-agent.yaml");
const DOCKERFILE: &str = include_str!("../../../Dockerfile.io");

#[test]
fn the_daemonset_runs_live_with_what_attaching_needs() {
    for needed in [
        r#""--mode", "live""#,
        "runAsUser: 0",
        "type: Unconfined",
        "add: [BPF, PERFMON]",
        "mountPath: /sys/kernel/tracing",
    ] {
        assert!(MANIFEST.contains(needed), "{needed}");
    }
    assert!(!MANIFEST.contains(r#""fake""#));
}

#[test]
fn the_image_is_built_for_live_and_defaults_to_it() {
    assert!(DOCKERFILE.contains("--features bpf,mcp"));
    assert!(DOCKERFILE.contains("ATLAS_IO_MODE=live"));
    assert!(!DOCKERFILE.contains("ATLAS_IO_MODE=fake"));
}

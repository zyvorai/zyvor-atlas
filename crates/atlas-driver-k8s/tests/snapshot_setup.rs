// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `deploy/helm/atlas/files/snapshot/snapshot-setup.sh` against a stand-in `kubectl`: what it
//! creates for volume group snapshots. Unix only (it runs `sh`).
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;

/// Every object is absent except the CSI drivers and, when `OLD_GROUP_CRDS` is set, group CRDs that
/// serve only v1beta1. What is created is appended to `$LOG`.
const FAKE_KUBECTL: &str = r#"
case "$*" in
  "get crd volumegroup"*"-o name") [ -z "${OLD_GROUP_CRDS:-}" ] || echo crd/x ;;
  "get crd volumegroup"*jsonpath*) echo "v1beta1 " ;;
  "create -f "*) cat "$3" >>"$LOG" ;;
  "get deployments -A "*) [ -z "${SIDECAR:-}" ] || echo "rook-ceph/csi-rbdplugin-provisioner $SIDECAR" ;;
  "get csidriver "*) echo "csidriver/$3" ;;
  "get storageclasses "*)
    printf 'rook-ceph.rbd.csi.ceph.com|replicapool\nrook-ceph.cephfs.csi.ceph.com|\n' ;;
esac
"#;

struct Run {
    created: String,
    output: String,
}

fn run(case: &str, env: &[(&str, &str)]) -> Run {
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "atlas-snapshot-setup-{}-{case}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let kubectl = dir.join("kubectl.sh");
    let log = dir.join("created.yaml");
    std::fs::write(&kubectl, FAKE_KUBECTL).unwrap();
    std::fs::write(&log, "").unwrap();
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../deploy/helm/atlas/files/snapshot/snapshot-setup.sh"
    );
    let output = Command::new("sh")
        .arg(script)
        .env("KUBECTL", format!("sh {}", kubectl.display()))
        .env("LOG", &log)
        .env("ROOK_NAMESPACE", "rook-ceph")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    let created = std::fs::read_to_string(&log).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    Run {
        created,
        output: text,
    }
}

const GROUP_CRD: &str = "name: volumegroupsnapshots.groupsnapshot.storage.k8s.io";
const GATE_OFF: &str = "--feature-gates=CSIVolumeGroupSnapshot=false";

#[test]
fn opting_in_gets_group_crds_and_the_rbd_group_class() {
    let r = run("bare", &[("GROUP_SNAPSHOTS", "auto")]);
    assert!(r.created.contains(GROUP_CRD));
    assert!(r.created.contains("snapshot-controller:v8.7.0"));
    assert!(!r.created.contains(GATE_OFF));
    assert!(r.created.contains("name: zyvor-rbd-groupsnapclass"));
    assert!(r.created.contains("pool: replicapool"));
    // No StorageClass names a filesystem, so there is nothing to put in the CephFS class.
    assert!(!r.created.contains("name: zyvor-cephfs-groupsnapclass"));
    assert!(r.output.contains("do not name exactly one fsName"));

    let r = run(
        "fsname",
        &[("GROUP_SNAPSHOTS", "auto"), ("CEPHFS_GROUP_FSNAME", "myfs")],
    );
    assert!(r.created.contains("name: zyvor-cephfs-groupsnapclass"));
    assert!(r.created.contains("fsName: myfs"));
}

#[test]
fn skipping_or_old_crds_leaves_the_controller_with_the_feature_off() {
    for (case, env) in [
        ("default", &[] as &[(&str, &str)]),
        ("skip", &[("GROUP_SNAPSHOTS", "skip")]),
        (
            "old",
            &[("GROUP_SNAPSHOTS", "auto"), ("OLD_GROUP_CRDS", "1")],
        ),
    ] {
        let r = run(case, env);
        assert!(!r.created.contains(GROUP_CRD), "{case}");
        assert!(r.created.contains(GATE_OFF), "{case}");
        assert!(!r.created.contains("groupsnapclass"), "{case}");
    }
}

#[test]
fn an_old_or_unreadable_csi_snapshotter_gets_no_group_snapshots() {
    for (case, image) in [
        ("v8-0", "registry.k8s.io/sig-storage/csi-snapshotter:v8.0.1"),
        ("v8-3", "registry.k8s.io/sig-storage/csi-snapshotter:v8.3.0"),
        ("digest", "mirror.example/csi-snapshotter@sha256:0123456789"),
    ] {
        let r = run(case, &[("GROUP_SNAPSHOTS", "auto"), ("SIDECAR", image)]);
        assert!(!r.created.contains(GROUP_CRD), "{case}");
        assert!(r.created.contains(GATE_OFF), "{case}");
        assert!(!r.created.contains("groupsnapclass"), "{case}");
        assert!(
            r.output.contains("volume group snapshots NOT set up"),
            "{case}: {}",
            r.output
        );
    }
}

#[test]
fn a_new_enough_csi_snapshotter_gets_group_snapshots() {
    for (case, image) in [
        ("v8-4", "registry.k8s.io/sig-storage/csi-snapshotter:v8.4.0"),
        (
            "v8-6",
            "mirror.example:5000/csi-snapshotter:v8.6.0@sha256:01",
        ),
    ] {
        let r = run(case, &[("GROUP_SNAPSHOTS", "auto"), ("SIDECAR", image)]);
        assert!(r.created.contains(GROUP_CRD), "{case}: {}", r.output);
        assert!(
            r.created.contains("name: zyvor-rbd-groupsnapclass"),
            "{case}"
        );
    }
}

// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! The shipped gateway ClusterRoles must allow what this driver calls.

/// `list_pvs`, `resolve_rbd` and `rbd_image_owners` read PersistentVolumes.
#[test]
fn gateway_cluster_roles_can_read_persistent_volumes() {
    for (name, manifest) in [
        (
            "deploy/helm/atlas/templates/clusterrole.yaml",
            include_str!("../../../deploy/helm/atlas/templates/clusterrole.yaml"),
        ),
        (
            "deploy/k8s/atlas-gateway.yaml",
            include_str!("../../../deploy/k8s/atlas-gateway.yaml"),
        ),
    ] {
        let rule = concat!(
            "    resources: [\"persistentvolumes\"]\n",
            "    verbs: [\"get\", \"list\", \"watch\"]\n"
        );
        assert!(manifest.contains(rule), "{name}");
    }
}

/// `group_snapshot` reads the classes and creates and deletes VolumeGroupSnapshots.
#[test]
fn gateway_cluster_roles_can_manage_volume_group_snapshots() {
    for (name, manifest) in [
        (
            "deploy/helm/atlas/templates/clusterrole.yaml",
            include_str!("../../../deploy/helm/atlas/templates/clusterrole.yaml"),
        ),
        (
            "deploy/k8s/atlas-gateway.yaml",
            include_str!("../../../deploy/k8s/atlas-gateway.yaml"),
        ),
    ] {
        for (resource, verbs) in [
            ("volumegroupsnapshotclasses", r#""get", "list", "watch""#),
            (
                "volumegroupsnapshots",
                r#""get", "list", "watch", "create", "delete""#,
            ),
        ] {
            let rule = format!(
                "  - apiGroups: [\"groupsnapshot.storage.k8s.io\"]\n    resources: [\"{resource}\"]\n    verbs: [{verbs}]\n"
            );
            assert!(manifest.contains(&rule), "{name}: {resource}");
        }
    }
}

/// `pvc_pending_reason` lists events.
#[test]
fn gateway_cluster_roles_can_read_events() {
    for (name, manifest) in [
        (
            "deploy/helm/atlas/templates/clusterrole.yaml",
            include_str!("../../../deploy/helm/atlas/templates/clusterrole.yaml"),
        ),
        (
            "deploy/k8s/atlas-gateway.yaml",
            include_str!("../../../deploy/k8s/atlas-gateway.yaml"),
        ),
    ] {
        let rule = "    resources: [\"events\"]\n    verbs: [\"get\", \"list\"]\n";
        assert!(manifest.contains(rule), "{name}");
    }
}

// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Which Kubernetes namespaces belong to which tenant, as configured by the operator.

/// `tenant-a=ns1,ns2;tenant-b=ns3`.
pub const TENANT_NAMESPACES_ENV: &str = "ATLAS_TENANT_NAMESPACES";

/// Namespaces that hold the cluster and the storage platform itself (the Rook namespace, which is
/// configurable, comes on top).
pub const RESERVED_NAMESPACES: &[&str] = &[
    "kube-system",
    "kube-public",
    "kube-node-lease",
    "zyvor-system",
];

/// The namespaces `value` (the contents of [`TENANT_NAMESPACES_ENV`]) lists for `tenant`, or `None`
/// when it does not list the tenant at all.
pub fn listed_namespaces<'a>(tenant: &str, value: Option<&'a str>) -> Option<Vec<&'a str>> {
    let mut listed = None;
    for entry in value.unwrap_or_default().split(';') {
        if let Some((t, namespaces)) = entry.split_once('=') {
            if t.trim() == tenant {
                listed
                    .get_or_insert_with(Vec::new)
                    .extend(namespaces.split(',').map(str::trim));
            }
        }
    }
    listed
}

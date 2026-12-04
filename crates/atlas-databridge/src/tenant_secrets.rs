// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Which Kubernetes Secrets a tenant's migration records may name.
//!
//! DataBridge reads the named Secret with the gateway's (or Kafka Connect's) cluster rights and
//! presents it to an endpoint the same record chooses, so a tenant may only name Secrets in
//! namespaces the operator has listed for it. Records of the `global` tenant are not restricted.
//! Checked when a record is created and again wherever its Secret is about to be used.

use atlas_api_types::tenancy::{listed_namespaces, RESERVED_NAMESPACES, TENANT_NAMESPACES_ENV};
use atlas_api_types::MigrationSource;

use crate::pipeline::EDGE_NAMESPACE;

const GLOBAL_TENANT: &str = "global";

/// Name prefixes of the Secrets the platform itself keeps in the edge namespace: every tenant's
/// edge database credentials, and the Kafka and Connect Secrets.
const PLATFORM_SECRET_PREFIXES: &[&str] = &["edge-", "internal-edge-", "zyvor-", "dbz-"];

fn is_k8s_name(name: &str, max: usize, dots: bool) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    name.len() <= max
        && edge(name.chars().next())
        && edge(name.chars().last())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || (dots && c == '.'))
}

/// Whether `tenant` may use Secret `secret` (when given) of `namespace`. `grants` is the value of
/// `ATLAS_TENANT_NAMESPACES`; a tenant it does not list may use no Secret. Reserved namespaces are
/// refused even when listed.
pub fn secret_allowed(
    tenant: &str,
    namespace: &str,
    secret: Option<&str>,
    rook_namespace: &str,
    grants: Option<&str>,
) -> Result<(), String> {
    if tenant == GLOBAL_TENANT {
        return Ok(());
    }
    // Names are also spliced into `${secrets:<ns>/<name>:<key>}`, so nothing but a plain name.
    if !is_k8s_name(namespace, 63, false) || secret.is_some_and(|s| !is_k8s_name(s, 253, true)) {
        return Err("secret_ref and secret_namespace must be Kubernetes names".into());
    }
    let listed = listed_namespaces(tenant, grants).is_some_and(|l| l.contains(&namespace));
    if !listed || namespace == rook_namespace || RESERVED_NAMESPACES.contains(&namespace) {
        return Err(format!(
            "tenant '{tenant}' may not reference Secrets in namespace '{namespace}' (the operator \
             lists a tenant's namespaces in {TENANT_NAMESPACES_ENV}; reserved namespaces are \
             never allowed)"
        ));
    }
    if let Some(s) = secret {
        if namespace == EDGE_NAMESPACE && PLATFORM_SECRET_PREFIXES.iter().any(|p| s.starts_with(p))
        {
            return Err(format!(
                "tenant '{tenant}' may not reference the platform Secret '{namespace}/{s}'"
            ));
        }
    }
    Ok(())
}

/// [`secret_allowed`] under this process's configuration.
pub fn check_secret(tenant: &str, namespace: &str, secret: Option<&str>) -> Result<(), String> {
    let rook = std::env::var("ATLAS_ROOK_NAMESPACE").unwrap_or_else(|_| "rook-ceph".into());
    let grants = std::env::var(TENANT_NAMESPACES_ENV).ok();
    secret_allowed(tenant, namespace, secret, &rook, grants.as_deref())
}

/// A tenant's free-text connection values end up in Kafka Connector configs, where
/// `${secrets:...}` is replaced by the named Secret's contents.
pub fn check_values(tenant: &str, values: &[Option<&str>]) -> Result<(), String> {
    if tenant != GLOBAL_TENANT && values.iter().flatten().any(|v| v.contains("${")) {
        return Err("connection values may not contain \"${\"".into());
    }
    Ok(())
}

/// Check a source about to use its Secret as found in `namespace`.
pub(crate) fn ensure_source(source: &MigrationSource, namespace: &str) -> anyhow::Result<()> {
    check_values(
        &source.tenant_id,
        &[source.endpoint.as_deref(), source.database.as_deref()],
    )
    .and_then(|()| match source.secret_ref.as_deref() {
        Some(secret) => check_secret(&source.tenant_id, namespace, Some(secret)),
        None => Ok(()),
    })
    .map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(tenant: &str, namespace: &str, secret: &str, grants: &str) -> bool {
        secret_allowed(tenant, namespace, Some(secret), "rook-ceph", Some(grants)).is_ok()
    }

    #[test]
    fn a_tenant_only_names_secrets_in_its_listed_namespaces() {
        let grants = "acme=acme,zyvor-databridge,kube-system,rook-ceph;globex=globex";
        assert!(allowed("acme", "acme", "creds", grants));
        assert!(allowed("acme", "zyvor-databridge", "src-creds", grants));
        assert!(!allowed("acme", "globex", "creds", grants));
        assert!(!allowed("initech", "initech", "creds", grants));
        assert!(!allowed("acme", "kube-system", "creds", grants));
        assert!(!allowed("acme", "rook-ceph", "creds", grants));
        assert!(!allowed(
            "acme",
            "zyvor-databridge",
            "edge-1a2b3c4d-app",
            grants
        ));
        assert!(!allowed(
            "acme",
            "zyvor-databridge",
            "internal-edge-1-users",
            grants
        ));
        assert!(!allowed(
            "acme",
            "acme",
            "x:y}${secrets:kube-system/z",
            grants
        ));
        assert!(allowed("global", "kube-system", "creds", ""));
        assert!(check_values("acme", &[Some("${secrets:a/b:c}")]).is_err());
        assert!(check_values("global", &[Some("${secrets:a/b:c}")]).is_ok());
    }
}

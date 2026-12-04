// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Where a tenant's migration records may point.
//!
//! The gateway, the load and validation Jobs and Kafka Connect all connect to the endpoint a
//! record chooses, from inside the cluster. Records of the `global` tenant are not restricted. For
//! any other tenant the endpoint is checked each time it is about to be used:
//!
//! * the host is a plain name or IP address; single-label names and `localhost` are refused;
//! * names of services in the platform's namespaces (`kube-system`, `zyvor-system`, the Rook
//!   namespace, the DataBridge namespace, ...) and the Kubernetes API are refused, except the Ceph
//!   object gateway services (`rook-ceph-rgw-*`), which are a normal migration destination;
//! * the name is resolved, and it is refused if any address is loopback, unspecified, link-local
//!   (which includes the cloud metadata services), multicast, a known metadata address, the API
//!   server, the gateway itself, or inside `ATLAS_TENANT_ENDPOINT_DENY`.
//!
//! Private networks (RFC 1918, unique-local IPv6) stay allowed: that is where databases live. List
//! the cluster's pod and service networks in `ATLAS_TENANT_ENDPOINT_DENY` to close them too.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use atlas_api_types::tenancy::RESERVED_NAMESPACES;
use atlas_api_types::MigrationSource;

use crate::pipeline::EDGE_NAMESPACE;

/// Comma-separated CIDRs (or addresses) no tenant endpoint may resolve into.
pub const ENDPOINT_DENY_ENV: &str = "ATLAS_TENANT_ENDPOINT_DENY";

const GLOBAL_TENANT: &str = "global";
const RGW_SERVICE_PREFIX: &str = "rook-ceph-rgw-";

/// Cloud metadata and platform addresses outside the link-local ranges.
const METADATA_ADDRESSES: &[&str] = &[
    "100.100.100.200",
    "168.63.129.16",
    "192.0.0.192",
    "fd00:ec2::254",
    "fd20:ce::254",
];

/// A network from `ATLAS_TENANT_ENDPOINT_DENY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    address: IpAddr,
    prefix: u8,
}

impl Network {
    fn contains(&self, ip: IpAddr) -> bool {
        match (self.address, ip) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(n) & mask == u32::from(a) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(n) & mask == u128::from(a) & mask
            }
            _ => false,
        }
    }
}

/// Parse the deny list. An entry that cannot be read is an error, so that a typo does not quietly
/// open what it was meant to close.
pub fn parse_networks(value: &str) -> Result<Vec<Network>, String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|entry| {
            let bad = || format!("{ENDPOINT_DENY_ENV}: {entry:?} is not an address or CIDR");
            let (address, prefix) = match entry.split_once('/') {
                Some((a, p)) => (a, Some(p)),
                None => (entry, None),
            };
            let address: IpAddr = address.parse().map_err(|_| bad())?;
            let width = if address.is_ipv4() { 32 } else { 128 };
            let prefix = match prefix {
                Some(p) => p.parse::<u8>().map_err(|_| bad())?,
                None => width,
            };
            if prefix > width {
                return Err(bad());
            }
            Ok(Network { address, prefix })
        })
        .collect()
}

/// The IPv4 address carried inside an IPv6 one (mapped, compatible, NAT64 or 6to4).
fn embedded_v4(ip: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V6(v6) = ip else {
        return None;
    };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4);
    }
    let s = v6.segments();
    let tail = || Ipv4Addr::from((u32::from(s[6]) << 16) | u32::from(s[7]));
    let compatible = s[..6] == [0, 0, 0, 0, 0, 0] && !v6.is_loopback() && !v6.is_unspecified();
    if compatible || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        Some(tail())
    } else if s[0] == 0x2002 {
        Some(Ipv4Addr::from((u32::from(s[1]) << 16) | u32::from(s[2])))
    } else {
        None
    }
}

/// Whether a tenant's record may reach `ip` at all, whatever name led there. `own` holds the
/// addresses of the gateway and the API server.
pub fn address_allowed(ip: IpAddr, own: &[IpAddr]) -> bool {
    if let Some(v4) = embedded_v4(ip) {
        return address_allowed(IpAddr::V4(v4), own);
    }
    let special = match ip {
        IpAddr::V4(a) => {
            a.octets()[0] == 0
                || a.is_loopback()
                || a.is_link_local()
                || a.is_multicast()
                || a.is_broadcast()
        }
        IpAddr::V6(a) => {
            a.is_unspecified()
                || a.is_loopback()
                || a.is_multicast()
                || a.segments()[0] & 0xffc0 == 0xfe80
        }
    };
    let metadata = METADATA_ADDRESSES
        .iter()
        .any(|m| m.parse::<IpAddr>().is_ok_and(|m| m == ip));
    !(special || metadata || own.contains(&ip))
}

/// What a host name is, once it has passed the checks on its spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostClass {
    Ordinary,
    /// A Ceph object gateway service. It resolves into the cluster, so the deny list does not
    /// apply to it.
    ObjectGateway,
}

/// Check a host by name, before it is resolved.
pub fn host_allowed(host: &str, rook_namespace: &str) -> Result<HostClass, String> {
    let refuse = || {
        Err(format!(
            "host {host:?} is not allowed for a tenant endpoint"
        ))
    };
    if host.parse::<IpAddr>().is_ok() {
        return Ok(HostClass::Ordinary);
    }
    if host.len() > 253
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
    {
        return refuse();
    }
    let name = host.to_ascii_lowercase();
    let name = name.trim_end_matches('.');
    let name = name.strip_suffix(".cluster.local").unwrap_or(name);
    let name = name.strip_suffix(".svc").unwrap_or(name);
    let labels: Vec<&str> = name.split('.').collect();
    // A single label is looked up in the gateway's own namespace.
    if labels.len() < 2 || labels.iter().any(|l| l.is_empty()) {
        return refuse();
    }
    let last = labels[labels.len() - 1];
    if last == "localhost" || name == "kubernetes.default" {
        return refuse();
    }
    if last == rook_namespace && labels.len() == 2 && labels[0].starts_with(RGW_SERVICE_PREFIX) {
        return Ok(HostClass::ObjectGateway);
    }
    if last == rook_namespace || last == EDGE_NAMESPACE || RESERVED_NAMESPACES.contains(&last) {
        return refuse();
    }
    Ok(HostClass::Ordinary)
}

/// The gateway's own addresses and the API server's.
async fn own_addresses() -> Vec<IpAddr> {
    let mut own: Vec<IpAddr> = std::env::var("KUBERNETES_SERVICE_HOST")
        .ok()
        .and_then(|h| h.parse().ok())
        .into_iter()
        .collect();
    if let Ok(name) = std::env::var("HOSTNAME") {
        if let Ok(found) = tokio::net::lookup_host((name.as_str(), 0)).await {
            own.extend(found.map(|a| a.ip()));
        }
    }
    own
}

/// Check that `tenant` may connect to `host:port` now. Returns the addresses that were checked, for
/// a caller that can connect to exactly those; `None` for the unrestricted `global` tenant.
pub async fn check_host(
    tenant: &str,
    host: &str,
    port: u16,
) -> Result<Option<Vec<SocketAddr>>, String> {
    if tenant == GLOBAL_TENANT {
        return Ok(None);
    }
    let refused = |why: String| format!("tenant '{tenant}' may not connect to {host:?}: {why}");
    let rook = std::env::var("ATLAS_ROOK_NAMESPACE").unwrap_or_else(|_| "rook-ceph".into());
    let class = host_allowed(host, &rook).map_err(refused)?;
    let deny =
        parse_networks(&std::env::var(ENDPOINT_DENY_ENV).unwrap_or_default()).map_err(refused)?;
    let found: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| refused(format!("it does not resolve ({e})")))?
        .collect();
    if found.is_empty() {
        return Err(refused("it does not resolve".into()));
    }
    let own = own_addresses().await;
    let open = |ip: IpAddr| {
        let seen = embedded_v4(ip).map_or(ip, IpAddr::V4);
        address_allowed(ip, &own)
            && (class == HostClass::ObjectGateway || !deny.iter().any(|n| n.contains(seen)))
    };
    if let Some(a) = found.iter().find(|a| !open(a.ip())) {
        return Err(refused(format!("{} is not a permitted address", a.ip())));
    }
    Ok(Some(found))
}

/// [`check_host`] for an `http(s)://` object storage endpoint.
pub async fn check_url(tenant: &str, endpoint: &str) -> Result<Option<Vec<SocketAddr>>, String> {
    if tenant == GLOBAL_TENANT {
        return Ok(None);
    }
    let bad = || format!("tenant '{tenant}' needs an http(s) endpoint URL, not {endpoint:?}");
    let url = url::Url::parse(endpoint).map_err(|_| bad())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad());
    }
    let host = url.host_str().ok_or_else(bad)?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    check_host(tenant, host, url.port_or_known_default().ok_or_else(bad)?).await
}

/// The database name and TLS mode are spliced into connection strings, where `?host=...` and the
/// like would send the connection somewhere else.
pub fn check_connection_values(
    tenant: &str,
    database: Option<&str>,
    tls_mode: Option<&str>,
) -> Result<(), String> {
    if tenant == GLOBAL_TENANT {
        return Ok(());
    }
    let plain = |v: &str, extra: &str| {
        v.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    };
    if database.is_some_and(|d| !plain(d, "_-.$/")) {
        return Err("database may only contain letters, digits, '_', '-', '.', '$' and '/'".into());
    }
    if tls_mode.is_some_and(|t| !plain(t, "-_.")) {
        return Err("tls_mode may only contain letters, digits, '-', '_' and '.'".into());
    }
    Ok(())
}

/// Check a source whose endpoint is about to be connected to.
pub(crate) async fn ensure_source_endpoint(source: &MigrationSource) -> anyhow::Result<()> {
    if source.tenant_id == GLOBAL_TENANT {
        return Ok(());
    }
    check_connection_values(
        &source.tenant_id,
        source.database.as_deref(),
        Some(&source.tls_mode),
    )
    .map_err(anyhow::Error::msg)?;
    let host = source.endpoint.as_deref().unwrap_or("");
    let port = source
        .port
        .or_else(|| crate::SourceKind::parse(&source.kind).map(|k| k.default_port()))
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(0);
    check_host(&source.tenant_id, host, port)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn special_addresses_are_refused_and_private_networks_are_not() {
        let own = [ip("10.9.9.9")];
        for a in [
            "127.0.0.1",
            "127.8.8.8",
            "0.0.0.0",
            "169.254.169.254",
            "100.100.100.200",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fd00:ec2::254",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::",
            "10.9.9.9",
        ] {
            assert!(!address_allowed(ip(a), &own), "{a}");
        }
        for a in [
            "10.1.2.3",
            "172.16.0.5",
            "192.168.1.10",
            "fd12::5",
            "203.0.113.7",
        ] {
            assert!(address_allowed(ip(a), &own), "{a}");
        }
    }

    #[test]
    fn platform_service_names_are_refused() {
        for h in [
            "localhost",
            "db.localhost",
            "atlas-gateway",
            "2130706433",
            "kubernetes.default",
            "kubernetes.default.svc.cluster.local",
            "atlas-gateway.zyvor-system",
            "atlas-gateway.zyvor-system.svc.",
            "rook-ceph-mon-a.rook-ceph.svc.cluster.local",
            "edge-1-rw.zyvor-databridge.svc",
            "a/../b.example",
            "user@db.example",
            "",
        ] {
            assert!(host_allowed(h, "rook-ceph").is_err(), "{h}");
        }
        assert_eq!(
            host_allowed("rook-ceph-rgw-store.rook-ceph.svc", "rook-ceph"),
            Ok(HostClass::ObjectGateway)
        );
        for h in ["db.example.com", "mysql.team-a.svc", "10.0.0.4"] {
            assert_eq!(host_allowed(h, "rook-ceph"), Ok(HostClass::Ordinary), "{h}");
        }
    }

    #[test]
    fn the_deny_list_is_parsed_strictly() {
        let nets = parse_networks("10.42.0.0/16, 10.43.0.1,fd42::/64").unwrap();
        assert!(nets.iter().any(|n| n.contains(ip("10.42.200.1"))));
        assert!(nets.iter().any(|n| n.contains(ip("10.43.0.1"))));
        assert!(!nets.iter().any(|n| n.contains(ip("10.43.0.2"))));
        assert!(nets.iter().any(|n| n.contains(ip("fd42::9"))));
        assert!(parse_networks("10.42.0.0/33").is_err());
        assert!(parse_networks("cluster").is_err());
    }

    #[test]
    fn connection_values_cannot_redirect_a_connection_string() {
        assert!(check_connection_values("acme", Some("CDB/PDB"), Some("verify-full")).is_ok());
        assert!(check_connection_values("acme", Some("db?host=localhost"), None).is_err());
        assert!(check_connection_values("acme", None, Some("require&host=x")).is_err());
        assert!(check_connection_values("global", Some("db?host=x"), None).is_ok());
    }

    #[tokio::test]
    async fn addresses_are_checked_after_resolution() {
        for url in [
            "http://127.0.0.1:80",
            "http://127.1/",
            "http://[::1]:9000",
            "http://169.254.169.254/latest",
            "http://localhost:9000",
            "file:///etc/passwd",
        ] {
            assert!(check_url("acme", url).await.is_err(), "{url}");
        }
        assert!(check_url("acme", "http://10.1.2.3:9000")
            .await
            .unwrap()
            .is_some());
        assert_eq!(check_url("global", "http://127.0.0.1").await, Ok(None));
    }
}

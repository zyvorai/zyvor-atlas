// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! The check an external backup target's endpoint passes each time it is about to be used.

use std::net::SocketAddr;

use atlas_databridge::tenant_endpoints::{address_allowed, check_url};

/// Parse an external S3 endpoint: an `http(s)` URL naming a host and nothing else.
pub fn parse_external_endpoint(endpoint: &str) -> Result<reqwest::Url, String> {
    let bad = || -> String {
        "endpoint must be an http(s) URL without credentials, path, query or fragment".into()
    };
    let url = reqwest::Url::parse(endpoint).map_err(|_| bad())?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    if plain {
        Ok(url)
    } else {
        Err(bad())
    }
}

/// Resolve the endpoint and return the addresses the caller must pin its connection to. Loopback,
/// link-local (cloud metadata), unspecified and multicast addresses are refused for every tenant;
/// a tenant other than `global` also passes the tenant endpoint policy
/// ([`atlas_databridge::tenant_endpoints`]).
pub async fn vet_external_endpoint(
    tenant: &str,
    endpoint: &str,
) -> Result<Vec<SocketAddr>, String> {
    let url = parse_external_endpoint(endpoint)?;
    let host = url.host_str().unwrap_or_default();
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let port = url.port_or_known_default().ok_or("endpoint has no port")?;
    let found = match check_url(tenant, endpoint).await? {
        Some(checked) => checked,
        None => tokio::net::lookup_host((bare, port))
            .await
            .map_err(|e| format!("resolve {host}: {e}"))?
            .collect(),
    };
    if found.is_empty() || !found.iter().all(|a| address_allowed(a.ip(), &[])) {
        return Err(format!("{host} does not resolve to a permitted address"));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bare_http_url_is_an_endpoint() {
        for ok in ["https://s3.example.com", "http://10.0.0.5:9000/"] {
            assert!(parse_external_endpoint(ok).is_ok(), "{ok}");
        }
        for bad in [
            "s3.example.com",
            "file:///etc/passwd",
            "https://key:secret@s3.example.com",
            "https://s3.example.com/bucket",
            "https://s3.example.com?x=1",
            "https://s3.example.com#f",
        ] {
            assert!(parse_external_endpoint(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn local_and_metadata_addresses_are_refused_for_every_tenant() {
        for tenant in ["global", "acme"] {
            for url in [
                "https://127.0.0.1:9000",
                "https://[::1]",
                "https://169.254.169.254",
                "https://[::ffff:169.254.169.254]",
                "https://0.0.0.0",
                "https://localhost",
            ] {
                assert!(vet_external_endpoint(tenant, url).await.is_err(), "{url}");
            }
            assert!(vet_external_endpoint(tenant, "https://10.1.2.3:9000")
                .await
                .is_ok());
        }
    }
}

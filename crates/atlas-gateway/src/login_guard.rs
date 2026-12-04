// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Brute-force protection and audit for `POST /auth/login`, which sits outside the bearer
//! middleware and so outside its per-actor rate limit.
//!
//! Failed attempts are counted per minute for each source address and username
//! (`ATLAS_LOGIN_RATE_LIMIT_PER_MIN`, default 10, `0` disables), and for each source address
//! across all usernames at five times that. A successful sign-in does not use up the budget. The
//! source is the TCP peer: `X-Forwarded-For` is not trusted, so behind a proxy all callers share
//! the proxy's address.

use std::net::{IpAddr, SocketAddr};

use serde_json::json;
use sqlx::AnyPool;

use crate::state::RateLimiter;

pub const DEFAULT_PER_MIN: u32 = 10;
const SOURCE_FACTOR: u32 = 5;
const MAX_NAME_CHARS: usize = 64;

#[derive(Clone)]
pub struct LoginThrottle {
    account: RateLimiter,
    source: RateLimiter,
    /// One audit row per source per minute for refused attempts, so a flood cannot fill the log.
    reported: RateLimiter,
}

/// One attempt that was let through; give it back with [`LoginThrottle::succeeded`].
pub struct Attempt {
    account: String,
    source: String,
}

impl LoginThrottle {
    pub fn new(per_min: u32) -> Self {
        Self {
            account: RateLimiter::new(per_min),
            source: RateLimiter::new(per_min.saturating_mul(SOURCE_FACTOR)),
            reported: RateLimiter::new(1),
        }
    }

    /// The limiters whose counts replicas share through the database.
    pub(crate) fn shared_limiters(&self) -> [RateLimiter; 2] {
        [self.account.clone(), self.source.clone()]
    }

    /// Count an attempt before the password is checked, so concurrent guesses cannot all slip
    /// under the limit. `None` when it must be refused.
    pub fn begin(&self, peer: Option<SocketAddr>, username: &str) -> Option<Attempt> {
        let from = source_of(peer);
        let source = format!("login:src:{from}");
        if !self.source.allow(&source) {
            return None;
        }
        let name = audit_name(username).to_lowercase();
        let account = format!("login:acct:{from}:{name}");
        self.account
            .allow(&account)
            .then_some(Attempt { account, source })
    }

    pub fn succeeded(&self, attempt: Attempt) {
        self.account.refund(&attempt.account);
        self.source.refund(&attempt.source);
    }

    /// Record a refused or failed attempt. The password is never recorded.
    pub async fn audit_denied(
        &self,
        pool: &AnyPool,
        peer: Option<SocketAddr>,
        username: &str,
        reason: &str,
    ) {
        if reason == RATE_LIMITED && !self.reported.allow(&source_of(peer)) {
            return;
        }
        let name = audit_name(username);
        tracing::warn!(username = %name, source = %source_of(peer), reason, "console sign-in refused");
        if let Err(e) = atlas_inventory::audit::record(
            pool,
            None,
            "anonymous",
            "auth.login",
            "console",
            &name,
            "denied",
            Some(json!({ "reason": reason, "source": source_of(peer) })),
            None,
        )
        .await
        {
            tracing::warn!("failed to audit a refused sign-in: {e:#}");
        }
    }
}

pub const RATE_LIMITED: &str = "rate_limited";
pub const BAD_CREDENTIALS: &str = "invalid_credentials";

/// A username as typed, made safe to store and log.
fn audit_name(username: &str) -> String {
    username
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect()
}

/// The address to count against: an IPv4 address, or the /64 of an IPv6 one (a single host holds
/// a whole /64). `unknown` when the listener did not record the peer.
fn source_of(peer: Option<SocketAddr>) -> String {
    match peer.map(|p| p.ip().to_canonical()) {
        Some(IpAddr::V4(a)) => a.to_string(),
        Some(IpAddr::V6(a)) => {
            let s = a.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        None => "unknown".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(ip: &str) -> Option<SocketAddr> {
        Some(SocketAddr::new(ip.parse().unwrap(), 40000))
    }

    #[tokio::test]
    async fn one_source_cannot_lock_an_account_out_for_another() {
        // The counts are per wall-clock minute: do not straddle a boundary.
        let into = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            % 60;
        if into > 57 {
            tokio::time::sleep(std::time::Duration::from_secs(61 - into)).await;
        }
        let t = LoginThrottle::new(2);
        assert!(t.begin(peer("10.0.0.1"), "admin").is_some());
        assert!(t.begin(peer("10.0.0.1"), "ADMIN").is_some());
        assert!(t.begin(peer("10.0.0.1"), "admin").is_none());
        assert!(t.begin(peer("10.0.0.2"), "admin").is_some());
        // Five times the budget across usernames from one source.
        for i in 0..8 {
            let _ = t.begin(peer("10.0.0.3"), &format!("u{i}"));
        }
        assert!(t.begin(peer("10.0.0.3"), "x").is_some());
        assert!(t.begin(peer("10.0.0.3"), "y").is_some());
        assert!(t.begin(peer("10.0.0.3"), "z").is_none());
        // Success gives the attempt back.
        for _ in 0..10 {
            let a = t
                .begin(peer("10.0.0.4"), "admin")
                .expect("successes are free");
            t.succeeded(a);
        }
    }

    #[test]
    fn an_ipv6_host_is_counted_by_its_prefix() {
        assert_eq!(
            source_of(peer("2001:db8:1:2:aaaa::1")),
            source_of(peer("2001:db8:1:2:bbbb::9"))
        );
        assert_ne!(
            source_of(peer("2001:db8:1:2::1")),
            source_of(peer("2001:db8:1:3::1"))
        );
        assert_eq!(source_of(peer("::ffff:10.1.2.3")), "10.1.2.3");
    }
}

// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Typed client for the Atlas REST API, for Zyvor products (Transiva, Veyron, GuestKit, ...).
//!
//! Products state intent (a name, a size, a policy, who owns it) and follow the job Atlas
//! returns; they never see pools, StorageClasses or backend quirks. Request and response types are
//! the gateway's own (`atlas-api-types`), so they cannot drift. Writes are asynchronous: they
//! return a job, and [`AtlasClient::wait_for_job`] follows it to a terminal state.
//!
//! Owner convention: see `docs/PRODUCTS.md`; the JWT subject for a product is
//! `product.service.<name>`. [`owners`] records Transiva (`hyper2kvm`), Machina, Veyron, GuestKit,
//! PacketWolf, Fabric, Netra and Kavira. [`owners::health_ping`] is a local stub and does not call
//! them. [`AtlasClient::ping`] checks Atlas itself (`GET /readyz`).
//! [`AtlasClient::record_owner_workflow`] posts intent to Atlas, which stores it and does not
//! call the product. [`AtlasClient::list_owner_workflows`] lists those rows.

use std::time::Duration;

use atlas_api_types::{job_state, CreateVolumeRequest, JobRecord};
use serde::Deserialize;
use serde_json::Value;

pub mod owners;

fn with_query(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    }
}

const API: &str = "/api/atlas/v1";

/// Optional paging for `GET /volumes`, `/snapshots` and `/jobs`. The gateway accepts `limit` 1-1000
/// and `offset` >= 0 and answers 400 otherwise; unset fields are not sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListPage {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

impl ListPage {
    fn pairs(&self) -> Vec<(&'static str, String)> {
        let mut q = Vec::new();
        if let Some(l) = self.limit {
            q.push(("limit", l.to_string()));
        }
        if let Some(o) = self.offset {
            q.push(("offset", o.to_string()));
        }
        q
    }
}

/// One page of a list plus the `X-Total-Count` the gateway reported (the size before `limit` and
/// `offset`; `None` when the header is absent, e.g. an older gateway).
#[derive(Debug, Clone)]
pub struct Paged<T> {
    pub items: T,
    pub total: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("request failed: {0}")]
    Transport(#[from] reqwest::Error),
    /// The gateway answered with a non-success status; `body` is its error text.
    #[error("atlas returned {status}: {body}")]
    Status { status: u16, body: String },
    #[error("job {job_id} did not finish within {waited:?} (last state {state})")]
    Timeout {
        job_id: String,
        state: String,
        waited: Duration,
    },
    #[error("job {job_id} ended {state}: {error}")]
    JobFailed {
        job_id: String,
        state: String,
        error: String,
    },
}

/// What a write returns: the job to follow and the resource it creates or changes.
#[derive(Debug, Clone, Deserialize)]
pub struct Accepted {
    pub job_id: String,
    pub state: String,
    #[serde(default)]
    pub resource: Value,
}

#[derive(Clone)]
pub struct AtlasClient {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
}

impl AtlasClient {
    /// `base` is the gateway origin, e.g. `https://atlas.example:5110`. `token` is a bearer token
    /// (omit when the gateway runs without auth).
    pub fn new(base: impl Into<String>, token: Option<String>) -> Self {
        Self::with_http(base, token, reqwest::Client::new())
    }

    /// Use a caller-configured HTTP client (custom CA, timeouts, proxies).
    pub fn with_http(
        base: impl Into<String>,
        token: Option<String>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            token,
            http,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{API}{path}", self.base)
    }

    /// `GET /readyz` on this Atlas gateway. This is Atlas's own health, not a ping of Transiva,
    /// Machina, Veyron, GuestKit, PacketWolf, Fabric, Netra, Kavira, or any other product. For a
    /// product, use [`owners::health_ping`], which does not make a request.
    pub async fn ping(&self) -> Result<(), ClientError> {
        let resp = self
            .http
            .get(format!("{}/readyz", self.base))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ClientError::Status {
                status: status.as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        Ok(())
    }

    /// `GET /doctor` — operator one-pager (readiness + inventory rollup). Unauthenticated like
    /// `/readyz`. Always HTTP 200; inspect `ok` in the body.
    pub async fn doctor(&self) -> Result<Value, ClientError> {
        let resp = self
            .http
            .get(format!("{}/doctor", self.base))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ClientError::Status {
                status: status.as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        Ok(resp.json().await?)
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self.http.request(method, self.url(path));
        match &self.token {
            Some(t) => r.bearer_auth(t),
            None => r,
        }
    }

    async fn send<T: for<'de> Deserialize<'de>>(
        req: reqwest::RequestBuilder,
    ) -> Result<T, ClientError> {
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ClientError::Status {
                status: status.as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        Ok(resp.json().await?)
    }

    async fn send_paged(req: reqwest::RequestBuilder) -> Result<Paged<Value>, ClientError> {
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ClientError::Status {
                status: status.as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        let total = resp
            .headers()
            .get("x-total-count")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        Ok(Paged {
            items: resp.json().await?,
            total,
        })
    }

    /// `POST /owners/{wire_id}/workflow`. Records intent on Atlas. Does not call the product.
    pub async fn record_owner_workflow(
        &self,
        product: owners::KnownProduct,
        intent: &str,
        note: &str,
    ) -> Result<Value, ClientError> {
        let path = format!("/owners/{}/workflow", product.wire_id());
        Self::send(
            self.request(reqwest::Method::POST, &path)
                .json(&serde_json::json!({ "intent": intent, "note": note })),
        )
        .await
    }

    /// `GET /owners/{wire_id}/workflows`. Lists recent intent rows. Does not call the product.
    pub async fn list_owner_workflows(
        &self,
        product: owners::KnownProduct,
    ) -> Result<Value, ClientError> {
        let path = format!("/owners/{}/workflows", product.wire_id());
        Self::send(self.request(reqwest::Method::GET, &path)).await
    }

    /// `GET /snapshots/hygiene`. Read-only findings over the snapshot catalog; `query` is the raw
    /// query string without the `?` (for example `stale_days=30&max_per_volume=10`), or empty.
    pub async fn snapshot_hygiene(&self, query: &str) -> Result<Value, ClientError> {
        Self::send(self.request(
            reqwest::Method::GET,
            &with_query("/snapshots/hygiene", query),
        ))
        .await
    }

    /// `GET /tenants/quota-headroom`. Every tenant's usage against its quota, most urgent first.
    pub async fn quota_headroom(&self, query: &str) -> Result<Value, ClientError> {
        Self::send(self.request(
            reqwest::Method::GET,
            &with_query("/tenants/quota-headroom", query),
        ))
        .await
    }

    /// `GET /schedules/coverage`. Volumes with no enabled schedule and unhealthy schedules.
    pub async fn schedule_coverage(&self, query: &str) -> Result<Value, ClientError> {
        Self::send(self.request(
            reqwest::Method::GET,
            &with_query("/schedules/coverage", query),
        ))
        .await
    }

    /// `GET /ceph/health-explain`. Explains Ceph health-check codes (all of them when `codes` is
    /// empty). Static reference, not a live diagnosis.
    pub async fn ceph_health_explain(&self, codes: &[&str]) -> Result<Value, ClientError> {
        let q = if codes.is_empty() {
            String::new()
        } else {
            format!("codes={}", codes.join(","))
        };
        Self::send(self.request(
            reqwest::Method::GET,
            &with_query("/ceph/health-explain", &q),
        ))
        .await
    }

    /// `POST /volumes`. Returns the accepted job; follow it with [`Self::wait_for_job`].
    pub async fn create_volume(&self, req: &CreateVolumeRequest) -> Result<Accepted, ClientError> {
        Self::send(self.request(reqwest::Method::POST, "/volumes").json(req)).await
    }

    /// `GET /volumes`, optionally filtered by tenant. Returned as JSON because the listing carries
    /// backend-specific fields.
    pub async fn list_volumes(&self, tenant: Option<&str>) -> Result<Value, ClientError> {
        let mut r = self.request(reqwest::Method::GET, "/volumes");
        if let Some(t) = tenant {
            r = r.query(&[("tenant", t)]);
        }
        Self::send(r).await
    }

    /// `GET /volumes` with optional tenant filter and paging; also returns `X-Total-Count`.
    pub async fn list_volumes_page(
        &self,
        tenant: Option<&str>,
        page: &ListPage,
    ) -> Result<Paged<Value>, ClientError> {
        let mut q = page.pairs();
        if let Some(t) = tenant {
            q.push(("tenant", t.to_string()));
        }
        Self::send_paged(self.request(reqwest::Method::GET, "/volumes").query(&q)).await
    }

    /// `GET /snapshots` with paging; also returns `X-Total-Count`.
    pub async fn list_snapshots_page(&self, page: &ListPage) -> Result<Paged<Value>, ClientError> {
        Self::send_paged(
            self.request(reqwest::Method::GET, "/snapshots")
                .query(&page.pairs()),
        )
        .await
    }

    /// `GET /jobs` with an optional `state` filter and paging; also returns `X-Total-Count`.
    pub async fn list_jobs_page(
        &self,
        state: Option<&str>,
        page: &ListPage,
    ) -> Result<Paged<Value>, ClientError> {
        let mut q = page.pairs();
        if let Some(s) = state {
            q.push(("state", s.to_string()));
        }
        Self::send_paged(self.request(reqwest::Method::GET, "/jobs").query(&q)).await
    }

    /// `GET /jobs/{id}`.
    pub async fn get_job(&self, id: &str) -> Result<JobRecord, ClientError> {
        Self::send(self.request(reqwest::Method::GET, &format!("/jobs/{id}"))).await
    }

    /// Poll a job every `poll` until it succeeds, fails, is cancelled, or `timeout` passes.
    /// A failed or cancelled job is an error carrying the job's own message.
    pub async fn wait_for_job(
        &self,
        id: &str,
        poll: Duration,
        timeout: Duration,
    ) -> Result<JobRecord, ClientError> {
        let started = tokio::time::Instant::now();
        loop {
            let job = self.get_job(id).await?;
            match job.state.as_str() {
                job_state::SUCCEEDED => return Ok(job),
                job_state::FAILED | "cancelled" | "canceled" => {
                    return Err(ClientError::JobFailed {
                        job_id: job.id,
                        state: job.state,
                        error: job.error.unwrap_or_default(),
                    })
                }
                _ => {}
            }
            if started.elapsed() >= timeout {
                return Err(ClientError::Timeout {
                    job_id: job.id,
                    state: job.state,
                    waited: timeout,
                });
            }
            tokio::time::sleep(poll).await;
        }
    }
}

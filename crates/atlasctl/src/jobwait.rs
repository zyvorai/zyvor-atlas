// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Follow a job the gateway queued. A `202` only says a write was accepted, so a command that
//! stopped there reported success for writes that failed a moment later.

use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde_json::Value;

const FIRST_POLL: Duration = Duration::from_millis(100);
const MAX_POLL: Duration = Duration::from_secs(2);

/// Poll `GET /api/atlas/v1/jobs/{id}` for up to `limit`. A job that failed or was cancelled is an
/// error. One that has not finished, or cannot be read, is not: the write was accepted, and the
/// notice on stderr says that its outcome is not known. stdout is left to the gateway's reply.
pub async fn follow(
    client: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    job_id: &str,
    limit: Duration,
) -> Result<()> {
    let url = format!("{base}/api/atlas/v1/jobs/{job_id}");
    let deadline = Instant::now() + limit;
    let mut pause = FIRST_POLL;
    let mut last = "its state could not be read".to_string();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        tokio::time::sleep(pause.min(left)).await;
        pause = (pause * 2).min(MAX_POLL);

        let left = deadline.saturating_duration_since(Instant::now());
        let mut req = client.get(&url).timeout(left.max(FIRST_POLL));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                last = format!("its state could not be read: {e}");
                continue;
            }
        };
        let status = resp.status();
        if !status.is_success() {
            last = format!("its state could not be read: HTTP {status}");
            // Asking again cannot fix a refusal; a rate limit or a server error can clear.
            if status.is_client_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS {
                break;
            }
            continue;
        }
        let job: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                last = format!("its state could not be read: {e}");
                continue;
            }
        };
        match job["state"].as_str() {
            Some("succeeded") => {
                eprintln!("job {job_id} succeeded");
                return Ok(());
            }
            Some(state @ ("failed" | "cancelled")) => {
                let why = job["error"].as_str().unwrap_or("no error recorded");
                bail!("job {job_id} {state}: {why}");
            }
            Some(state) => last = format!("it is still {state}"),
            None => last = "its state could not be read: no `state` in the reply".to_string(),
        }
    }
    eprintln!(
        "job {job_id} has NOT been confirmed finished ({last}); check it with `atlasctl jobs {job_id}`"
    );
    Ok(())
}

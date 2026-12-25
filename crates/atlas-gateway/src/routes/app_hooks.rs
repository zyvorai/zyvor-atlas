// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Application snapshot hooks (docs/APPLICATION_RECOVERY.md). Commands come only from the file an
//! administrator names in `ATLAS_APP_HOOKS_FILE`; no request field reaches a command line.
//!
//! Each post hook is journalled before its pre hook runs, so it also runs after a failure, a
//! dropped task or a gateway restart.

use std::future::Future;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::AnyPool;

use atlas_driver_k8s::app_hooks::ExecError;
use atlas_driver_k8s::K8sDriver;
use atlas_inventory::app_recovery::{self as catalog, HookRun};

use crate::state::AppState;

pub(super) const HOOKS_FILE_ENV: &str = "ATLAS_APP_HOOKS_FILE";
pub(super) const MAX_TARGETS: usize = 16;
const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
const MAX_TIMEOUT_SECONDS: u64 = 120;
const DEFAULT_MAX_FROZEN_SECONDS: u64 = 60;
const MAX_FROZEN_SECONDS: u64 = 300;
/// A run is taken over when its holder has not renewed for this long.
const LEASE_SECONDS: i64 = 30;
const RENEW_INTERVAL: Duration = Duration::from_secs(10);
const SWEEP_INTERVAL: Duration = Duration::from_secs(10);
/// Takeovers after which a post hook that keeps failing is reported as stuck. It is never dropped:
/// dropping it could leave the application frozen for good.
const STUCK_ATTEMPTS: i64 = 30;
/// An audit write may not hold up a thaw: the database can be the thing that is stalled.
const AUDIT_TIMEOUT: Duration = Duration::from_secs(2);

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECONDS
}

fn default_max_frozen() -> u64 {
    DEFAULT_MAX_FROZEN_SECONDS
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HookConfig {
    /// From the first pre hook until every snapshot is cut.
    #[serde(default = "default_max_frozen")]
    pub(super) max_frozen_seconds: u64,
    pub(super) hooks: Vec<Hook>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Hook {
    pub(super) name: String,
    pub(super) namespace: String,
    pub(super) pod_selector: String,
    pub(super) container: String,
    pub(super) pre: Vec<String>,
    pub(super) post: Vec<String>,
    #[serde(default = "default_timeout")]
    pub(super) timeout_seconds: u64,
}

/// One hook in one pod.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct Target {
    pub(super) hook: String,
    pub(super) pod: String,
    pub(super) container: String,
    pub(super) pre: Vec<String>,
    pub(super) post: Vec<String>,
    pub(super) timeout_seconds: u64,
}

impl Hook {
    pub(super) fn target(&self, pod: String) -> Target {
        Target {
            hook: self.name.clone(),
            pod,
            container: self.container.clone(),
            pre: self.pre.clone(),
            post: self.post.clone(),
            timeout_seconds: self.timeout_seconds,
        }
    }
}

pub(super) fn parse_config(text: &str) -> Result<HookConfig, String> {
    let config: HookConfig = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if !(5..=MAX_FROZEN_SECONDS).contains(&config.max_frozen_seconds) {
        return Err(format!(
            "max_frozen_seconds must be 5 to {MAX_FROZEN_SECONDS}"
        ));
    }
    for h in &config.hooks {
        let named = [&h.name, &h.namespace, &h.pod_selector, &h.container];
        if named.iter().any(|v| v.trim().is_empty()) {
            return Err(
                "every hook needs a name, namespace, pod_selector and container".to_string(),
            );
        }
        for argv in [&h.pre, &h.post] {
            if argv.first().is_none_or(|a| a.is_empty()) {
                return Err(format!("hook {}: pre and post need a command", h.name));
            }
        }
        if !(1..=MAX_TIMEOUT_SECONDS).contains(&h.timeout_seconds) {
            return Err(format!(
                "hook {}: timeout_seconds must be 1 to {MAX_TIMEOUT_SECONDS}",
                h.name
            ));
        }
    }
    Ok(config)
}

/// Read on every use, so an updated ConfigMap applies without a restart. `None` when unset.
pub(super) fn load_config() -> Result<Option<HookConfig>, String> {
    let Some(path) = std::env::var(HOOKS_FILE_ENV).ok().filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    parse_config(&text)
        .map(Some)
        .map_err(|e| format!("{path}: {e}"))
}

pub(super) trait HookExec: Send + Sync {
    fn exec(
        &self,
        namespace: &str,
        pod: &str,
        container: &str,
        argv: &[String],
    ) -> impl Future<Output = Result<(), ExecError>> + Send;
}

impl HookExec for K8sDriver {
    async fn exec(
        &self,
        namespace: &str,
        pod: &str,
        container: &str,
        argv: &[String],
    ) -> Result<(), ExecError> {
        self.exec_in_pod(namespace, pod, container, argv).await
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A run for this process, holding the lease from now.
pub(super) fn new_run(namespace: &str, point_id: &str, tenant: &str, actor: &str) -> HookRun {
    HookRun {
        namespace: namespace.into(),
        recovery_point_id: point_id.into(),
        tenant_id: tenant.into(),
        actor_id: actor.into(),
        targets: "[]".into(),
        owner: uuid::Uuid::new_v4().simple().to_string(),
        lease_until: now() + LEASE_SECONDS,
        attempts: 0,
    }
}

/// Renews the lease until dropped, including when the owning task unwinds.
struct Heartbeat(tokio::task::JoinHandle<()>);

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn heartbeat(pool: AnyPool, namespace: String, owner: String) -> Heartbeat {
    Heartbeat(tokio::spawn(async move {
        loop {
            tokio::time::sleep(RENEW_INTERVAL).await;
            match catalog::renew_hook_run(&pool, &namespace, &owner, now() + LEASE_SECONDS).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => tracing::warn!("renew hook lease of {namespace}: {e}"),
            }
        }
    }))
}

async fn audit(pool: &AnyPool, run: &HookRun, status: &str, detail: Value) {
    let write = atlas_inventory::audit::record(
        pool,
        Some(&run.tenant_id),
        &run.actor_id,
        "app_recovery.hook",
        "app_recovery_point",
        &run.recovery_point_id,
        status,
        Some(detail),
        None,
    );
    match tokio::time::timeout(AUDIT_TIMEOUT, write).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!("audit hook of {}: {e}", run.recovery_point_id),
        Err(_) => tracing::warn!("audit hook of {}: timed out", run.recovery_point_id),
    }
}

/// One hook command, bounded by its timeout and audited. The argv is not logged.
async fn execute<E: HookExec>(
    pool: &AnyPool,
    exec: &E,
    run: &HookRun,
    target: &Target,
    phase: &str,
) -> Result<(), ExecError> {
    let argv = if phase == "pre" {
        &target.pre
    } else {
        &target.post
    };
    let detail = json!({
        "namespace": run.namespace, "hook": target.hook, "pod": target.pod,
        "container": target.container, "phase": phase,
    });
    audit(pool, run, "started", detail.clone()).await;
    let limit = Duration::from_secs(target.timeout_seconds);
    let result = tokio::time::timeout(
        limit,
        exec.exec(&run.namespace, &target.pod, &target.container, argv),
    )
    .await
    .unwrap_or_else(|_| {
        Err(ExecError::Unknown(format!(
            "timed out after {}s",
            target.timeout_seconds
        )))
    });
    let mut detail = detail;
    if let Err(e) = &result {
        detail["error"] = json!(e.to_string());
    }
    let status = if result.is_ok() {
        "succeeded"
    } else {
        "failed"
    };
    audit(pool, run, status, detail).await;
    result
}

/// Run the post hooks in reverse order. Returns those that must be tried again, with the errors.
async fn thaw<E: HookExec>(
    pool: &AnyPool,
    exec: &E,
    run: &HookRun,
    targets: &[Target],
) -> (Vec<Target>, Vec<String>) {
    let mut left = Vec::new();
    let mut errors = Vec::new();
    for t in targets.iter().rev() {
        match execute(pool, exec, run, t, "post").await {
            // A pod that is gone has nothing left frozen.
            Ok(()) | Err(ExecError::PodGone) => {}
            Err(e) => {
                errors.push(format!("post hook {} in pod {}: {e}", t.hook, t.pod));
                left.push(t.clone());
            }
        }
    }
    left.reverse();
    (left, errors)
}

async fn save_targets(pool: &AnyPool, run: &HookRun, targets: &[Target]) -> Result<bool, String> {
    let targets = serde_json::to_string(targets).map_err(|e| e.to_string())?;
    catalog::set_hook_targets(pool, &run.namespace, &run.owner, &targets)
        .await
        .map_err(|e| e.to_string())
}

/// Pre hooks, then `work` (which cuts the snapshots), then post hooks whatever happened. `Ok` means
/// every hook succeeded and `work` finished within `max_frozen` of the first pre hook.
///
/// A pre hook that was cut off, or ended without an exit status, may still freeze after its post
/// hook ran. Its run is then kept, and the sweeper runs the post hook once more later.
///
/// `run` must already be claimed. On success, and after a failure whose post hooks all ran, the
/// caller releases it once it has recorded the outcome; otherwise the sweeper retries the rest.
pub(super) async fn run_hooked<E, F>(
    pool: &AnyPool,
    exec: &E,
    run: &HookRun,
    targets: &[Target],
    max_frozen: Duration,
    work: F,
) -> Result<(), String>
where
    E: HookExec,
    F: Future<Output = Result<(), String>> + Send,
{
    let heartbeat = heartbeat(pool.clone(), run.namespace.clone(), run.owner.clone());
    let mut attempted = 0;
    // The pre hook that was started and has not reported how it ended.
    let mut unsettled: Option<usize> = None;
    let frozen = async {
        for (i, t) in targets.iter().enumerate() {
            // Journal first: a pre hook that dies half way still needs its post hook.
            if !save_targets(pool, run, &targets[..=i]).await? {
                return Err("the hook run was taken over".to_string());
            }
            attempted = i + 1;
            unsettled = Some(i);
            let ran = execute(pool, exec, run, t, "pre").await;
            if !matches!(ran, Err(ExecError::Unknown(_))) {
                unsettled = None;
            }
            ran.map_err(|e| format!("pre hook {} in pod {}: {e}", t.hook, t.pod))?;
        }
        work.await
    };
    let mut result = tokio::time::timeout(max_frozen, frozen)
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "not finished within max_frozen_seconds ({})",
                max_frozen.as_secs()
            ))
        });

    let (mut left, errors) = thaw(pool, exec, run, &targets[..attempted]).await;
    let late = unsettled.map(|i| &targets[i]);
    if let Some(t) = late {
        if !left.contains(t) {
            left.push(t.clone());
        }
    }
    // A run that was taken over may have been thawed before the snapshots were cut.
    let owned = save_targets(pool, run, &left).await.unwrap_or(false);
    if !owned && result.is_ok() {
        result = Err("the hook run was taken over while the snapshots were cut".into());
    }
    // Stop renewing before the lease is set to when the sweeper should next act.
    drop(heartbeat);
    let next = if !errors.is_empty() {
        Some(0)
    } else {
        late.map(|t| now() + (t.timeout_seconds as i64).max(LEASE_SECONDS))
    };
    if let Some(at) = next {
        if let Err(e) = catalog::renew_hook_run(pool, &run.namespace, &run.owner, at).await {
            tracing::warn!("release hook lease of {}: {e}", run.namespace);
        }
    }
    if errors.is_empty() {
        return result;
    }
    let mut all: Vec<String> = result.err().into_iter().collect();
    all.extend(errors);
    Err(all.join("; "))
}

/// Finish the runs nobody is working on: the gateway stopped, or a post hook failed. One run that
/// cannot be handled does not stop the others.
pub(super) async fn sweep<E: HookExec>(pool: &AnyPool, exec: &E) -> anyhow::Result<()> {
    for expired in catalog::expired_hook_runs(pool, now()).await? {
        let namespace = expired.namespace.clone();
        if let Err(e) = sweep_run(pool, exec, expired).await {
            tracing::warn!(namespace, "application hook recovery: {e:#}");
        }
    }
    Ok(())
}

async fn sweep_run<E: HookExec>(pool: &AnyPool, exec: &E, expired: HookRun) -> anyhow::Result<()> {
    let owner = uuid::Uuid::new_v4().simple().to_string();
    let lease = now() + LEASE_SECONDS;
    if !catalog::take_over_hook_run(pool, &expired, &owner, now(), lease).await? {
        return Ok(());
    }
    let run = HookRun {
        owner,
        lease_until: lease,
        attempts: expired.attempts + 1,
        ..expired
    };
    let heartbeat = heartbeat(pool.clone(), run.namespace.clone(), run.owner.clone());
    let targets: Vec<Target> = serde_json::from_str(&run.targets)?;
    let (left, errors) = thaw(pool, exec, &run, &targets).await;
    drop(heartbeat);
    if let Err(e) = fail_interrupted(pool, &run).await {
        tracing::warn!(
            "mark recovery point {} failed: {e:#}",
            run.recovery_point_id
        );
    }
    if left.is_empty() {
        catalog::release_hook_run(pool, &run.namespace, &run.owner).await?;
        return Ok(());
    }
    if run.attempts == STUCK_ATTEMPTS {
        tracing::error!(
            namespace = run.namespace,
            "post hooks keep failing, check the application by hand: {}",
            errors.join("; ")
        );
        audit(
            pool,
            &run,
            "stuck",
            json!({ "namespace": run.namespace, "errors": errors }),
        )
        .await;
    }
    save_targets(pool, &run, &left)
        .await
        .map_err(anyhow::Error::msg)?;
    let retry = now() + (15 * run.attempts).min(600);
    catalog::renew_hook_run(pool, &run.namespace, &run.owner, retry).await?;
    Ok(())
}

/// A point still `creating` when its run is swept was never finished, so it is not usable.
async fn fail_interrupted(pool: &AnyPool, run: &HookRun) -> anyhow::Result<()> {
    if let Some(p) = catalog::get(pool, &run.recovery_point_id).await? {
        if p.status == "creating" {
            catalog::update(
                pool,
                &p.id,
                "failed",
                &p.volumes,
                Some("the capture was interrupted while application hooks were running"),
            )
            .await?;
        }
    }
    Ok(())
}

/// Sweep for as long as the gateway runs. Every replica may: taking over a run is atomic.
pub(crate) fn spawn_hook_recovery(s: AppState) {
    if s.k8s.is_none() {
        return;
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_INTERVAL);
        loop {
            tick.tick().await;
            if let Some(k8s) = s.k8s.as_deref() {
                if let Err(e) = sweep(&s.pool, k8s).await {
                    tracing::warn!("application hook recovery: {e:#}");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Records each command; `fail` and `hang` name commands that do so.
    #[derive(Default)]
    struct Fake {
        ran: Mutex<Vec<String>>,
        fail: Option<&'static str>,
        hang: Option<&'static str>,
    }

    impl HookExec for Fake {
        async fn exec(
            &self,
            _namespace: &str,
            _pod: &str,
            _container: &str,
            argv: &[String],
        ) -> Result<(), ExecError> {
            self.ran.lock().unwrap().push(argv[0].clone());
            if self.hang == Some(argv[0].as_str()) {
                std::future::pending::<()>().await;
            }
            match self.fail {
                Some(f) if f == argv[0] => Err(ExecError::Failed("exit 1".into())),
                _ => Ok(()),
            }
        }
    }

    impl Fake {
        fn ran(&self) -> Vec<String> {
            self.ran.lock().unwrap().clone()
        }
    }

    fn target(n: u8) -> Target {
        Target {
            hook: format!("h{n}"),
            pod: format!("p{n}"),
            container: "c".into(),
            pre: vec![format!("pre{n}")],
            post: vec![format!("post{n}")],
            timeout_seconds: 1,
        }
    }

    async fn pool() -> (AnyPool, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("h.db").display());
        let pool = atlas_inventory::connect(&url).await.unwrap();
        atlas_inventory::migrate(&pool, &url).await.unwrap();
        (pool, dir)
    }

    async fn claimed(pool: &AnyPool) -> HookRun {
        let run = new_run("shop", "arp_1", "global", "tester");
        assert!(catalog::claim_hook_run(pool, &run).await.unwrap());
        run
    }

    const WINDOW: Duration = Duration::from_secs(20);

    #[tokio::test]
    async fn hooks_wrap_the_work_in_order() {
        let (pool, _dir) = pool().await;
        let run = claimed(&pool).await;
        let fake = Fake::default();
        let targets = [target(1), target(2)];
        let work = async {
            assert_eq!(fake.ran(), ["pre1", "pre2"]);
            Ok(())
        };
        run_hooked(&pool, &fake, &run, &targets, WINDOW, work)
            .await
            .unwrap();
        assert_eq!(fake.ran(), ["pre1", "pre2", "post2", "post1"]);
    }

    #[tokio::test]
    async fn a_failed_pre_hook_skips_the_work_and_still_thaws() {
        let (pool, _dir) = pool().await;
        let run = claimed(&pool).await;
        let fake = Fake {
            fail: Some("pre1"),
            ..Default::default()
        };
        let worked = Mutex::new(false);
        let work = async {
            *worked.lock().unwrap() = true;
            Ok(())
        };
        let error = run_hooked(&pool, &fake, &run, &[target(1), target(2)], WINDOW, work)
            .await
            .unwrap_err();
        assert!(error.contains("pre hook h1"), "{error}");
        assert!(!*worked.lock().unwrap());
        assert_eq!(fake.ran(), ["pre1", "post1"]);
    }

    #[tokio::test]
    async fn a_hung_pre_hook_times_out_and_thaws() {
        let (pool, _dir) = pool().await;
        let run = claimed(&pool).await;
        let fake = Fake {
            hang: Some("pre1"),
            ..Default::default()
        };
        let error = run_hooked(&pool, &fake, &run, &[target(1)], WINDOW, async { Ok(()) })
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert_eq!(fake.ran(), ["pre1", "post1"]);

        // The command may still be running in the pod, so the run is kept and thawed again.
        assert!(!catalog::claim_hook_run(&pool, &run).await.unwrap());
        let later = Fake::default();
        sweep(&pool, &later).await.unwrap();
        assert!(later.ran().is_empty(), "not before the delay");
        catalog::renew_hook_run(&pool, "shop", &run.owner, 0)
            .await
            .unwrap();
        sweep(&pool, &later).await.unwrap();
        assert_eq!(later.ran(), ["post1"]);
        claimed(&pool).await;
    }

    #[tokio::test]
    async fn a_pre_hook_cut_off_by_the_frozen_window_is_thawed_again() {
        let (pool, _dir) = pool().await;
        let run = claimed(&pool).await;
        let fake = Fake {
            hang: Some("pre2"),
            ..Default::default()
        };
        let slow = Target {
            timeout_seconds: 60,
            ..target(2)
        };
        let targets = [target(1), slow];
        let window = Duration::from_secs(3);
        let error = run_hooked(&pool, &fake, &run, &targets, window, async { Ok(()) })
            .await
            .unwrap_err();
        assert!(error.contains("max_frozen_seconds"), "{error}");
        assert_eq!(fake.ran(), ["pre1", "pre2", "post2", "post1"]);
        catalog::renew_hook_run(&pool, "shop", &run.owner, 0)
            .await
            .unwrap();
        let later = Fake::default();
        sweep(&pool, &later).await.unwrap();
        assert_eq!(later.ran(), ["post2"]);
    }

    #[tokio::test]
    async fn a_post_hook_that_keeps_failing_is_never_dropped() {
        let (pool, _dir) = pool().await;
        let mut run = new_run("shop", "arp_1", "global", "tester");
        run.attempts = STUCK_ATTEMPTS + 5;
        run.lease_until = 0;
        run.targets = serde_json::to_string(&[target(1)]).unwrap();
        assert!(catalog::claim_hook_run(&pool, &run).await.unwrap());
        let fake = Fake {
            fail: Some("post1"),
            ..Default::default()
        };
        sweep(&pool, &fake).await.unwrap();
        assert_eq!(fake.ran(), ["post1"]);
        assert!(!catalog::claim_hook_run(&pool, &run).await.unwrap());
    }

    #[tokio::test]
    async fn a_failed_post_hook_is_retried_by_the_sweeper() {
        let (pool, _dir) = pool().await;
        let run = claimed(&pool).await;
        let fake = Fake {
            fail: Some("post1"),
            ..Default::default()
        };
        run_hooked(&pool, &fake, &run, &[target(1)], WINDOW, async { Ok(()) })
            .await
            .unwrap_err();
        let healthy = Fake::default();
        sweep(&pool, &healthy).await.unwrap();
        assert_eq!(healthy.ran(), ["post1"]);
        // Released, so the namespace can be captured again.
        claimed(&pool).await;
    }

    #[tokio::test]
    async fn an_abandoned_run_is_thawed_and_a_live_one_is_left_alone() {
        let (pool, _dir) = pool().await;
        let run = claimed(&pool).await;
        assert!(save_targets(&pool, &run, &[target(1)]).await.unwrap());
        let fake = Fake::default();
        sweep(&pool, &fake).await.unwrap();
        assert!(fake.ran().is_empty());
        assert!(!catalog::claim_hook_run(&pool, &run).await.unwrap());
        // What a restarted gateway finds: nobody renews the lease.
        catalog::renew_hook_run(&pool, "shop", &run.owner, 0)
            .await
            .unwrap();
        sweep(&pool, &fake).await.unwrap();
        assert_eq!(fake.ran(), ["post1"]);
    }

    #[test]
    fn config_is_validated() {
        let ok = r#"{"hooks":[{"name":"db","namespace":"shop","pod_selector":"app=db",
                    "container":"db","pre":["a"],"post":["b"]}]}"#;
        let config = parse_config(ok).unwrap();
        assert_eq!(config.max_frozen_seconds, DEFAULT_MAX_FROZEN_SECONDS);
        assert_eq!(config.hooks[0].timeout_seconds, DEFAULT_TIMEOUT_SECONDS);
        assert!(parse_config(&ok.replace(r#"["b"]"#, "[]")).is_err());
        assert!(parse_config(&ok.replace("app=db", "")).is_err());
        assert!(parse_config(&ok.replace(r#""pre""#, r#""timeout_seconds":600,"pre""#)).is_err());
        assert!(parse_config(r#"{"max_frozen_seconds":0,"hooks":[]}"#).is_err());
    }
}

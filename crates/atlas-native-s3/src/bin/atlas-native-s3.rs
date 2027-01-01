// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! `atlas-native-s3 --endpoint https://node:7400 --buckets-file buckets.json --credentials-file
//! credentials.json`: serves atlas-native filesystems over the S3 API (path-style, and
//! virtual-hosted style for `--domain`). Runs until SIGTERM or SIGINT, then finishes in-flight
//! requests and closes its cluster sessions.

use std::{
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use atlas_native::TlsIdentity;
use atlas_native_fuse::{
    client::{read_identity_files, Client, ClientConfig},
    direct_write::DirectWrites,
    ops::{rdma_config, DirectReads, Ops, OpsConfig},
};
use atlas_native_s3::{
    audit::{AuditLog, ConnInfo, Front},
    config::{self, BucketSpec, CredentialSpec},
    iam::{self, Iam},
    metrics::{self, Metrics, Pass},
    notify::{NotificationsSpec, Notifier},
    service::Gateway,
    sse::{KeyProvider, LocalKeys, Sse, VaultArgs},
    store::Bucket,
};
use clap::Parser;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as ConnBuilder,
};
use s3s::{auth::SimpleAuth, host::MultiDomain};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// How often temporary files that could not be removed are tried again.
const LEFTOVER_RETRY: Duration = Duration::from_secs(30);

/// How long queued event notifications get at shutdown.
const NOTIFY_GRACE: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(version, about = "Serve atlas-native filesystems over the S3 API")]
struct Args {
    /// Metadata node base URL; repeat (or comma-separate) for every node.
    #[arg(
        long,
        env = "ATLAS_NATIVE_ENDPOINTS",
        value_delimiter = ',',
        required = true
    )]
    endpoint: Vec<String>,
    /// File holding the cluster API bearer token.
    #[arg(long, env = "ATLAS_NATIVE_TOKEN_FILE")]
    token_file: Option<PathBuf>,
    /// PEM CA bundle for HTTPS endpoints.
    #[arg(long)]
    ca_file: Option<PathBuf>,
    /// PEM client certificate and key for nodes that require mTLS: one file holding both, or
    /// this flag twice (the certificate file, then the key file).
    #[arg(long)]
    identity_file: Vec<PathBuf>,
    /// JSON list of buckets: `[{"bucket": "team-share", "fs": "team-share"}]`.
    #[arg(long)]
    buckets_file: PathBuf,
    /// JSON list of access keys: `[{"access_key": "...", "secret_key": "..."}]`.
    #[arg(long)]
    credentials_file: PathBuf,
    /// JSON file of webhook destinations for bucket event notifications (off without it). It
    /// holds signing secrets.
    #[arg(long, env = "ATLAS_NATIVE_S3_NOTIFICATIONS_FILE")]
    notifications_file: Option<PathBuf>,
    /// JSON access policies for keys and buckets, and OIDC roles (`docs/NATIVE_S3_ACCESS.md`).
    #[arg(long)]
    iam_file: Option<PathBuf>,
    /// File of at least 32 random bytes that signs temporary credentials; the same on every
    /// replica. Needed when the IAM file has `oidc`.
    #[arg(long, requires = "iam_file")]
    sts_key_file: Option<PathBuf>,
    /// Append one JSON record per request to this file (`-`: standard output).
    #[arg(long)]
    audit_log: Option<PathBuf>,
    #[arg(long, default_value = "0.0.0.0:9000")]
    listen: SocketAddr,
    /// Serve Prometheus metrics at `/metrics` on this address, a listener of its own: plain
    /// HTTP without authentication. Off without it.
    #[arg(long, env = "ATLAS_NATIVE_S3_METRICS_LISTEN")]
    metrics_listen: Option<SocketAddr>,
    /// Serve HTTPS with this PEM certificate chain (and `--tls-key`).
    #[arg(long, requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// Offer SSE-S3, with the keys in this file:
    /// `{"active": "k1", "keys": {"k1": "<64 hex characters>"}}`. Off without it.
    #[arg(long, conflicts_with = "sse_s3_vault_address")]
    sse_s3_key_file: Option<PathBuf>,
    #[command(flatten)]
    vault: VaultArgs,
    /// Offer SSE-C. Needs `--tls-cert`: customer keys are accepted over HTTPS only.
    #[arg(long, requires = "tls_cert")]
    sse_c: bool,
    /// Domain for virtual-hosted-style requests (`<bucket>.<domain>`); repeatable.
    #[arg(long)]
    domain: Vec<String>,
    /// Owner of the files and directories the gateway creates.
    #[arg(long, default_value_t = 0)]
    uid: u32,
    #[arg(long, default_value_t = 0)]
    gid: u32,
    /// Keep retrying through elections and unreachable nodes for this long before failing a call.
    #[arg(long, default_value_t = 30)]
    retry_secs: u64,
    /// Largest single request to the cluster; keep at or below the nodes' `max_request_bytes`.
    #[arg(long, default_value_t = 8 << 20)]
    max_io_bytes: usize,
    /// Read object data straight from the data nodes (verified by checksum, falling back to the
    /// metadata leader on any failure). Needs network access to the data nodes. Off by default.
    #[arg(long)]
    direct_reads: bool,
    /// Write whole extents straight to the data nodes under short-lived write grants, leaving
    /// the metadata leader to allocate and commit; everything else, and any failure, still goes
    /// through the leader. Needs network access to the data nodes and a cluster configured with
    /// `grant_key_file`. Off by default.
    #[arg(long)]
    direct_writes: bool,
    /// Reach the data nodes over RDMA for `--direct-reads` / `--direct-writes`, falling back to
    /// TCP per connection. RDMA is plaintext, so this is refused when the data-node connections
    /// use TLS. Needs a build with `--features rdma` and nodes started with
    /// `ATLAS_NATIVE_RDMA=1`. Off by default.
    #[arg(long)]
    rdma: bool,
    /// GID table index of the local RDMA port (RoCE routes by GID; see `show_gids`).
    #[arg(long, default_value_t = 1, requires = "rdma")]
    rdma_gid_index: u32,
    /// With `--direct-reads`: read full copies on this data-node host first.
    #[arg(long, requires = "direct_reads")]
    prefer_host: Option<String>,
    /// PEM CA bundle for data nodes that use mTLS; `--ca-file` if not given.
    #[arg(long, conflicts_with = "data_plaintext")]
    data_ca_file: Option<PathBuf>,
    /// PEM client certificate and key for data nodes that use mTLS, given like
    /// `--identity-file` (which is used if this is not given).
    #[arg(long, conflicts_with = "data_plaintext")]
    data_identity_file: Vec<PathBuf>,
    /// Connect to the data nodes without TLS even though `--ca-file` and `--identity-file` are
    /// given (the HTTP API uses mTLS and the data nodes do not).
    #[arg(long)]
    data_plaintext: bool,
    /// Give up on a data-node connect or request after this long and use the leader instead.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..))]
    data_timeout_secs: u64,
    /// Apply bucket lifecycle rules this often (they delete objects). 0 = never.
    #[arg(long, default_value_t = 0)]
    lifecycle_interval_secs: u64,
    /// With `--lifecycle-interval-secs`: log what the rules would delete, and delete nothing.
    #[arg(long, requires = "lifecycle_interval_secs")]
    lifecycle_dry_run: bool,
}

fn read(path: &PathBuf, what: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{what} {}: {e}", path.display()))
}

/// The client identity for the data nodes, if their connections are to use TLS. As for a
/// mount, it takes both a CA and a certificate; the `--data-*` files override the API's.
fn data_identity(args: &Args) -> Result<Option<Arc<TlsIdentity>>, String> {
    if args.data_plaintext || !(args.direct_reads || args.direct_writes) {
        return Ok(None);
    }
    let ca = args
        .data_ca_file
        .as_ref()
        .or(args.ca_file.as_ref())
        .map(|p| read(p, "CA file"))
        .transpose()?;
    let id = read_identity_files(if args.data_identity_file.is_empty() {
        &args.identity_file
    } else {
        &args.data_identity_file
    })?;
    match (ca, id) {
        (Some(ca), Some(id)) => TlsIdentity::from_pem(&ca, &id, &id)
            .map(|i| Some(Arc::new(i)))
            // The error can quote the file, which holds a private key.
            .map_err(|_| {
                "data-node identity: the CA or identity file is not a usable PEM certificate and key"
                    .into()
            }),
        _ if args.data_ca_file.is_some() || !args.data_identity_file.is_empty() => {
            Err("TLS to the data nodes needs both a CA file and an identity file".into())
        }
        _ => Ok(None),
    }
}

/// How every bucket's cluster client behaves.
fn ops_config(args: &Args) -> Result<OpsConfig, String> {
    let identity = data_identity(args)?;
    let rdma = rdma_config(
        args.rdma,
        args.direct_reads || args.direct_writes,
        identity.is_some(),
        args.rdma_gid_index,
    )?;
    let timeout = Duration::from_secs(args.data_timeout_secs);
    let cfg = OpsConfig {
        max_io_bytes: args.max_io_bytes,
        // Under cache leases nothing this gateway caches is ever stale, whatever other
        // gateways, NFS or FUSE clients change.
        cache_leases: true,
        // Readahead windows are not covered by leases; objects are read in large chunks.
        readahead_bytes: 0,
        lock_waiters: 0,
        direct_reads: args.direct_reads.then(|| DirectReads {
            identity: identity.clone(),
            timeout,
            prefer_host: args.prefer_host.clone(),
            rdma: rdma.clone(),
        }),
        direct_writes: args.direct_writes.then(|| DirectWrites {
            identity,
            timeout,
            rdma,
        }),
        ..OpsConfig::default()
    };
    cfg.validate()?;
    Ok(cfg)
}

fn bucket(args: &Args, ops_cfg: &OpsConfig, spec: &BucketSpec) -> Result<Bucket, String> {
    let mut cfg = ClientConfig::new(args.endpoint.clone());
    cfg.token = args
        .token_file
        .as_ref()
        .map(|p| read(p, "token file").map(|t| String::from_utf8_lossy(&t).trim().to_string()))
        .transpose()?;
    cfg.ca_pem = args
        .ca_file
        .as_ref()
        .map(|p| read(p, "CA file"))
        .transpose()?;
    cfg.identity_pem = read_identity_files(&args.identity_file)?;
    cfg.retry_for = Duration::from_secs(args.retry_secs);
    let client = Client::new(cfg).map_err(|e| e.to_string())?;
    let ops = Ops::new(client, spec.target(), ops_cfg.clone());
    ops.getattr(atlas_native::ROOT_INO).map_err(|e| {
        format!(
            "bucket {}: filesystem {} is not reachable (errno {e})",
            spec.bucket,
            ops.fs()
        )
    })?;
    let b = Bucket {
        name: spec.bucket.clone(),
        ops,
        read_only: spec.read_only,
        uid: args.uid,
        gid: args.gid,
        leftovers: Default::default(),
    };
    b.stamp_created()
        .map_err(|e| format!("bucket {}: {e}", spec.bucket))?;
    Ok(b)
}

fn sse(args: &Args) -> Result<Sse, String> {
    let provider = args
        .sse_s3_key_file
        .as_ref()
        .map(|p| {
            LocalKeys::load(p)
                .map(|k| Arc::new(k) as Arc<dyn KeyProvider>)
                .map_err(|e| format!("SSE-S3 key file {}: {e}", p.display()))
        })
        .transpose()?;
    let provider = match provider {
        Some(p) => Some(p),
        // Its HTTP client may not be built on an async thread.
        None => tokio::task::block_in_place(|| args.vault.provider())
            .map_err(|e| format!("SSE-S3 Vault: {e}"))?
            .map(|k| Arc::new(k) as Arc<dyn KeyProvider>),
    };
    Ok(Sse::new(provider, args.sse_c))
}

/// The log filter with SSE-C on: the HTTP libraries print request headers, the customer key
/// among them, below `warn`, so whatever `RUST_LOG` asks of them is replaced.
fn without_header_logs(filter: &str) -> String {
    let quiet = ["s3s", "hyper", "h2"];
    filter
        .split(',')
        .filter(|d| !quiet.iter().any(|q| d.trim().starts_with(q)))
        .map(str::to_string)
        .chain(quiet.iter().map(|q| format!("{q}=warn")))
        .collect::<Vec<_>>()
        .join(",")
}

/// What to say about a PEM file that cannot be read. The parser's own errors can quote the
/// file, and a damaged key file (its newlines lost, say) would be printed whole.
fn pem_error(e: rustls::pki_types::pem::Error) -> String {
    match e {
        rustls::pki_types::pem::Error::Io(e) => e.to_string(),
        rustls::pki_types::pem::Error::NoItemsFound => "no items found".into(),
        _ => "not valid PEM".into(),
    }
}

fn tls(args: &Args) -> Result<Option<TlsAcceptor>, String> {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let (Some(cert), Some(key)) = (&args.tls_cert, &args.tls_key) else {
        return Ok(None);
    };
    let certs = CertificateDer::pem_file_iter(cert)
        .and_then(|i| i.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("TLS certificate {}: {}", cert.display(), pem_error(e)))?;
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| format!("TLS key {}: {}", key.display(), pem_error(e)))?;
    // rustls 0.23.49 deprecates `ServerConfig::builder()`; pass the same ring provider that
    // `main` installs. The classical-only provider is what the data path speaks today.
    #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS: {e}"))?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Some(TlsAcceptor::from(Arc::new(cfg))))
}

/// Says when direct reads or writes fell back to the leader since the last time: it works,
/// but not the way it was configured to (see docs/NATIVE_S3.md).
fn report_fallbacks(b: &Bucket, seen: &mut (u64, u64)) {
    let (writes, write_fallbacks) = b.ops.direct_write_counts();
    let reads = b.ops.direct_fallbacks();
    if (reads, write_fallbacks) != *seen {
        tracing::warn!(
            bucket = %b.name,
            read_fallbacks = reads - seen.0,
            write_fallbacks = write_fallbacks - seen.1,
            direct_writes_total = writes,
            "direct data-node I/O fell back to the metadata leader"
        );
        *seen = (reads, write_fallbacks);
    }
}

/// Lifecycle passes over every writable bucket until `stop`. The first one starts after a random
/// part of the interval, so that replicas started together do not all walk at once.
async fn run_lifecycle(
    buckets: Vec<Arc<Bucket>>,
    interval: Duration,
    dry_run: bool,
    stop: Arc<AtomicBool>,
    metrics: Option<Arc<Metrics>>,
) {
    let mut wait = interval.mul_f64(f64::from(uuid::Uuid::new_v4().as_bytes()[0]) / 256.0);
    loop {
        let until = tokio::time::Instant::now() + wait;
        while tokio::time::Instant::now() < until {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500).min(interval)).await;
        }
        wait = interval;
        for b in &buckets {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let (bucket, stop) = (b.clone(), stop.clone());
            let result =
                tokio::task::spawn_blocking(move || bucket.apply_lifecycle(None, dry_run, &stop))
                    .await;
            if let Some(m) = &metrics {
                let pass = match &result {
                    Ok(Ok(r)) => Pass::Done(*r),
                    Ok(Err(_)) => Pass::Failed,
                    Err(_) => Pass::Panicked,
                };
                m.lifecycle_pass(&b.name, pass);
            }
            match result {
                Ok(Ok(r)) if r != Default::default() => tracing::info!(
                    bucket = %b.name,
                    dry_run,
                    expired = r.expired,
                    expired_bytes = r.expired_bytes,
                    delete_markers = r.delete_markers,
                    noncurrent_expired = r.noncurrent_expired,
                    noncurrent_bytes = r.noncurrent_bytes,
                    expired_delete_markers = r.expired_delete_markers,
                    aborted_uploads = r.aborted_uploads,
                    locked = r.locked,
                    changed = r.changed,
                    failed = r.failed,
                    "lifecycle pass"
                ),
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    tracing::warn!(bucket = %b.name, error = %e, "lifecycle pass failed");
                }
                Err(_) => tracing::warn!(bucket = %b.name, "lifecycle pass panicked"),
            }
        }
    }
}

async fn run(args: Args) -> Result<(), String> {
    let specs: Vec<BucketSpec> = serde_json::from_slice(&read(&args.buckets_file, "buckets file")?)
        .map_err(|e| format!("buckets file: {e}"))?;
    config::validate_buckets(&specs)?;
    // The parse error never quotes the file: it holds secrets.
    let creds: Vec<CredentialSpec> =
        serde_json::from_slice(&read(&args.credentials_file, "credentials file")?).map_err(
            |e| {
                format!(
                    "credentials file is not a valid list of access keys (line {})",
                    e.line()
                )
            },
        )?;
    let grants = config::grants(&creds, &specs)?;
    let mut auth = SimpleAuth::new();
    // Read before anything is served: a policy that cannot be applied stops the start.
    let iam = args
        .iam_file
        .as_ref()
        .map(|path| {
            let sts_key = args
                .sts_key_file
                .as_ref()
                .map(|p| read(p, "STS key file"))
                .transpose()?;
            Iam::parse(
                &read(path, "IAM file")?,
                path.parent().unwrap_or(std::path::Path::new(".")),
                &creds.iter().map(|c| c.access_key.as_str()).collect(),
                &specs.iter().map(|s| s.bucket.as_str()).collect(),
                sts_key.as_deref(),
            )
            .map_err(|e| format!("IAM file: {e}"))
        })
        .transpose()?;
    let audit = args
        .audit_log
        .as_ref()
        .map(|p| AuditLog::open(p).map_err(|e| format!("audit log {}: {e}", p.display())))
        .transpose()?;
    for c in creds {
        auth.register(c.access_key, c.secret_key.into());
    }
    let ops_cfg = ops_config(&args)?;
    let buckets = {
        let (args, ops_cfg) = (&args, &ops_cfg);
        let specs = specs.clone();
        tokio::task::block_in_place(|| {
            specs
                .iter()
                .map(|s| bucket(args, ops_cfg, s))
                .collect::<Result<Vec<_>, _>>()
        })?
    };
    let mut gateway = Gateway::new(buckets, Some(grants)).with_sse(sse(&args)?);
    if let Some(iam) = iam {
        gateway = gateway.with_iam(iam);
    }
    let notifier = match &args.notifications_file {
        Some(path) => {
            // The parse error never quotes the file: it holds secrets.
            let spec: NotificationsSpec =
                serde_json::from_slice(&read(path, "notifications file")?)
                    .map_err(|e| format!("notifications file is not valid (line {})", e.line()))?;
            let names = specs.iter().map(|s| s.bucket.as_str()).collect();
            let notifier = Notifier::start(spec, &names)?;
            gateway = gateway.with_notifications(notifier.clone());
            Some(notifier)
        }
        None => None,
    };
    let service = {
        let mut b = iam::service_builder(gateway.clone(), auth);
        if !args.domain.is_empty() {
            b.set_host(MultiDomain::new(&args.domain).map_err(|e| format!("--domain: {e}"))?);
        }
        b.build()
    };
    let acceptor = tls(&args)?;
    let listener = TcpListener::bind(args.listen)
        .await
        .map_err(|e| format!("listen {}: {e}", args.listen))?;
    // Bound before anything is served: an address that cannot be had stops the start.
    let metrics_listener = match args.metrics_listen {
        Some(at) => Some(
            TcpListener::bind(at)
                .await
                .map_err(|e| format!("metrics listen {at}: {e}"))?,
        ),
        None => None,
    };
    let metrics = metrics_listener.as_ref().map(|_| Arc::<Metrics>::default());
    if let (Some(m), true) = (&metrics, args.lifecycle_interval_secs > 0) {
        m.lifecycle_enabled(
            gateway.buckets().map(|b| b.name.as_str()),
            args.lifecycle_dry_run,
        );
    }
    let exporter = metrics_listener
        .zip(metrics.clone())
        .map(|(listener, metrics)| {
            let (gateway, notifier, audit) = (gateway.clone(), notifier.clone(), audit.clone());
            let page =
                move || metrics.render(gateway.buckets(), notifier.as_deref(), audit.as_ref());
            tokio::spawn(metrics::serve(listener, Arc::new(page)))
        });
    tracing::info!(
        metrics_listen = args.metrics_listen.map(tracing::field::display),
        listen = %args.listen,
        tls = acceptor.is_some(),
        sse_s3 = args.sse_s3_key_file.is_some() || args.vault.sse_s3_vault_address.is_some(),
        sse_c = args.sse_c,
        buckets = specs.len(),
        direct_reads = args.direct_reads,
        direct_writes = args.direct_writes,
        rdma = args.rdma,
        "serving S3"
    );
    let sweeper = {
        let buckets: Vec<_> = gateway.buckets().cloned().collect();
        tokio::spawn(async move {
            let mut seen = vec![(0, 0); buckets.len()];
            loop {
                tokio::time::sleep(LEFTOVER_RETRY).await;
                for (b, seen) in buckets.iter().zip(&mut seen) {
                    report_fallbacks(b, seen);
                    let b = b.clone();
                    let _ = tokio::task::spawn_blocking(move || b.remove_leftovers()).await;
                }
            }
        })
    };
    let stop = Arc::new(AtomicBool::new(false));
    let lifecycle = (args.lifecycle_interval_secs > 0).then(|| {
        let buckets: Vec<_> = gateway.buckets().cloned().collect();
        tokio::spawn(run_lifecycle(
            buckets,
            Duration::from_secs(args.lifecycle_interval_secs),
            args.lifecycle_dry_run,
            stop.clone(),
            metrics.clone(),
        ))
    });
    let http = ConnBuilder::new(TokioExecutor::new());
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| format!("signal handler: {e}"))?;
    loop {
        let (socket, peer) = tokio::select! {
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    continue;
                }
            },
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
        };
        let _ = socket.set_nodelay(true);
        let conn_info = ConnInfo {
            peer: Some(peer.ip()),
            tls: acceptor.is_some(),
        };
        let service =
            Front::new(service.clone(), conn_info, audit.clone()).with_metrics(metrics.clone());
        match &acceptor {
            Some(acceptor) => {
                let (acceptor, http) = (acceptor.clone(), http.clone());
                let watcher = graceful.watcher();
                tokio::spawn(async move {
                    match acceptor.accept(socket).await {
                        Ok(stream) => {
                            let conn = http
                                .serve_connection(TokioIo::new(stream), service)
                                .into_owned();
                            let _ = watcher.watch(conn).await;
                        }
                        Err(e) => tracing::debug!(%peer, error = %e, "TLS handshake failed"),
                    }
                });
            }
            None => {
                let conn = graceful.watch(
                    http.serve_connection(TokioIo::new(socket), service)
                        .into_owned(),
                );
                tokio::spawn(async move {
                    let _ = conn.await;
                });
            }
        }
    }
    tracing::info!("shutting down");
    tokio::select! {
        () = graceful.shutdown() => {}
        () = tokio::time::sleep(Duration::from_secs(30)) => tracing::warn!("requests still running after 30 s"),
    }
    sweeper.abort();
    if let Some(task) = exporter {
        task.abort();
    }
    // A pass under way ends at its next object, before the sessions close.
    stop.store(true, Ordering::Relaxed);
    if let Some(task) = lifecycle {
        let _ = task.await;
    }
    if let Some(n) = notifier {
        n.shutdown(NOTIFY_GRACE).await;
    }
    tokio::task::block_in_place(|| {
        for b in gateway.buckets() {
            let left = b.remove_leftovers();
            if left > 0 {
                tracing::warn!(bucket = %b.name, left, "temporary files left behind");
            }
            if let Err(e) = b.ops.flush_all() {
                tracing::warn!(bucket = %b.name, errno = e, "flush at shutdown failed");
            }
            b.ops.close_session();
        }
    });
    Ok(())
}

fn main() -> ExitCode {
    const LOG: &str = "atlas_native_s3=info,atlas_native_fuse=info,s3s=warn";
    let args = Args::parse();
    if args.sse_c {
        let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| LOG.into());
        // No other thread runs yet.
        std::env::set_var("RUST_LOG", without_header_logs(&filter));
    }
    atlas_native_fuse::logging::init(LOG, std::io::stderr);
    // reqwest's rustls backend can't pick between ring and aws-lc-rs when both are compiled in.
    #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
    let _ = rustls::crypto::ring::default_provider().install_default();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("atlas-native-s3: runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("atlas-native-s3: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(extra: &[&str]) -> Args {
        let mut v = vec![
            "atlas-native-s3",
            "--endpoint",
            "http://x:1",
            "--buckets-file",
            "b",
            "--credentials-file",
            "c",
        ];
        v.extend_from_slice(extra);
        Args::try_parse_from(v).unwrap()
    }

    #[test]
    fn direct_paths_and_rdma_are_off_unless_asked_for() {
        let cfg = ops_config(&args(&[])).unwrap();
        assert!(cfg.direct_reads.is_none() && cfg.direct_writes.is_none());
        let cfg = ops_config(&args(&["--direct-reads", "--direct-writes"])).unwrap();
        let (r, w) = (cfg.direct_reads.unwrap(), cfg.direct_writes.unwrap());
        assert!(r.rdma.is_none() && w.rdma.is_none());
        assert!(r.identity.is_none() && w.identity.is_none());
        assert_eq!(r.timeout, Duration::from_secs(10));
    }

    #[test]
    fn rdma_needs_a_direct_path() {
        let e = ops_config(&args(&["--rdma"])).unwrap_err();
        assert!(e.contains("--direct-reads"), "{e}");
    }

    #[cfg(not(all(feature = "rdma", target_os = "linux")))]
    #[test]
    fn rdma_without_the_feature_says_so() {
        let e = ops_config(&args(&["--direct-writes", "--rdma"])).unwrap_err();
        assert!(e.contains("--features rdma"), "{e}");
    }

    #[test]
    fn rdma_with_tls_to_the_data_nodes_is_refused_and_plaintext_data_nodes_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["gateway".to_string()]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let cert = params.self_signed(&key).unwrap();
        let file = |name: &str, text: String| {
            let p = dir.path().join(name);
            std::fs::write(&p, text).unwrap();
            p.to_str().unwrap().to_string()
        };
        let ca = file("ca.crt", cert.pem());
        let id = file("id.pem", cert.pem() + &key.serialize_pem());
        // The API's files serve the data nodes too, as for a mount; so do their own.
        for (ca_flag, id_flag) in [
            ("--ca-file", "--identity-file"),
            ("--data-ca-file", "--data-identity-file"),
        ] {
            let tls = ["--direct-reads", ca_flag, &ca, id_flag, &id];
            assert!(data_identity(&args(&tls)).unwrap().is_some());
            let mut with_rdma = tls.to_vec();
            with_rdma.push("--rdma");
            let e = ops_config(&args(&with_rdma)).unwrap_err();
            assert!(e.contains("plaintext") && e.contains("TLS"), "{e}");
        }
        let api_only = [
            "--direct-reads",
            "--ca-file",
            &ca,
            "--identity-file",
            &id,
            "--data-plaintext",
        ];
        assert!(data_identity(&args(&api_only)).unwrap().is_none());
        let half = ["--direct-reads", "--data-ca-file", &ca];
        assert!(data_identity(&args(&half)).unwrap_err().contains("both"));
    }

    #[test]
    fn sse_c_silences_the_libraries_that_log_headers() {
        assert_eq!(
            without_header_logs("debug,s3s::ops=trace,hyper_util=debug,atlas_native_s3=debug"),
            "debug,atlas_native_s3=debug,s3s=warn,hyper=warn,h2=warn"
        );
    }
}

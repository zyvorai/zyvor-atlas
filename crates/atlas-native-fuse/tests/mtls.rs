// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The client against a node that serves HTTPS and requires a client certificate
//! (`http_tls.client_ca`, the chart's `httpTls.requireClientCert`): the identity comes from
//! `--identity-file` as one combined PEM or as the certificate and key files of a cert-manager
//! Secret.

use std::{collections::BTreeMap, net::TcpListener, path::PathBuf, time::Duration};

use atlas_native::node::{
    DataNodeRole, DataNodeSpec, HttpTlsFiles, Listeners, MetadataRole, NativeNode, NodeConfig,
};
use atlas_native_fuse::client::{read_identity_files, Client, ClientConfig, Error};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use reqwest::Method;

const TOKEN: &str = "mtls-token";

struct Ca {
    pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl Ca {
    fn new() -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = params.self_signed(&key).unwrap();
        Self {
            pem: ca.pem(),
            issuer: Issuer::new(params, key),
        }
    }

    /// (certificate PEM, key PEM) for `name`.
    fn issue(&self, name: &str, usage: ExtendedKeyUsagePurpose) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec![name.to_string()]).unwrap();
        params.extended_key_usages = vec![usage];
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    }
}

fn start_node(root: &std::path::Path, server: &(String, String), client_ca: &str) -> NativeNode {
    for (name, body) in [
        ("token", TOKEN),
        ("http.pem", &server.0),
        ("http-key.pem", &server.1),
        ("client-ca.pem", client_ca),
    ] {
        std::fs::write(root.join(name), body).unwrap();
    }
    let data_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let raft_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = NodeConfig {
        node_id: "n1".into(),
        data_dir: root.join("n1"),
        http_listen: "127.0.0.1:0".parse().unwrap(),
        api_token_file: Some(root.join("token")),
        api_tokens_file: None,
        tls: None,
        http_tls: Some(HttpTlsFiles {
            cert: root.join("http.pem"),
            key: root.join("http-key.pem"),
            client_ca: Some(root.join("client-ca.pem")),
        }),
        data_node: Some(DataNodeRole {
            listen: data_l.local_addr().unwrap(),
            devices: Vec::new(),
            preallocate: Default::default(),
        }),
        metadata: Some(MetadataRole {
            listen: raft_l.local_addr().unwrap(),
            peers: BTreeMap::from([("n1".into(), raft_l.local_addr().unwrap().to_string())]),
            bootstrap: None,
            data_nodes: vec![DataNodeSpec {
                id: "n1".into(),
                addr: data_l.local_addr().unwrap().to_string(),
                zone: None,
                rack: None,
                host: None,
                free_bytes: 1 << 30,
                devices: 1,
            }],
            replicas: 1,
            erasure: None,
            erasure_min_bytes: 64 << 10,
            compression: false,
            dedup: false,
            cross_group_dedup: false,
            concurrent_commits: None,
            atomic_truncate: None,
            spread_placement: None,
            min_replicas: None,
            drain_nodes: Vec::new(),
            rebalance_threshold_percent: None,
            delta_writes: Default::default(),
            rebuild_delay_secs: 60,
            rebuild_bytes_per_sec: 0,
            scrub_bytes_per_sec: 0,
            tiering: None,
            extent_bytes: 4096,
            tick_ms: 10,
            proposal_timeout_ms: 3000,
            parallel_log_sync: None,
            repair_interval_secs: 0,
            gc_interval_secs: 0,
            groups: 1,
            cache_inodes: atlas_native::store::DEFAULT_CACHE_INODES,
            store_cache_bytes: atlas_native::store::DEFAULT_STORE_CACHE_BYTES,
        }),
        max_request_bytes: 1 << 20,
        grant_key_file: None,
    };
    NativeNode::start_with(
        cfg,
        Listeners {
            http: Some(TcpListener::bind("127.0.0.1:0").unwrap()),
            data_node: Some(data_l),
            metadata: Some(raft_l),
        },
    )
    .unwrap()
}

fn client(node: &NativeNode, server_ca: &str, identity: Option<Vec<u8>>) -> Client {
    let mut cfg = ClientConfig::new(vec![format!(
        "https://localhost:{}",
        node.http_addr().port()
    )]);
    cfg.token = Some(TOKEN.into());
    cfg.ca_pem = Some(server_ca.as_bytes().to_vec());
    cfg.identity_pem = identity;
    cfg.retry_for = Duration::from_millis(300);
    cfg.request_timeout = Duration::from_secs(5);
    Client::new(cfg).unwrap()
}

fn status(c: &Client) -> Result<serde_json::Value, Error> {
    c.json_once(Method::GET, "/v1/status")
}

#[test]
fn client_presents_its_identity_to_a_node_that_requires_one() {
    #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
    let _ = rustls::crypto::ring::default_provider().install_default();
    let td = tempfile::tempdir().unwrap();
    let server_ca = Ca::new();
    let client_ca = Ca::new();
    let rogue_ca = Ca::new();
    let server = server_ca.issue("localhost", ExtendedKeyUsagePurpose::ServerAuth);
    let node = start_node(td.path(), &server, &client_ca.pem);

    // A cert-manager Secret has tls.crt and tls.key.
    let secret_files = |dir: &str, (cert, key): &(String, String)| -> (PathBuf, PathBuf) {
        let d = td.path().join(dir);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("tls.crt"), cert).unwrap();
        std::fs::write(d.join("tls.key"), key).unwrap();
        (d.join("tls.crt"), d.join("tls.key"))
    };
    let good = client_ca.issue("gateway", ExtendedKeyUsagePurpose::ClientAuth);
    let (crt, key) = secret_files("good", &good);

    // Without an identity the API refuses the call (401), whatever the token. The first calls
    // may land before the node is up.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        match status(&client(&node, &server_ca.pem, None)) {
            Err(Error::Api { status: 401, .. }) => break,
            other => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "never saw the 401: {other:?}"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    // Certificate and key as the two files of the Secret.
    let id = read_identity_files(&[crt.clone(), key.clone()])
        .unwrap()
        .unwrap();
    status(&client(&node, &server_ca.pem, Some(id))).expect("two-file identity");

    // One combined file, and the key file first (PEM items may come in any order).
    let combined = td.path().join("combined.pem");
    std::fs::write(&combined, format!("{}{}", good.0, good.1)).unwrap();
    let id = read_identity_files(&[combined]).unwrap().unwrap();
    status(&client(&node, &server_ca.pem, Some(id))).expect("combined identity");
    let id = read_identity_files(&[key, crt]).unwrap().unwrap();
    status(&client(&node, &server_ca.pem, Some(id))).expect("key-first identity");

    // A certificate from a CA the node does not trust fails the handshake.
    let rogue = rogue_ca.issue("gateway", ExtendedKeyUsagePurpose::ClientAuth);
    let (rcrt, rkey) = secret_files("rogue", &rogue);
    let id = read_identity_files(&[rcrt, rkey]).unwrap().unwrap();
    assert!(status(&client(&node, &server_ca.pem, Some(id))).is_err());
}

#[test]
fn read_identity_files_joins_files_and_names_a_missing_one() {
    assert_eq!(read_identity_files(&[]).unwrap(), None);
    let td = tempfile::tempdir().unwrap();
    let (a, b) = (td.path().join("a"), td.path().join("b"));
    std::fs::write(&a, "CERT").unwrap();
    std::fs::write(&b, "KEY\n").unwrap();
    assert_eq!(
        read_identity_files(&[a.clone(), b]).unwrap().unwrap(),
        b"CERT\nKEY\n"
    );
    let e = read_identity_files(&[a, td.path().join("missing")]).unwrap_err();
    assert!(e.contains("identity file") && e.contains("missing"), "{e}");
}

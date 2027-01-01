// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! SSE-S3 with Vault Transit, against a fake Vault: the provider by itself, and the binary with
//! its flags over an in-process cluster.

// Each test binary uses its own part of the harness.
#[allow(dead_code)]
mod harness;

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use atlas_native::ROOT_INO;
use atlas_native_s3::sse::{KeyProvider, Secret, SseError, VaultConfig, VaultKeys};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use harness::*;
use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM},
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{json, Value};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Good,
    Status(u16),
    /// A 200 that is not Transit's, quoting the token back.
    Garbage,
    ShortKey,
    Huge,
    IgnoresContext,
    Redirect(SocketAddr),
    Hang,
    /// The body arrives a byte at a time, for ever.
    Drip,
}

struct State {
    mode: Mode,
    token: String,
    /// `operation key` of every request that arrived.
    requests: Vec<String>,
    tokens: Vec<String>,
    /// Every plaintext Vault was asked to encrypt, base64.
    plaintexts: Vec<String>,
}

#[derive(Clone)]
struct Vault {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    SystemRandom::new().fill(&mut b).unwrap();
    b
}

fn new_token() -> String {
    format!("hvs.{}", hex(&random::<16>()))
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

impl Vault {
    fn start(tls: Option<(String, String)>) -> Vault {
        let listener = bind();
        let vault = Vault {
            addr: listener.local_addr().unwrap(),
            state: Arc::new(Mutex::new(State {
                mode: Mode::Good,
                token: new_token(),
                requests: Vec::new(),
                tokens: Vec::new(),
                plaintexts: Vec::new(),
            })),
        };
        let config = tls.map(|(cert, key)| tls_config(&cert, &key));
        let kek = random::<32>();
        let served = vault.clone();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let socket = socket.unwrap();
                let (vault, config) = (served.clone(), config.clone());
                std::thread::spawn(move || {
                    let mut stream: Box<dyn Stream> = match config {
                        Some(c) => Box::new(rustls::StreamOwned::new(
                            rustls::ServerConnection::new(c).unwrap(),
                            socket,
                        )),
                        None => Box::new(socket),
                    };
                    vault.serve(&mut stream, &kek);
                });
            }
        });
        vault
    }

    fn serve(&self, stream: &mut Box<dyn Stream>, kek: &[u8; 32]) -> Option<()> {
        let mut got = Vec::new();
        let mut buf = [0; 4096];
        let (head, body) = loop {
            let n = stream.read(&mut buf).ok().filter(|n| *n > 0)?;
            got.extend_from_slice(&buf[..n]);
            let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse().unwrap());
            if got.len() >= end + 4 + len {
                let head = String::from_utf8_lossy(&got[..end]).into_owned();
                break (head, got[end + 4..end + 4 + len].to_vec());
            }
        };
        let path = head.split(' ').nth(1)?.to_string();
        let token = head
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("x-vault-token"))
            .map(|(_, v)| v.trim().to_string())
            .unwrap_or_default();
        let (mode, expected) = {
            let mut s = self.state.lock().unwrap();
            s.requests.push(path.clone());
            s.tokens.push(token.clone());
            (s.mode, s.token.clone())
        };
        let request: Value = serde_json::from_slice(&body).unwrap_or_default();
        let (status, reply) = match mode {
            Mode::Status(s) => (s, json!({ "errors": [format!("no, {token}")] }).to_string()),
            Mode::Garbage => (200, format!(r#"{{"data":"{token}"}}"#)),
            Mode::ShortKey => (
                200,
                json!({ "data": { "plaintext": B64.encode([1; 16]),
                    "ciphertext": "vault:v1:AAAA" } })
                .to_string(),
            ),
            Mode::Huge => (200, " ".repeat(1 << 20)),
            Mode::Redirect(to) => {
                let _ = write!(
                    stream,
                    "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{to}{path}\r\n\
                     content-length: 0\r\nconnection: close\r\n\r\n"
                );
                return stream.flush().ok();
            }
            Mode::Hang => {
                std::thread::sleep(Duration::from_secs(120));
                return None;
            }
            Mode::Drip => {
                let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-length: 60000\r\n\r\n");
                loop {
                    stream.write_all(b" ").ok()?;
                    stream.flush().ok()?;
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            _ if token != expected => (403, "{}".to_string()),
            Mode::Good | Mode::IgnoresContext => {
                let aad = match mode {
                    Mode::IgnoresContext => Vec::new(),
                    _ => B64
                        .decode(request["associated_data"].as_str().unwrap_or(""))
                        .unwrap(),
                };
                self.transit(&path, &request, &aad, kek)
            }
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{reply}",
            reply.len()
        );
        stream.flush().ok()
    }

    fn transit(&self, path: &str, request: &Value, aad: &[u8], kek: &[u8; 32]) -> (u16, String) {
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, kek).unwrap());
        if path == "/v1/transit/encrypt/atlas" {
            let plaintext = request["plaintext"].as_str().unwrap();
            self.state.lock().unwrap().plaintexts.push(plaintext.into());
            let nonce = random::<12>();
            let mut sealed = B64.decode(plaintext).unwrap();
            key.seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad),
                &mut sealed,
            )
            .unwrap();
            let c = format!("vault:v1:{}", B64.encode([&nonce[..], &sealed].concat()));
            return (200, json!({ "data": { "ciphertext": c } }).to_string());
        }
        assert_eq!(path, "/v1/transit/decrypt/atlas");
        let opened = request["ciphertext"]
            .as_str()
            .and_then(|c| c.strip_prefix("vault:v1:"))
            .and_then(|c| B64.decode(c).ok())
            .and_then(|raw| {
                let (nonce, sealed) = raw.split_first_chunk::<12>()?;
                let mut sealed = sealed.to_vec();
                key.open_in_place(
                    Nonce::assume_unique_for_key(*nonce),
                    Aad::from(aad),
                    &mut sealed,
                )
                .ok()
                .map(|p| B64.encode(p))
            });
        match opened {
            Some(p) => (200, json!({ "data": { "plaintext": p } }).to_string()),
            None => (
                400,
                r#"{"errors":["message authentication failed"]}"#.into(),
            ),
        }
    }

    fn set(&self, mode: Mode) {
        self.state.lock().unwrap().mode = mode;
    }

    fn token(&self) -> String {
        self.state.lock().unwrap().token.clone()
    }

    fn requests(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

fn install_crypto() {
    #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A CA and a leaf for 127.0.0.1: `(CA PEM, chain PEM, key PEM)`.
fn certificates() -> (String, String, String) {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca = rcgen::CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::new(ca, ca_key);
    let key = rcgen::KeyPair::generate().unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    (ca_cert.pem(), leaf.pem(), key.serialize_pem())
}

fn tls_config(cert: &str, key: &str) -> Arc<rustls::ServerConfig> {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_slice(cert.as_bytes()).unwrap()],
            PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap(),
        )
        .unwrap();
    Arc::new(config)
}

fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path
}

/// A fake Vault and a configuration that reaches it, its token in a file.
fn setup() -> (Vault, tempfile::TempDir, VaultConfig) {
    install_crypto();
    let vault = Vault::start(None);
    let dir = tempfile::tempdir().unwrap();
    let token = write(dir.path(), "token", &format!("{}\n", vault.token()));
    let mut config = VaultConfig::new(&vault.url(), "atlas", &token);
    config.timeout = Duration::from_secs(5);
    (vault, dir, config)
}

#[test]
fn wraps_and_unwraps_bound_to_the_key_id() {
    let (vault, _dir, config) = setup();
    let keys = VaultKeys::new(config).unwrap();
    assert_eq!(vault.requests(), 0, "starting does not need Vault");
    let dek = Secret::random().unwrap();
    let (id, wrapped) = keys.wrap(&dek).unwrap();
    assert_eq!(id, "vault:atlas");
    assert!(wrapped.starts_with(b"vault:v1:"));
    // The check of the binding, once, then one request for each call.
    assert_eq!(vault.requests(), 4);
    // A secret shows nothing: what came back is compared as Vault receives it.
    let last = || {
        vault
            .state
            .lock()
            .unwrap()
            .plaintexts
            .last()
            .cloned()
            .unwrap()
    };
    let sent = last();
    let back = keys.unwrap(&id, &wrapped).unwrap();
    keys.wrap(&back).unwrap();
    assert_eq!(last(), sent);

    let before = vault.requests();
    // A header cannot name another key, of this kind or the local one.
    for other in ["vault:other", "atlas", "k1"] {
        let e = keys.unwrap(other, &wrapped).unwrap_err();
        assert!(matches!(e, SseError::Unavailable(_)), "{e}");
    }
    for junk in [&b"not a ciphertext"[..], b"vault:v1:a\",\"x\":\"", b""] {
        let e = keys.unwrap(&id, junk).unwrap_err();
        assert!(matches!(e, SseError::Corrupt(_)), "{e}");
    }
    assert_eq!(vault.requests(), before, "none of those reached Vault");
    let mut tampered = wrapped.clone();
    tampered[12] = if tampered[12] == b'A' { b'B' } else { b'A' };
    let e = keys.unwrap(&id, &tampered).unwrap_err();
    assert!(matches!(e, SseError::Corrupt(_)), "{e}");
    assert!(!format!("{keys:?}").contains(&vault.token()));
}

#[test]
fn the_token_file_is_read_for_every_request() {
    let (vault, dir, config) = setup();
    let keys = VaultKeys::new(config).unwrap();
    let dek = Secret::random().unwrap();
    let (id, wrapped) = keys.wrap(&dek).unwrap();
    let renewed = new_token();
    vault.state.lock().unwrap().token = renewed.clone();
    let e = keys.unwrap(&id, &wrapped).unwrap_err();
    assert!(e.to_string().contains("403"), "{e}");
    write(dir.path(), "token", &renewed);
    keys.unwrap(&id, &wrapped).unwrap();
    assert_eq!(vault.state.lock().unwrap().tokens.last(), Some(&renewed));
    // A file that is gone or holds no token sends nothing.
    let before = vault.requests();
    for content in ["", "  \n", "two words", "a\r\nx-injected: 1"] {
        write(dir.path(), "token", content);
        assert!(keys.wrap(&dek).is_err(), "{content:?}");
    }
    std::fs::remove_file(dir.path().join("token")).unwrap();
    assert!(keys.wrap(&dek).is_err());
    assert_eq!(vault.requests(), before);
}

#[test]
fn every_wrong_answer_fails_and_quotes_nothing() {
    let (vault, _dir, mut config) = setup();
    config.timeout = Duration::from_secs(1);
    let dek = Secret::random().unwrap();
    let other = Vault::start(None);
    let modes = [
        Mode::Status(204),
        Mode::Status(400),
        Mode::Status(403),
        Mode::Status(500),
        Mode::Status(503),
        Mode::Garbage,
        Mode::ShortKey,
        Mode::Huge,
        Mode::IgnoresContext,
        Mode::Redirect(other.addr),
        Mode::Hang,
        Mode::Drip,
    ];
    // Both before the binding was checked and after.
    let checked = VaultKeys::new(config.clone()).unwrap();
    let (id, wrapped) = checked.wrap(&dek).unwrap();
    for (i, mode) in modes.into_iter().enumerate() {
        vault.set(mode);
        let fresh = VaultKeys::new(config.clone()).unwrap();
        let started = Instant::now();
        let mut errors = vec![fresh.wrap(&dek).map(|_| ()).unwrap_err()];
        // Vault ignoring the context is found by the check, which `checked` has passed.
        if mode != Mode::IgnoresContext {
            errors.push(checked.unwrap(&id, &wrapped).map(|_| ()).unwrap_err());
        }
        assert!(started.elapsed() < Duration::from_secs(8), "mode {i}");
        for e in errors {
            let said = format!("{e} {e:?}");
            assert!(!said.contains(&vault.token()), "mode {i}: {said}");
            assert!(!said.contains(&B64.encode([1; 16])), "mode {i}: {said}");
        }
    }
    assert_eq!(other.requests(), 0, "the redirect was followed");
    // It was never taken as checked.
    vault.set(Mode::IgnoresContext);
    let keys = VaultKeys::new(config.clone()).unwrap();
    for _ in 0..2 {
        let e = keys.wrap(&dek).unwrap_err();
        assert!(e.to_string().contains("associated_data"), "{e}");
    }
    vault.set(Mode::Good);
    keys.wrap(&dek).unwrap();

    config.address = format!("http://{}", bind().local_addr().unwrap());
    let gone = VaultKeys::new(config).unwrap();
    assert!(matches!(
        gone.wrap(&dek).unwrap_err(),
        SseError::KeyService(_)
    ));
}

#[test]
fn https_trusts_the_given_ca_only() {
    install_crypto();
    let (ca, cert, key) = certificates();
    let vault = Vault::start(Some((cert, key)));
    let dir = tempfile::tempdir().unwrap();
    let token = write(dir.path(), "token", &vault.token());
    let mut config = VaultConfig::new(&format!("https://{}", vault.addr), "atlas", &token);
    config.timeout = Duration::from_secs(5);
    let dek = Secret::random().unwrap();

    // The system's roots do not know this CA; neither does another CA.
    if let Ok(keys) = VaultKeys::new(config.clone()) {
        assert!(keys.wrap(&dek).is_err());
    }
    config.ca_file = Some(write(dir.path(), "other.crt", &certificates().0));
    assert!(VaultKeys::new(config.clone()).unwrap().wrap(&dek).is_err());
    assert_eq!(
        vault.requests(),
        0,
        "the token went to an unverified server"
    );

    config.ca_file = Some(write(dir.path(), "ca.crt", &ca));
    let keys = VaultKeys::new(config.clone()).unwrap();
    let (id, wrapped) = keys.wrap(&dek).unwrap();
    keys.unwrap(&id, &wrapped).unwrap();

    for bad in ["", "not a certificate"] {
        config.ca_file = Some(write(dir.path(), "bad.crt", bad));
        assert!(VaultKeys::new(config.clone()).is_err(), "{bad:?}");
    }
    config.address = vault.url();
    config.ca_file = Some(write(dir.path(), "ca.crt", &ca));
    assert!(VaultKeys::new(config).is_err(), "a CA with plain HTTP");
}

#[test]
fn refuses_unsafe_names() {
    let (_vault, _dir, config) = setup();
    for key in ["", "..", "a/b", "a?b", &"k".repeat(123)] {
        let mut c = config.clone();
        c.key = key.into();
        assert!(VaultKeys::new(c).is_err(), "{key}");
    }
    for mount in ["", "a/../b", "a?b", "a//b"] {
        let mut c = config.clone();
        c.mount = mount.into();
        assert!(VaultKeys::new(c).is_err(), "{mount}");
    }
}

/// A running gateway; its output goes to a file.
struct Gateway {
    child: Child,
    log: PathBuf,
}

impl Gateway {
    fn spawn(dir: &Path, args: &[String], rust_log: &str) -> Self {
        let log = dir.join(format!("{}.log", hex(&random::<4>())));
        let out = std::fs::File::create(&log).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_atlas-native-s3"))
            .args(args)
            .env_clear()
            .env("RUST_LOG", rust_log)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap();
        Self { child, log }
    }

    fn log(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(&self.log).unwrap()).into_owned()
    }

    fn listening(&mut self, at: SocketAddr) {
        let until = Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(at).is_err() {
            assert!(
                self.child.try_wait().unwrap().is_none() && Instant::now() < until,
                "the gateway did not start:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn fails(mut self) {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(!status.success(), "{}", self.log());
                return;
            }
            assert!(Instant::now() < until, "it started:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_binary_encrypts_under_vault_and_fails_closed() {
    install_crypto();
    let vault = Vault::start(None);
    let cluster = Cluster::start();
    cluster.create_fs("data");
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, content: &str| {
        write(dir.path(), name, content)
            .to_str()
            .unwrap()
            .to_string()
    };
    let at: SocketAddr = bind().local_addr().unwrap();
    let credentials = format!(
        r#"[{{"access_key":"{}","secret_key":"{}"}}]"#,
        ADMIN.0, ADMIN.1
    );
    let token_file = file("vault-token", &vault.token());
    let mut base: Vec<String> = [
        "--endpoint",
        &cluster.endpoints().join(","),
        "--token-file",
        &file("token", TOKEN),
        "--buckets-file",
        &file("buckets.json", r#"[{"bucket":"data","fs":"data"}]"#),
        "--credentials-file",
        &file("credentials.json", &credentials),
        "--listen",
        &at.to_string(),
        // The test nodes accept at most 1 MiB per request.
        "--retry-secs",
        "20",
        "--max-io-bytes",
        "1048576",
    ]
    .map(String::from)
    .to_vec();

    let with = |base: &[String], extra: &[&str]| {
        let mut v = base.to_vec();
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let url = vault.url();
    let flags = [
        "--sse-s3-vault-address",
        &url,
        "--sse-s3-vault-key",
        "atlas",
        "--sse-s3-vault-token-file",
        &token_file,
    ];
    let sse_file = file(
        "sse.json",
        &format!(
            r#"{{"active":"k1","keys":{{"k1":"{}"}}}}"#,
            hex(&random::<32>())
        ),
    );
    // Both providers, half a configuration, and plain HTTP off this host.
    let both = with(&with(&base, &flags), &["--sse-s3-key-file", &sse_file]);
    Gateway::spawn(dir.path(), &both, "info").fails();
    Gateway::spawn(dir.path(), &with(&base, &flags[..4]), "info").fails();
    Gateway::spawn(dir.path(), &with(&base, &flags[2..]), "info").fails();
    let mut remote = flags;
    remote[1] = "http://192.0.2.1:8200";
    Gateway::spawn(dir.path(), &with(&base, &remote), "info").fails();

    base = with(&base, &flags);
    let mut gateway = Gateway::spawn(dir.path(), &base, "trace");
    gateway.listening(at);
    let s3 = S3 {
        base: format!("http://{at}"),
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap(),
    };
    let ops = cluster.ops("data");
    let sse = header("x-amz-server-side-encryption", "AES256");
    let rt = runtime();
    let data = pattern(200_000, 9);
    let parts = [pattern(5 << 20, 1), pattern(100, 2)];
    rt.block_on(async {
        s3.put("/data/k", &sse, data.clone()).await.ok();
        assert!(s3.get("/data/k", "", &[]).await.ok().body == data);
        s3.multipart("/data/m", &sse, &[], &parts).await;
        assert!(s3.get("/data/m", "", &[]).await.ok().body == parts.concat());
        let copy = header("x-amz-copy-source", "/data/k");
        s3.put("/data/c", &copy, "").await.ok();
        assert!(s3.get("/data/c", "", &[]).await.ok().body == data);
    });
    assert!(vault.requests() > 0);

    for mode in [Mode::Status(503), Mode::Status(403), Mode::Garbage] {
        vault.set(mode);
        rt.block_on(async {
            let refused = s3.put("/data/refused", &sse, data.clone()).await;
            refused.expect(503);
            s3.send("POST", "/data/refused", "uploads=", &sse, "")
                .await
                .expect(503);
            let copy = header("x-amz-copy-source", "/data/k");
            s3.put("/data/refused", &copy, "").await.expect(503);
            s3.get("/data/k", "", &[]).await.expect(503);
        });
        assert!(ops.lookup(ROOT_INO, "refused").is_err());
    }

    // The token is renewed in its file, without a restart.
    vault.set(Mode::Good);
    let first = vault.token();
    let renewed = new_token();
    vault.state.lock().unwrap().token = renewed.clone();
    rt.block_on(async { s3.get("/data/k", "", &[]).await.expect(503) });
    file("vault-token", &renewed);
    rt.block_on(async {
        assert!(s3.get("/data/k", "", &[]).await.ok().body == data);
    });

    let log = gateway.log();
    assert!(log.contains("the key service failed"));
    let mut secrets = vec![first, renewed];
    let plaintexts = vault.state.lock().unwrap().plaintexts.clone();
    for p in &plaintexts {
        let raw = B64.decode(p).unwrap();
        // As `Debug` prints bytes, too.
        let bytes = format!("{:?}", &raw[..12]);
        secrets.push(bytes.trim_matches(['[', ']']).to_string());
        secrets.push(hex(&raw));
        secrets.push(p.clone());
    }
    assert!(plaintexts.len() > 3);
    for secret in &secrets {
        assert!(!log.contains(secret.as_str()), "a secret was logged");
    }
}

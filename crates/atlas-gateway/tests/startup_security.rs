// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! The gateway binary opens no network listener without authentication, and neither do the
//! container images run with their own settings. Runs the real binary on SQLite.

use std::fs::File;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(60);
const EVERYTHING: [&str; 3] = [
    "ATLAS_AUTH_REQUIRED=1",
    "ATLAS_JWT_SECRET",
    "ATLAS_ADMIN_PASSWORD",
];

/// A secret made up at run time, so that none is written into the source.
fn generated() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A gateway process in a directory of its own, with only the environment a test gives it.
struct Gateway {
    child: Child,
    dir: PathBuf,
}

impl Gateway {
    fn start(env: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!("atlas-startup-{}", generated()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = File::create(dir.join("log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_atlas-gateway"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .envs(env.iter().copied())
            // Last, so that no test writes outside its directory.
            .env("ATLAS_DATABASE_URL", "sqlite://atlas.db?mode=rwc")
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        Self { child, dir }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("log")).unwrap_or_default()
    }

    /// Waits for the gateway to give up, and returns what it printed.
    fn refusal(mut self) -> String {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(!status.success(), "{}", self.log());
                return self.log();
            }
            assert!(Instant::now() < end, "still running: {}", self.log());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits for the REST listener on `port`, and returns its base URL.
    async fn serving(&mut self, port: u16) -> String {
        let base = format!("http://127.0.0.1:{port}");
        let end = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("exited with {status}: {}", self.log());
            }
            if reqwest::get(format!("{base}/health"))
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return format!("{base}/api/atlas/v1");
            }
            assert!(Instant::now() < end, "not serving: {}", self.log());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn assert_names(output: &str, names: &[&str]) {
    for name in names {
        assert!(output.contains(name), "{name} not named in: {output}");
    }
}

#[test]
fn a_network_listener_without_authentication_is_refused() {
    let local = "127.0.0.1:0";
    let open = "0.0.0.0:0";
    let rest = [("ATLAS_BIND_ADDR", open), ("ATLAS_GRPC_ADDR", "")];
    let grpc = [("ATLAS_BIND_ADDR", local), ("ATLAS_GRPC_ADDR", open)];
    let https = [
        ("ATLAS_BIND_ADDR", local),
        ("ATLAS_GRPC_ADDR", ""),
        ("ATLAS_HTTPS_ADDR", open),
        ("ATLAS_TLS_CERT", "tls.crt"),
        ("ATLAS_TLS_KEY", "tls.key"),
    ];
    for (env, listener) in [
        (&rest[..], "ATLAS_BIND_ADDR=0.0.0.0:0"),
        (&grpc[..], "ATLAS_GRPC_ADDR=0.0.0.0:0"),
        (&https[..], "ATLAS_HTTPS_ADDR=0.0.0.0:0"),
    ] {
        let output = Gateway::start(env).refusal();
        assert_names(&output, &EVERYTHING);
        assert_names(&output, &[listener]);
    }
}

/// The `ATLAS_*` settings of a Dockerfile's `ENV` instructions.
fn image_env(dockerfile: &str) -> Vec<(String, String)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(dockerfile);
    std::fs::read_to_string(path)
        .unwrap()
        .replace("\\\n", " ")
        .lines()
        .filter_map(|line| line.strip_prefix("ENV "))
        .flat_map(str::split_whitespace)
        .filter_map(|pair| pair.split_once('='))
        .filter(|(name, _)| name.starts_with("ATLAS_"))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[tokio::test]
async fn the_images_start_only_with_secrets_and_then_require_a_token() {
    for dockerfile in ["Dockerfile", "Dockerfile.ceph"] {
        let image = image_env(dockerfile);
        let setting = |name: &str| {
            image
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(setting("ATLAS_AUTH_REQUIRED"), Some("1"), "{dockerfile}");
        assert_eq!(
            setting("ATLAS_BIND_ADDR"),
            Some("0.0.0.0:5110"),
            "{dockerfile}"
        );

        // Run with no settings of the operator's own, on a free port.
        let port = free_port();
        let bind = format!("0.0.0.0:{port}");
        let mut env: Vec<(&str, &str)> = image
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        env.push(("ATLAS_BIND_ADDR", &bind));
        let output = Gateway::start(&env).refusal();
        assert_names(&output, &["ATLAS_JWT_SECRET", "ATLAS_ADMIN_PASSWORD"]);

        // With the two secrets it serves, and asks for a token.
        let (jwt, password) = (generated(), generated());
        env.push(("ATLAS_JWT_SECRET", &jwt));
        env.push(("ATLAS_ADMIN_PASSWORD", &password));
        let mut gateway = Gateway::start(&env);
        let base = gateway.serving(port).await;
        let http = reqwest::Client::new();
        for path in ["volumes", "auth/users"] {
            let r = http.get(format!("{base}/{path}")).send().await.unwrap();
            assert_eq!(r.status(), 401, "{path}");
        }
        let r = http
            .post(format!("{base}/auth/users"))
            .json(&json!({ "username": "intruder", "password": generated(), "role": "admin" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
        let r = http
            .post(format!("{base}/auth/login"))
            .json(&json!({ "username": "admin", "password": password }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["role"], "admin");
    }
}

#[tokio::test]
async fn a_loopback_gateway_needs_no_settings() {
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    let mut gateway = Gateway::start(&[("ATLAS_BIND_ADDR", &bind), ("ATLAS_GRPC_ADDR", "")]);
    let base = gateway.serving(port).await;
    let r = reqwest::get(format!("{base}/volumes")).await.unwrap();
    assert_eq!(r.status(), 200);
    let r = reqwest::Client::new()
        .post(format!("{base}/auth/login"))
        .json(&json!({ "username": "admin", "password": generated() }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
}

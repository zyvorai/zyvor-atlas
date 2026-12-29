// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! SSE-S3 keys held by HashiCorp Vault's Transit engine: data keys are wrapped by `encrypt` and
//! recovered by `decrypt`, and the key-encryption key never leaves Vault.
//!
//! Every call blocks, with a deadline. Nothing here logs or quotes the token, a data key, a
//! response body or a file, and anything but the expected answer is a failure.

use std::{
    fmt,
    io::Read,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use reqwest::{
    blocking::Client, header::HeaderValue, redirect::Policy, Certificate, StatusCode, Url,
};
use serde::Deserialize;
use zeroize::Zeroizing;

use super::{
    keys::{wrap_aad, MAX_KEY_ID},
    KeyProvider, Secret, SseError,
};

/// What a key id stored in an object's header starts with. A local key id cannot hold `:`.
const ID_PREFIX: &str = "vault:";
/// A whole request to Vault, connecting and reading the answer included.
const TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE: usize = 64 << 10;
const MAX_TOKEN_FILE: u64 = 8 << 10;
/// As long as an object's header takes.
const MAX_CIPHERTEXT: usize = 1024;

/// The binary's flags for a Vault provider.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct VaultArgs {
    /// Offer SSE-S3 with the data keys wrapped by HashiCorp Vault Transit at this URL, instead
    /// of `--sse-s3-key-file`. HTTPS, or HTTP to a loopback address.
    #[arg(long, requires_all = ["sse_s3_vault_key", "sse_s3_vault_token_file"])]
    pub sse_s3_vault_address: Option<String>,
    /// Name of the Transit key (an AEAD type, such as `aes256-gcm96`).
    #[arg(long, requires = "sse_s3_vault_address")]
    pub sse_s3_vault_key: Option<String>,
    /// File holding the Vault token; read again for every request.
    #[arg(long, requires = "sse_s3_vault_address")]
    pub sse_s3_vault_token_file: Option<PathBuf>,
    /// PEM CA bundle for Vault; only these are then trusted.
    #[arg(long, requires = "sse_s3_vault_address")]
    pub sse_s3_vault_ca_file: Option<PathBuf>,
    /// Where the Transit engine is mounted [default: transit].
    #[arg(long, requires = "sse_s3_vault_address")]
    pub sse_s3_vault_mount: Option<String>,
}

impl VaultArgs {
    /// `None` when no address was given. Blocks: call it off the async threads.
    pub fn provider(&self) -> Result<Option<VaultKeys>, String> {
        let Some(address) = &self.sse_s3_vault_address else {
            return Ok(None);
        };
        let (Some(key), Some(token_file)) = (&self.sse_s3_vault_key, &self.sse_s3_vault_token_file)
        else {
            return Err("Vault needs a key name and a token file".into());
        };
        let mut config = VaultConfig::new(address, key, token_file);
        config.ca_file = self.sse_s3_vault_ca_file.clone();
        if let Some(mount) = &self.sse_s3_vault_mount {
            config.mount = mount.clone();
        }
        VaultKeys::new(config).map(Some)
    }
}

#[derive(Clone)]
pub struct VaultConfig {
    pub address: String,
    pub mount: String,
    pub key: String,
    pub token_file: PathBuf,
    pub ca_file: Option<PathBuf>,
    /// The deadline of one request.
    pub timeout: Duration,
}

impl VaultConfig {
    pub fn new(address: &str, key: &str, token_file: &Path) -> VaultConfig {
        VaultConfig {
            address: address.into(),
            mount: "transit".into(),
            key: key.into(),
            token_file: token_file.into(),
            ca_file: None,
            timeout: TIMEOUT,
        }
    }
}

/// A [`KeyProvider`] over Vault Transit.
pub struct VaultKeys {
    client: Client,
    /// `<address>/v1/<mount>`.
    base: String,
    key: String,
    token_file: PathBuf,
    timeout: Duration,
    /// Set once Vault has shown that it binds a wrapped key to its context.
    checked: AtomicBool,
}

impl fmt::Debug for VaultKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultKeys")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// A key or mount path segment that is safe in a URL path.
fn segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// HTTPS anywhere; plain HTTP only to a literal loopback address, so that no name service or
/// proxy decides where the token goes. The errors do not quote the address, which may hold a
/// password.
fn address(address: &str) -> Result<Url, String> {
    let url = Url::parse(address).map_err(|_| "the Vault address is not a URL")?;
    let host = url.host_str().ok_or("the Vault address names no host")?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("the Vault address takes no user, password, query or fragment".into());
    }
    let loopback = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback => Ok(url),
        "http" => Err("plain HTTP to Vault is allowed only to a loopback address".into()),
        _ => Err("the Vault address must be https".into()),
    }
}

fn read_token(path: &Path) -> Result<HeaderValue, SseError> {
    let fail = |what: &str| SseError::KeyService(format!("the Vault token file {what}"));
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_TOKEN_FILE as usize + 1));
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_TOKEN_FILE).read_to_end(&mut bytes))
        .map_err(|_| fail("cannot be read"))?;
    let token = bytes.trim_ascii();
    if token.is_empty() || !token.iter().all(u8::is_ascii_graphic) {
        return Err(fail("does not hold a token"));
    }
    let mut value = HeaderValue::from_bytes(token).map_err(|_| fail("does not hold a token"))?;
    value.set_sensitive(true);
    Ok(value)
}

#[derive(Deserialize)]
struct Answer {
    data: AnswerData,
}

#[derive(Deserialize)]
struct AnswerData {
    ciphertext: Option<String>,
    plaintext: Option<String>,
}

enum Refused {
    /// Vault answered 400: among others, what was sent does not authenticate.
    Rejected,
    Failed(SseError),
}

impl From<Refused> for SseError {
    fn from(r: Refused) -> SseError {
        match r {
            Refused::Rejected => {
                SseError::KeyService("Vault rejected the request (status 400)".into())
            }
            Refused::Failed(e) => e,
        }
    }
}

fn failed(why: impl Into<String>) -> Refused {
    Refused::Failed(SseError::KeyService(why.into()))
}

/// `vault:v<version>:<base64>`, the form Transit gives its ciphertexts.
fn is_ciphertext(s: &str) -> bool {
    let Some((version, body)) = s
        .strip_prefix("vault:v")
        .and_then(|rest| rest.split_once(':'))
    else {
        return false;
    };
    s.len() <= MAX_CIPHERTEXT
        && !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_digit())
        && !body.is_empty()
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
}

impl VaultKeys {
    /// Checks the configuration and reads the token and CA files; Vault itself is not called, so
    /// that its being away stops encrypted requests and not the gateway. Blocks.
    pub fn new(config: VaultConfig) -> Result<VaultKeys, String> {
        let url = address(&config.address)?;
        let key = config.key;
        if !segment(&key) || key.len() > MAX_KEY_ID - ID_PREFIX.len() {
            return Err("the Vault key name is letters, digits, `.`, `_` or `-`".into());
        }
        let mount = config.mount.trim_matches('/');
        if !mount.split('/').all(segment) {
            return Err("the Vault mount is a path of letters, digits, `.`, `_` or `-`".into());
        }
        let mut builder = Client::builder()
            // A redirect or a proxy would hand the token to somewhere else.
            .redirect(Policy::none())
            .no_proxy()
            .http1_only()
            .https_only(url.scheme() == "https")
            .connect_timeout(CONNECT_TIMEOUT.min(config.timeout))
            .timeout(config.timeout);
        if let Some(ca) = &config.ca_file {
            if url.scheme() != "https" {
                return Err("a Vault CA file needs an https address".into());
            }
            let pem = std::fs::read(ca).map_err(|e| format!("Vault CA file: {}", e.kind()))?;
            let certs = Certificate::from_pem_bundle(&pem)
                .ok()
                .filter(|c| !c.is_empty())
                .ok_or("the Vault CA file holds no usable PEM certificate")?;
            builder = builder.tls_certs_only(certs);
        }
        let client = builder
            .build()
            .map_err(|_| "the Vault client cannot be set up (check the CA file)")?;
        read_token(&config.token_file).map_err(|e| e.to_string())?;
        Ok(VaultKeys {
            client,
            base: format!("{}/v1/{mount}", url.as_str().trim_end_matches('/')),
            key,
            token_file: config.token_file,
            timeout: config.timeout,
            checked: AtomicBool::new(false),
        })
    }

    fn key_id(&self) -> String {
        format!("{ID_PREFIX}{}", self.key)
    }

    fn call(&self, operation: &str, body: Zeroizing<String>) -> Result<AnswerData, Refused> {
        let token = read_token(&self.token_file).map_err(Refused::Failed)?;
        let response = self
            .client
            .post(format!("{}/{operation}/{}", self.base, self.key))
            .header("x-vault-token", token)
            .header("content-type", "application/json")
            .body(body.as_bytes().to_vec())
            .timeout(self.timeout)
            .send()
            .map_err(|e| {
                failed(if e.is_timeout() {
                    "Vault did not answer in time"
                } else {
                    "Vault cannot be reached"
                })
            })?;
        let status = response.status();
        if status == StatusCode::BAD_REQUEST {
            return Err(Refused::Rejected);
        }
        if status != StatusCode::OK {
            return Err(failed(format!(
                "Vault answered with status {}",
                status.as_u16()
            )));
        }
        let mut answer = Zeroizing::new(Vec::with_capacity(MAX_RESPONSE + 1));
        response
            .take(MAX_RESPONSE as u64 + 1)
            .read_to_end(&mut answer)
            .map_err(|_| failed("Vault's answer was cut short"))?;
        if answer.len() > MAX_RESPONSE {
            return Err(failed("Vault's answer is too large"));
        }
        // The parser's errors can quote the answer.
        serde_json::from_slice::<Answer>(&answer)
            .map(|a| a.data)
            .map_err(|_| failed("Vault's answer is not what Transit sends"))
    }

    fn encrypt(&self, dek: &Secret, aad: &[u8]) -> Result<String, Refused> {
        let plaintext = Zeroizing::new(BASE64.encode(dek.bytes()));
        let body = Zeroizing::new(format!(
            r#"{{"plaintext":"{}","associated_data":"{}"}}"#,
            plaintext.as_str(),
            BASE64.encode(aad)
        ));
        self.call("encrypt", body)?
            .ciphertext
            .filter(|c| is_ciphertext(c))
            .ok_or_else(|| failed("Vault returned no usable ciphertext"))
    }

    /// `ciphertext` must have passed [`is_ciphertext`]: it goes into the JSON as it is.
    fn decrypt(&self, ciphertext: &str, aad: &[u8]) -> Result<Secret, Refused> {
        let body = Zeroizing::new(format!(
            r#"{{"ciphertext":"{ciphertext}","associated_data":"{}"}}"#,
            BASE64.encode(aad)
        ));
        let plaintext = self
            .call("decrypt", body)?
            .plaintext
            .map(Zeroizing::new)
            .ok_or_else(|| failed("Vault returned no plaintext"))?;
        let mut raw = Zeroizing::new([0u8; 64]);
        BASE64
            .decode_slice(plaintext.as_bytes(), raw.as_mut())
            .ok()
            .and_then(|n| Secret::from_slice(raw.get(..n)?))
            .ok_or_else(|| failed("Vault returned a data key of the wrong size"))
    }

    /// Before the first object is wrapped: what was wrapped can be unwrapped, and only with the
    /// same context. A Vault or key type that ignores `associated_data` would not bind it, and a
    /// token that cannot decrypt would write objects nobody can read.
    fn check_binding(&self) -> Result<(), SseError> {
        if self.checked.load(Ordering::Acquire) {
            return Ok(());
        }
        let probe = Secret::random()?;
        let ciphertext = self.encrypt(&probe, b"atlas probe")?;
        if self.decrypt(&ciphertext, b"atlas probe")?.bytes() != probe.bytes() {
            return Err(SseError::KeyService(
                "Vault did not return what it encrypted".into(),
            ));
        }
        match self.decrypt(&ciphertext, b"another context") {
            Err(Refused::Rejected) => {
                self.checked.store(true, Ordering::Release);
                Ok(())
            }
            Ok(_) => Err(SseError::KeyService(
                "Vault ignores associated_data: use a newer Vault and an AEAD key".into(),
            )),
            Err(e) => Err(e.into()),
        }
    }
}

impl KeyProvider for VaultKeys {
    fn wrap(&self, dek: &Secret) -> Result<(String, Vec<u8>), SseError> {
        self.check_binding()?;
        let id = self.key_id();
        let ciphertext = self.encrypt(dek, &wrap_aad(&id))?;
        Ok((id, ciphertext.into_bytes()))
    }

    fn unwrap(&self, key_id: &str, wrapped: &[u8]) -> Result<Secret, SseError> {
        // Only the configured key: a header must not choose which Vault key is used.
        if key_id != self.key_id() {
            return Err(SseError::Unavailable(
                "the key that wrapped this object is not configured".into(),
            ));
        }
        let ciphertext = std::str::from_utf8(wrapped)
            .ok()
            .filter(|c| is_ciphertext(c))
            .ok_or(SseError::Corrupt(
                "the wrapped key is not a Vault ciphertext",
            ))?;
        self.decrypt(ciphertext, &wrap_aad(key_id))
            .map_err(|e| match e {
                Refused::Rejected => SseError::Corrupt("Vault rejected the wrapped key"),
                Refused::Failed(e) => e,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_https_or_loopback_http_only() {
        for good in [
            "https://vault.example:8200",
            "https://10.0.0.1/proxy/",
            "http://127.0.0.1:8200",
            "http://[::1]:8200",
        ] {
            assert!(address(good).is_ok(), "{good}");
        }
        for bad in [
            "http://vault.example:8200",
            "http://10.0.0.1:8200",
            "http://localhost:8200",
            "http://127.0.0.1.example.com",
            "http://127.0.0.1@example.com",
            "https://user:pass@vault.example",
            "https://vault.example/?a=1",
            "ftp://127.0.0.1",
            "vault:8200",
            "",
        ] {
            let e = address(bad).unwrap_err();
            assert!(!e.contains("pass@"), "{e}");
        }
    }

    #[test]
    fn knows_a_ciphertext() {
        assert!(is_ciphertext("vault:v12:AbC+/9=="));
        for bad in [
            "vault:v1:",
            "vault:v:abc",
            "vault:vx:abc",
            "v1:abc",
            "vault:v1:ab\"c",
        ] {
            assert!(!is_ciphertext(bad), "{bad}");
        }
    }
}

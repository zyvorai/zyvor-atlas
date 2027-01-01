// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Temporary credentials from an OpenID Connect token: the STS `AssumeRoleWithWebIdentity` call,
//! as the AWS STS API reference describes it, served at `POST /`.
//!
//! Tokens are verified with `jsonwebtoken` against the issuer's published keys. Credentials are
//! stateless, so every replica holding the same signing key accepts them: the access key id
//! carries the expiry and role, and the secret key and session token are HMACs of it. Nobody
//! without the signing key can make a key id that works, or lengthen one.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use http::{HeaderMap, Method, StatusCode, Uri};
use jsonwebtoken::{
    jwk::{AlgorithmParameters, Jwk, JwkSet, PublicKeyUse},
    Algorithm, DecodingKey, Validation,
};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use s3s::{route::S3Route, Body, S3Request, S3Response, S3Result};
use serde::Deserialize;
use serde_json::Value;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::{
    audit,
    policy::{self, Attached, Policy, Unique},
    service::Grant,
};

/// What temporary access key ids start with.
pub const KEY_PREFIX: &str = "ASTS.";

const MIN_SESSION: u64 = 900;
const MAX_SESSION: u64 = 43_200;
const MAX_FORM: usize = 32 * 1024;
const MAX_JWKS: usize = 256 * 1024;
/// How long fetched keys are trusted, and how often an unknown key id may cause a new fetch.
const JWKS_MAX_AGE: Duration = Duration::from_secs(300);
const JWKS_MIN_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderSpec {
    issuer: String,
    audiences: Vec<String>,
    jwks_file: Option<PathBuf>,
    jwks_uri: Option<String>,
    /// PEM CA bundle for `jwks_uri`, for an issuer with a private CA.
    ca_file: Option<PathBuf>,
    #[serde(default = "rs256")]
    algorithms: Vec<String>,
}

fn rs256() -> Vec<String> {
    vec!["RS256".into()]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RoleSpec {
    issuer: String,
    /// Claims the token must carry, each matching one of its patterns (`*` and `?`).
    claims: Unique<Value>,
    buckets: Option<Vec<String>>,
    #[serde(default)]
    read_only: bool,
    max_session_seconds: Option<u64>,
    policy: policy::Document,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OidcSpec {
    providers: Vec<ProviderSpec>,
    roles: Unique<RoleSpec>,
}

enum Keys {
    File(PathBuf),
    Url {
        url: String,
        client: reqwest::Client,
        cache: tokio::sync::Mutex<Option<(Instant, JwkSet)>>,
    },
}

struct Provider {
    issuer: String,
    audiences: Vec<String>,
    algorithms: Vec<Algorithm>,
    keys: Keys,
}

struct Role {
    provider: usize,
    claims: Vec<(String, Vec<String>)>,
    grant: Grant,
    max_session: u64,
    policy: Policy,
}

pub(crate) struct Sts {
    key: hmac::Key,
    providers: Vec<Provider>,
    roles: HashMap<String, Role>,
}

/// A temporary access key id, taken apart.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Session<'a> {
    pub expires: u64,
    pub role: &'a str,
}

pub(crate) fn parse_key_id(id: &str) -> Option<Session<'_>> {
    let mut parts = id.strip_prefix(KEY_PREFIX)?.split('.');
    let (expires, role, nonce) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || nonce.is_empty() {
        return None;
    }
    Some(Session {
        expires: expires.parse().ok()?,
        role,
    })
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(u64::MAX, |d| d.as_secs())
}

fn hex(b: &[u8]) -> String {
    crate::store::hex(b)
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// An `https` URL, or `http` to this host.
fn jwks_url_ok(url: &str) -> bool {
    let Ok(uri) = url.parse::<Uri>() else {
        return false;
    };
    match uri.scheme_str() {
        Some("https") => uri.host().is_some(),
        Some("http") => matches!(uri.host(), Some("127.0.0.1" | "localhost" | "[::1]")),
        _ => false,
    }
}

fn algorithm(name: &str) -> Result<Algorithm, String> {
    // Public-key algorithms only: with `HS*` the published key would be the signing secret.
    Ok(match name {
        "RS256" => Algorithm::RS256,
        "RS384" => Algorithm::RS384,
        "RS512" => Algorithm::RS512,
        "PS256" => Algorithm::PS256,
        "PS384" => Algorithm::PS384,
        "PS512" => Algorithm::PS512,
        "ES256" => Algorithm::ES256,
        "ES384" => Algorithm::ES384,
        "EdDSA" => Algorithm::EdDSA,
        other => return Err(format!("algorithm {other:?} is not allowed")),
    })
}

/// A refused request, in the STS error vocabulary. `why` goes to the audit log only.
#[derive(Debug)]
struct Refused {
    status: StatusCode,
    code: &'static str,
    message: &'static str,
    why: &'static str,
}

fn refused(status: u16, code: &'static str, message: &'static str, why: &'static str) -> Refused {
    Refused {
        status: StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
        code,
        message,
        why,
    }
}

fn invalid_token(why: &'static str) -> Refused {
    refused(
        400,
        "InvalidIdentityToken",
        "the web identity token is not valid",
        why,
    )
}

fn invalid_request(message: &'static str) -> Refused {
    refused(400, "ValidationError", message, message)
}

fn denied(why: &'static str) -> Refused {
    refused(
        403,
        "AccessDenied",
        "not authorized to perform sts:AssumeRoleWithWebIdentity",
        why,
    )
}

#[derive(Debug)]
struct Issued {
    access_key: String,
    secret_key: String,
    session_token: String,
    expires: u64,
    subject: String,
    issuer: String,
    audience: String,
    role: String,
    session_name: String,
}

impl Sts {
    /// `base` resolves relative `jwks_file` and `ca_file` paths.
    pub(crate) fn new(
        spec: OidcSpec,
        signing_key: &[u8],
        base: &Path,
        buckets: &BTreeSet<&str>,
    ) -> Result<Self, String> {
        if signing_key.len() < 32 {
            return Err("the STS signing key must be at least 32 bytes".into());
        }
        let mut providers: Vec<Provider> = Vec::new();
        for p in spec.providers {
            let who = format!("OIDC provider {:?}", p.issuer);
            if p.issuer.is_empty() || providers.iter().any(|q| q.issuer == p.issuer) {
                return Err(format!("{who}: the issuer is empty or listed twice"));
            }
            if p.audiences.is_empty() || p.audiences.iter().any(String::is_empty) {
                return Err(format!("{who}: at least one audience is required"));
            }
            let algorithms = p
                .algorithms
                .iter()
                .map(|a| algorithm(a))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("{who}: {e}"))?;
            if algorithms.is_empty() {
                return Err(format!("{who}: no algorithm is allowed"));
            }
            let keys = match (p.jwks_file, p.jwks_uri) {
                (Some(f), None) if p.ca_file.is_none() => {
                    let path = base.join(f);
                    read_jwks(&path).map_err(|e| format!("{who}: {e}"))?;
                    Keys::File(path)
                }
                (None, Some(url)) => {
                    if !jwks_url_ok(&url) {
                        return Err(format!("{who}: jwks_uri must be an https URL"));
                    }
                    let mut client = reqwest::Client::builder()
                        .redirect(reqwest::redirect::Policy::none())
                        .timeout(Duration::from_secs(10));
                    if let Some(ca) = p.ca_file {
                        let pem = std::fs::read(base.join(ca))
                            .map_err(|e| format!("{who}: ca_file: {e}"))?;
                        for cert in reqwest::Certificate::from_pem_bundle(&pem)
                            .map_err(|e| format!("{who}: ca_file: {e}"))?
                        {
                            client = client.tls_certs_merge([cert]);
                        }
                    }
                    Keys::Url {
                        url,
                        client: client.build().map_err(|e| format!("{who}: {e}"))?,
                        cache: Default::default(),
                    }
                }
                _ => {
                    return Err(format!(
                        "{who}: give jwks_file, or jwks_uri (with an optional ca_file)"
                    ))
                }
            };
            providers.push(Provider {
                issuer: p.issuer,
                audiences: p.audiences,
                algorithms,
                keys,
            });
        }
        let mut roles = HashMap::new();
        for (name, r) in spec.roles.0 {
            let who = format!("role {name:?}");
            if name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            {
                return Err(format!("{who}: names are 1-64 letters, digits, `_` or `-`"));
            }
            let provider = providers
                .iter()
                .position(|p| p.issuer == r.issuer)
                .ok_or_else(|| format!("{who}: issuer {:?} has no provider", r.issuer))?;
            let claims = r
                .claims
                .0
                .into_iter()
                .map(|(claim, v)| {
                    let patterns: Vec<String> = match v {
                        Value::String(s) => vec![s],
                        v => serde_json::from_value(v)
                            .map_err(|_| format!("{who}: claim {claim:?} takes strings"))?,
                    };
                    // A pattern of nothing but `*` restricts nothing.
                    if patterns.is_empty()
                        || patterns.iter().any(|p| p.trim_matches('*').is_empty())
                    {
                        return Err(format!("{who}: claim {claim:?} restricts nothing"));
                    }
                    Ok((claim, patterns))
                })
                .collect::<Result<Vec<_>, String>>()?;
            if claims.is_empty() {
                return Err(format!(
                    "{who}: claims are required, or every token of the issuer could assume it"
                ));
            }
            if let Some(b) = r
                .buckets
                .iter()
                .flatten()
                .find(|b| !buckets.contains(b.as_str()))
            {
                return Err(format!("{who}: bucket {b} is not configured"));
            }
            let max_session = r.max_session_seconds.unwrap_or(3600);
            if !(MIN_SESSION..=MAX_SESSION).contains(&max_session) {
                return Err(format!(
                    "{who}: max_session_seconds is {MIN_SESSION}-{MAX_SESSION}"
                ));
            }
            let policy = Policy::compile(r.policy, Attached::Principal)
                .map_err(|e| format!("{who}: policy: {e}"))?;
            roles.insert(
                name,
                Role {
                    provider,
                    claims,
                    grant: Grant {
                        buckets: r.buckets.map(|b| b.into_iter().collect()),
                        read_only: r.read_only,
                    },
                    max_session,
                    policy,
                },
            );
        }
        Ok(Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, signing_key),
            providers,
            roles,
        })
    }

    pub(crate) fn grant(&self, role: &str) -> Option<&Grant> {
        self.roles.get(role).map(|r| &r.grant)
    }

    pub(crate) fn policy(&self, role: &str) -> Option<&Policy> {
        self.roles.get(role).map(|r| &r.policy)
    }

    fn mac(&self, purpose: &str, id: &str) -> String {
        hex(hmac::sign(&self.key, format!("{purpose}\n{id}").as_bytes()).as_ref())
    }

    /// The secret key of a temporary access key id. Valid only for one signed with our key, since
    /// no one else can compute it.
    pub(crate) fn secret_key(&self, id: &str) -> String {
        self.mac("secret", id)
    }

    pub(crate) fn token_matches(&self, id: &str, token: &str) -> bool {
        unhex(token)
            .is_some_and(|t| hmac::verify(&self.key, format!("token\n{id}").as_bytes(), &t).is_ok())
    }

    async fn jwk(&self, provider: &Provider, kid: Option<&str>) -> Result<Jwk, Refused> {
        let pick = |set: &JwkSet| match kid {
            Some(kid) => set.find(kid).cloned(),
            // Without a key id the choice must be unambiguous.
            None => match set.keys.as_slice() {
                [only] => Some(only.clone()),
                _ => None,
            },
        };
        let unknown = || invalid_token("no key of the issuer matches the token");
        let unreachable = |e: String| {
            tracing::warn!(issuer = %provider.issuer, error = %e, "cannot read the issuer's keys");
            refused(
                400,
                "IDPCommunicationError",
                "the identity provider's keys cannot be read",
                "the issuer's keys cannot be read",
            )
        };
        match &provider.keys {
            Keys::File(path) => pick(&read_jwks(path).map_err(unreachable)?).ok_or_else(unknown),
            Keys::Url { url, client, cache } => {
                let mut cache = cache.lock().await;
                if let Some((at, set)) = cache.as_ref() {
                    let age = at.elapsed();
                    if age < JWKS_MAX_AGE {
                        if let Some(k) = pick(set) {
                            return Ok(k);
                        }
                        if age < JWKS_MIN_INTERVAL {
                            return Err(unknown());
                        }
                    }
                }
                let set = fetch_jwks(client, url).await.map_err(unreachable)?;
                let found = pick(&set);
                *cache = Some((Instant::now(), set));
                found.ok_or_else(unknown)
            }
        }
    }

    /// Verifies `token` for `role`: signature, algorithm, issuer, audience, expiry, not-before
    /// and the role's claims. Returns the subject and the audience that matched.
    async fn verify(&self, role: &Role, token: &str) -> Result<(String, String), Refused> {
        let provider = &self.providers[role.provider];
        let header = jsonwebtoken::decode_header(token)
            .map_err(|_| invalid_token("not a JWT, or an unsigned or unknown algorithm"))?;
        if !provider.algorithms.contains(&header.alg) {
            return Err(invalid_token("the algorithm is not allowed for the issuer"));
        }
        let jwk = self.jwk(provider, header.kid.as_deref()).await?;
        if matches!(jwk.algorithm, AlgorithmParameters::OctetKey(_))
            || matches!(jwk.common.public_key_use, Some(PublicKeyUse::Encryption))
        {
            return Err(invalid_token("the issuer's key is not a signature key"));
        }
        if jwk
            .common
            .key_algorithm
            .is_some_and(|a| a.to_string() != format!("{:?}", header.alg))
        {
            return Err(invalid_token("the key is for another algorithm"));
        }
        let key = DecodingKey::from_jwk(&jwk)
            .map_err(|_| invalid_token("the issuer's key cannot be used"))?;
        let mut v = Validation::new(header.alg);
        v.set_issuer(&[&provider.issuer]);
        v.set_audience(&provider.audiences);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        v.validate_exp = true;
        v.validate_nbf = true;
        v.leeway = 60;
        let claims = jsonwebtoken::decode::<serde_json::Map<String, Value>>(token, &key, &v)
            .map_err(|e| {
                use jsonwebtoken::errors::ErrorKind as K;
                match e.kind() {
                    K::ExpiredSignature => refused(
                        400,
                        "ExpiredTokenException",
                        "the web identity token has expired",
                        "expired",
                    ),
                    K::InvalidIssuer => invalid_token("wrong issuer"),
                    K::InvalidAudience => invalid_token("wrong audience"),
                    K::InvalidSignature => invalid_token("bad signature"),
                    K::ImmatureSignature => invalid_token("not yet valid"),
                    K::MissingRequiredClaim(_) => invalid_token("a required claim is missing"),
                    _ => invalid_token("verification failed"),
                }
            })?
            .claims;
        let subject = claims
            .get("sub")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid_token("sub is not a non-empty string"))?;
        // `aud` may be one string or a list.
        let audience = provider
            .audiences
            .iter()
            .find(|a| claim_matches(claims.get("aud"), |v| v == a.as_str()))
            .ok_or_else(|| invalid_token("wrong audience"))?;
        for (name, patterns) in &role.claims {
            if !claim_matches(claims.get(name), |v| {
                patterns.iter().any(|p| policy::wildcard(p, v))
            }) {
                return Err(denied("the token's claims do not satisfy the role"));
            }
        }
        Ok((subject.to_string(), audience.clone()))
    }

    async fn assume(&self, form: &HashMap<String, String>) -> Result<Issued, Refused> {
        let get = |k: &str| form.get(k).map(String::as_str);
        if get("Action") != Some("AssumeRoleWithWebIdentity") {
            return Err(refused(
                400,
                "InvalidAction",
                "only AssumeRoleWithWebIdentity is supported",
                "unsupported action",
            ));
        }
        if get("Version") != Some("2011-06-15") {
            return Err(invalid_request("Version must be 2011-06-15"));
        }
        // Ignoring a session policy would grant more than the caller asked for.
        if form.keys().any(|k| {
            !matches!(
                k.as_str(),
                "Action"
                    | "Version"
                    | "RoleArn"
                    | "RoleSessionName"
                    | "WebIdentityToken"
                    | "DurationSeconds"
            )
        }) {
            return Err(invalid_request(
                "session policies, ProviderId and other parameters are not supported",
            ));
        }
        let name = get("RoleArn")
            .and_then(|a| a.strip_prefix("arn:aws:iam::"))
            .and_then(|a| a.split_once(":role/"))
            .map(|(_, name)| name)
            .ok_or_else(|| invalid_request("RoleArn is arn:aws:iam::<account>:role/<name>"))?;
        let session_name = get("RoleSessionName")
            .filter(|s| {
                (2..=64).contains(&s.len())
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_+=,.@-".contains(&b))
            })
            .ok_or_else(|| invalid_request("RoleSessionName is 2-64 letters, digits or _+=,.@-"))?;
        let token = get("WebIdentityToken")
            .filter(|t| !t.is_empty())
            .ok_or_else(|| invalid_request("WebIdentityToken is required"))?;
        let role = self.roles.get(name).ok_or_else(|| denied("no such role"))?;
        let (subject, audience) = self.verify(role, token).await?;
        // After the token: the role's limit is not for unauthenticated callers to probe.
        let duration = match get("DurationSeconds") {
            // Never below `MIN_SESSION`, which no role's limit is.
            None => role.max_session.min(3600),
            Some(d) => d
                .parse()
                .ok()
                .filter(|d| (MIN_SESSION..=role.max_session).contains(d))
                .ok_or_else(|| invalid_request("DurationSeconds is out of the role's range"))?,
        };
        let mut nonce = [0u8; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| refused(500, "InternalFailure", "no randomness", "no randomness"))?;
        let expires = unix_now().saturating_add(duration);
        let access_key = format!("{KEY_PREFIX}{expires}.{name}.{}", hex(&nonce));
        Ok(Issued {
            secret_key: self.secret_key(&access_key),
            session_token: self.mac("token", &access_key),
            access_key,
            expires,
            subject,
            issuer: self.providers[role.provider].issuer.clone(),
            audience,
            role: name.to_string(),
            session_name: session_name.to_string(),
        })
    }
}

fn claim_matches(claim: Option<&Value>, ok: impl Fn(&str) -> bool) -> bool {
    match claim {
        Some(Value::String(s)) => ok(s),
        Some(Value::Bool(b)) => ok(&b.to_string()),
        Some(Value::Array(a)) => a.iter().any(|v| v.as_str().is_some_and(&ok)),
        _ => false,
    }
}

fn read_jwks(path: &Path) -> Result<JwkSet, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

async fn fetch_jwks(client: &reqwest::Client, url: &str) -> Result<JwkSet, String> {
    let mut r = client.get(url).send().await.map_err(|e| e.to_string())?;
    if r.status() != reqwest::StatusCode::OK {
        return Err(format!("{url}: status {}", r.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > MAX_JWKS {
            return Err(format!("{url}: the key set is too large"));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|e| format!("{url}: {e}"))
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        // XML 1.0 has no way to carry most control characters.
        .replace(|c: char| c.is_control(), "?")
}

fn success(i: &Issued, request_id: &str) -> String {
    let expiration = i64::try_from(i.expires)
        .ok()
        .and_then(|t| OffsetDateTime::from_unix_timestamp(t).ok())
        .and_then(|t| t.format(&Rfc3339).ok())
        .unwrap_or_default();
    format!(
        "<AssumeRoleWithWebIdentityResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\">\
<AssumeRoleWithWebIdentityResult>\
<SubjectFromWebIdentityToken>{subject}</SubjectFromWebIdentityToken>\
<Audience>{audience}</Audience>\
<AssumedRoleUser><Arn>arn:aws:sts::atlas:assumed-role/{role}/{session}</Arn>\
<AssumedRoleId>{role}:{session}</AssumedRoleId></AssumedRoleUser>\
<Credentials><AccessKeyId>{ak}</AccessKeyId><SecretAccessKey>{sk}</SecretAccessKey>\
<SessionToken>{token}</SessionToken><Expiration>{expiration}</Expiration></Credentials>\
<Provider>{issuer}</Provider>\
</AssumeRoleWithWebIdentityResult>\
<ResponseMetadata><RequestId>{request_id}</RequestId></ResponseMetadata>\
</AssumeRoleWithWebIdentityResponse>",
        subject = xml(&i.subject),
        audience = xml(&i.audience),
        issuer = xml(&i.issuer),
        role = i.role,
        session = i.session_name,
        ak = i.access_key,
        sk = i.secret_key,
        token = i.session_token,
    )
}

fn failure(r: &Refused, request_id: &str) -> String {
    format!(
        "<ErrorResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\">\
<Error><Type>Sender</Type><Code>{}</Code><Message>{}</Message></Error>\
<RequestId>{request_id}</RequestId></ErrorResponse>",
        r.code,
        xml(r.message)
    )
}

fn respond(status: StatusCode, body: String) -> S3Response<Body> {
    let mut r = S3Response::new(Body::from(body));
    r.status = Some(status);
    r.headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/xml"),
    );
    r.headers.insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    r
}

fn parse_form(body: &[u8]) -> Result<HashMap<String, String>, Refused> {
    let mut out = HashMap::new();
    for (k, v) in form_urlencoded::parse(body) {
        if out.insert(k.into_owned(), v.into_owned()).is_some() {
            return Err(invalid_request("a parameter is given twice"));
        }
    }
    Ok(out)
}

/// `POST /` with a form body: the unsigned STS call. The token is the authentication.
pub(crate) struct StsRoute(pub std::sync::Arc<crate::iam::Iam>);

#[async_trait::async_trait]
impl S3Route for StsRoute {
    fn is_match(
        &self,
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
        _: &mut http::Extensions,
    ) -> bool {
        method == Method::POST
            && uri.path() == "/"
            && uri.query().is_none()
            && headers
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("application/x-www-form-urlencoded"))
    }

    async fn check_access(&self, _: &mut S3Request<Body>) -> S3Result<()> {
        Ok(())
    }

    async fn call(&self, mut req: S3Request<Body>) -> S3Result<S3Response<Body>> {
        let request_id = req
            .extensions
            .get::<audit::Trail>()
            .map(|t| t.lock().request_id.clone())
            .unwrap_or_default();
        audit::note(&req.extensions, |e| {
            e.operation = Some("AssumeRoleWithWebIdentity".into());
        });
        let issued = async {
            let sts = self
                .0
                .sts()
                .ok_or_else(|| denied("STS is not configured"))?;
            let body = req
                .input
                .store_all_limited(MAX_FORM)
                .await
                .map_err(|_| invalid_request("the request body is too large or incomplete"))?;
            sts.assume(&parse_form(&body)?).await
        }
        .await;
        Ok(match issued {
            Ok(i) => {
                audit::note(&req.extensions, |e| {
                    e.principal = Some(format!("role:{}", i.role));
                    e.session = Some(i.access_key.clone());
                    e.subject = Some(i.subject.clone());
                    e.issuer = Some(i.issuer.clone());
                });
                respond(StatusCode::OK, success(&i, &request_id))
            }
            Err(r) => {
                audit::note(&req.extensions, |e| e.reason = Some(r.why.into()));
                respond(r.status, failure(&r, &request_id))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_temporary_key_ids() {
        assert_eq!(
            parse_key_id("ASTS.1700000000.ci.abcd"),
            Some(Session {
                expires: 1_700_000_000,
                role: "ci"
            })
        );
        for bad in [
            "admin",
            "ASTS.",
            "ASTS.x.ci.ab",
            "ASTS.1.ci",
            "ASTS.1.ci.",
            "ASTS.1.ci.ab.cd",
        ] {
            assert_eq!(parse_key_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn fetches_keys_over_https_or_from_this_host_only() {
        for ok in [
            "https://idp.example/keys",
            "http://127.0.0.1:8080/k",
            "http://localhost/k",
        ] {
            assert!(jwks_url_ok(ok), "{ok}");
        }
        for bad in [
            "http://idp.example/keys",
            "http://127.0.0.1.evil.example/k",
            "http://localhost@evil.example/k",
            "file:///etc/passwd",
            "keys",
        ] {
            assert!(!jwks_url_ok(bad), "{bad}");
        }
    }

    #[test]
    fn allows_public_key_algorithms_only() {
        assert!(algorithm("RS256").is_ok());
        for bad in ["HS256", "HS512", "none", "rs256"] {
            assert!(algorithm(bad).is_err(), "{bad}");
        }
    }
}

// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! A subset of the AWS IAM JSON policy language: `Effect`, `Action`, `Resource`, `Principal`
//! (bucket policies only) and a few `Condition` operators (`docs/NATIVE_S3_ACCESS.md`).
//!
//! An explicit deny wins and everything not allowed is denied. Anything this module does not
//! understand (an element, operator, condition key, action or resource form) is an error when the
//! policy is read, so no part of a policy is ever silently ignored.

use std::{collections::BTreeMap, fmt, marker::PhantomData, net::IpAddr};

use serde::{
    de::{MapAccess, Visitor},
    Deserialize, Deserializer,
};

pub const LIST_ALL_BUCKETS: &str = "s3:ListAllMyBuckets";
pub const LIST_BUCKET: &str = "s3:ListBucket";
pub const GET_BUCKET_LOCATION: &str = "s3:GetBucketLocation";
pub const CREATE_BUCKET: &str = "s3:CreateBucket";
pub const DELETE_BUCKET: &str = "s3:DeleteBucket";
pub const LIST_UPLOADS: &str = "s3:ListBucketMultipartUploads";
pub const GET_OBJECT: &str = "s3:GetObject";
pub const PUT_OBJECT: &str = "s3:PutObject";
pub const DELETE_OBJECT: &str = "s3:DeleteObject";
pub const GET_TAGGING: &str = "s3:GetObjectTagging";
pub const PUT_TAGGING: &str = "s3:PutObjectTagging";
pub const DELETE_TAGGING: &str = "s3:DeleteObjectTagging";
pub const GET_RETENTION: &str = "s3:GetObjectRetention";
pub const PUT_RETENTION: &str = "s3:PutObjectRetention";
pub const ABORT_UPLOAD: &str = "s3:AbortMultipartUpload";
pub const LIST_PARTS: &str = "s3:ListMultipartUploadParts";
pub const LIST_VERSIONS: &str = "s3:ListBucketVersions";
pub const GET_VERSION: &str = "s3:GetObjectVersion";
pub const DELETE_VERSION: &str = "s3:DeleteObjectVersion";
pub const GET_VERSION_TAGGING: &str = "s3:GetObjectVersionTagging";
pub const PUT_VERSION_TAGGING: &str = "s3:PutObjectVersionTagging";
pub const DELETE_VERSION_TAGGING: &str = "s3:DeleteObjectVersionTagging";
pub const GET_LEGAL_HOLD: &str = "s3:GetObjectLegalHold";
pub const PUT_LEGAL_HOLD: &str = "s3:PutObjectLegalHold";
pub const GET_VERSIONING: &str = "s3:GetBucketVersioning";
pub const PUT_VERSIONING: &str = "s3:PutBucketVersioning";
pub const GET_LOCK_CONFIG: &str = "s3:GetBucketObjectLockConfiguration";
pub const PUT_LOCK_CONFIG: &str = "s3:PutBucketObjectLockConfiguration";
pub const GET_LIFECYCLE: &str = "s3:GetLifecycleConfiguration";
pub const PUT_LIFECYCLE: &str = "s3:PutLifecycleConfiguration";
pub const GET_ENCRYPTION: &str = "s3:GetEncryptionConfiguration";
/// Setting the default encryption and removing it, as in AWS.
pub const PUT_ENCRYPTION: &str = "s3:PutEncryptionConfiguration";
pub const GET_BUCKET_TAGGING: &str = "s3:GetBucketTagging";
/// Setting the bucket's tags and removing them, as in AWS.
pub const PUT_BUCKET_TAGGING: &str = "s3:PutBucketTagging";

/// Every action the gateway asks about. An `Action` pattern must match at least one, so a typo in
/// a `Deny` is an error rather than a statement that never applies.
const ACTIONS: &[&str] = &[
    LIST_ALL_BUCKETS,
    LIST_BUCKET,
    GET_BUCKET_LOCATION,
    CREATE_BUCKET,
    DELETE_BUCKET,
    LIST_UPLOADS,
    GET_OBJECT,
    PUT_OBJECT,
    DELETE_OBJECT,
    GET_TAGGING,
    PUT_TAGGING,
    DELETE_TAGGING,
    GET_RETENTION,
    PUT_RETENTION,
    ABORT_UPLOAD,
    LIST_PARTS,
    LIST_VERSIONS,
    GET_VERSION,
    DELETE_VERSION,
    GET_VERSION_TAGGING,
    PUT_VERSION_TAGGING,
    DELETE_VERSION_TAGGING,
    GET_LEGAL_HOLD,
    PUT_LEGAL_HOLD,
    GET_VERSIONING,
    PUT_VERSIONING,
    GET_LOCK_CONFIG,
    PUT_LOCK_CONFIG,
    GET_LIFECYCLE,
    PUT_LIFECYCLE,
    GET_ENCRYPTION,
    PUT_ENCRYPTION,
    GET_BUCKET_TAGGING,
    PUT_BUCKET_TAGGING,
];

/// The action on the current object that `action` is the versioned form of. A `Deny` of it also
/// refuses `action` (stricter than AWS): the current version has an id too, so a `Deny` written
/// without versions in mind would otherwise be passed by naming it. An `Allow` of it grants
/// nothing here.
pub(crate) fn unversioned(action: &str) -> Option<&'static str> {
    Some(match action {
        LIST_VERSIONS => LIST_BUCKET,
        GET_VERSION => GET_OBJECT,
        DELETE_VERSION => DELETE_OBJECT,
        GET_VERSION_TAGGING => GET_TAGGING,
        PUT_VERSION_TAGGING => PUT_TAGGING,
        DELETE_VERSION_TAGGING => DELETE_TAGGING,
        _ => return None,
    })
}

/// What the gateway later does to objects on the strength of a bucket setting that `action`
/// changes. A caller denied any of these anywhere in the bucket may not change the setting
/// (stricter than AWS).
pub(crate) fn carried_out(action: &str) -> &'static [&'static str] {
    match action {
        PUT_LIFECYCLE => &[DELETE_OBJECT, DELETE_VERSION, ABORT_UPLOAD],
        PUT_LOCK_CONFIG => &[PUT_RETENTION],
        _ => &[],
    }
}

const ARN: &str = "arn:aws:s3:::";

/// The resource ARN of a bucket, or of an object in it.
pub fn arn(bucket: &str, key: Option<&str>) -> String {
    match key {
        Some(k) => format!("{ARN}{bucket}/{k}"),
        None => format!("{ARN}{bucket}"),
    }
}

/// `*` matches any run of characters (including `/`), `?` any one.
pub fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut i, mut j) = (0, 0);
    // Where to resume after a mismatch: the last `*` and how much text it has taken.
    let mut star: Option<(usize, usize)> = None;
    while j < t.len() {
        if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if i < p.len() && (p[i] == '?' || p[i] == t[j]) {
            i += 1;
            j += 1;
        } else if let Some((s, taken)) = star {
            star = Some((s, taken + 1));
            i = s + 1;
            j = taken + 1;
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

/// Whether `pattern` can match a text that starts with `prefix`.
fn reaches(pattern: &str, prefix: &str) -> bool {
    let mut rest = prefix.chars().peekable();
    for p in pattern.chars() {
        if p == '*' || rest.peek().is_none() {
            return true;
        }
        if rest.next().is_some_and(|c| p != '?' && p != c) {
            return false;
        }
    }
    rest.peek().is_none()
}

/// A JSON object read as a list, refusing repeated names: a repeated `Condition` operator or
/// policy name would otherwise drop the earlier one without a word.
pub(crate) struct Unique<V>(pub BTreeMap<String, V>);

impl<V> Default for Unique<V> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<'de, V: Deserialize<'de>> Deserialize<'de> for Unique<V> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Read<V>(PhantomData<V>);
        impl<'de, V: Deserialize<'de>> Visitor<'de> for Read<V> {
            type Value = Unique<V>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object with distinct names")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> {
                let mut out = BTreeMap::new();
                while let Some((k, v)) = m.next_entry::<String, V>()? {
                    if out.insert(k.clone(), v).is_some() {
                        return Err(serde::de::Error::custom(format!("{k:?} appears twice")));
                    }
                }
                Ok(Unique(out))
            }
        }
        d.deserialize_map(Read(PhantomData))
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Many {
    One(String),
    List(Vec<String>),
}

impl Many {
    fn list(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::List(l) => l,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Value {
    Bool(bool),
    Many(Many),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
pub(crate) struct Document {
    version: Option<String>,
    #[serde(rename = "Id")]
    _id: Option<String>,
    statement: Vec<RawStatement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct RawStatement {
    #[serde(rename = "Sid")]
    _sid: Option<String>,
    effect: String,
    principal: Option<RawPrincipal>,
    action: Many,
    resource: Many,
    #[serde(default)]
    condition: Unique<Unique<Value>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawPrincipal {
    Any(String),
    Named(Unique<Many>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    StringEquals,
    StringNotEquals,
    StringLike,
    StringNotLike,
    IpAddress,
    NotIpAddress,
    Bool,
}

impl Operator {
    fn negated(self) -> bool {
        matches!(
            self,
            Self::StringNotEquals | Self::StringNotLike | Self::NotIpAddress
        )
    }
}

#[derive(Debug, Clone, Copy)]
enum Key {
    Username,
    Prefix,
    SourceIp,
    SecureTransport,
}

#[derive(Debug, Clone, Copy)]
struct Network {
    addr: IpAddr,
    bits: u8,
}

impl Network {
    fn parse(s: &str) -> Option<Self> {
        let (a, bits) = match s.split_once('/') {
            Some((a, b)) => (a, Some(b.parse::<u8>().ok()?)),
            None => (s, None),
        };
        let addr: IpAddr = a.parse().ok()?;
        let width = if addr.is_ipv4() { 32 } else { 128 };
        let bits = bits.unwrap_or(width);
        (bits <= width).then_some(Self { addr, bits })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        // A dual-stack listener reports IPv4 peers as `::ffff:a.b.c.d`.
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(n), IpAddr::V4(i)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.bits)).unwrap_or(0);
                u32::from(n) & mask == u32::from(i) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(i)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.bits))
                    .unwrap_or(0);
                u128::from(n) & mask == u128::from(i) & mask
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
struct Condition {
    op: Operator,
    key: Key,
    values: Vec<String>,
    networks: Vec<Network>,
}

/// What a request's conditions are judged against. `None`: the value is not known.
#[derive(Debug, Clone, Copy, Default)]
pub struct Context<'a> {
    /// The access key, or `role:<name>` for temporary credentials.
    pub principal: &'a str,
    pub source_ip: Option<IpAddr>,
    pub secure: Option<bool>,
    /// The listing prefix; `None` for everything but listings.
    pub prefix: Option<&'a str>,
}

impl Condition {
    /// `missing` is the answer when the request has no value for the key.
    fn holds(&self, cx: &Context<'_>, missing: bool) -> bool {
        let matched = match self.key {
            Key::Username | Key::Prefix => {
                let value = match self.key {
                    Key::Username => Some(cx.principal),
                    _ => cx.prefix,
                };
                let Some(v) = value else { return missing };
                let like = matches!(self.op, Operator::StringLike | Operator::StringNotLike);
                self.values
                    .iter()
                    .any(|p| if like { wildcard(p, v) } else { p == v })
            }
            Key::SourceIp => {
                let Some(ip) = cx.source_ip else {
                    return missing;
                };
                self.networks.iter().any(|n| n.contains(ip))
            }
            Key::SecureTransport => {
                let Some(secure) = cx.secure else {
                    return missing;
                };
                self.values.iter().any(|v| v == &secure.to_string())
            }
        };
        matched != self.op.negated()
    }
}

#[derive(Debug, Clone)]
struct Statement {
    deny: bool,
    /// `None`: whoever the policy is attached to (or `"*"`).
    principals: Option<Vec<String>>,
    actions: Vec<String>,
    resources: Vec<String>,
    conditions: Vec<Condition>,
}

impl Statement {
    /// Everything but the resource.
    fn applies(&self, action: &str, cx: &Context<'_>) -> bool {
        self.principals
            .as_ref()
            .is_none_or(|p| p.iter().any(|p| p == cx.principal))
            && self.actions.iter().any(|a| action_matches(a, action))
            // An unknown value never helps an allow and never escapes a deny.
            && self.conditions.iter().all(|c| c.holds(cx, self.deny))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// A `Deny` statement matched.
    Deny,
    /// No statement allowed the request.
    NoAllow,
}

/// What a policy is attached to.
#[derive(Debug, Clone, Copy)]
pub enum Attached<'a> {
    /// An access key or a role: statements name no principal.
    Principal,
    /// A bucket: every statement names principals, and resources within this bucket.
    Bucket(&'a str),
}

#[derive(Debug, Clone)]
pub struct Policy {
    statements: Vec<Statement>,
}

impl Policy {
    pub fn parse(json: &str, attached: Attached<'_>) -> Result<Self, String> {
        let doc: Document = serde_json::from_str(json).map_err(|e| e.to_string())?;
        Self::compile(doc, attached)
    }

    pub(crate) fn compile(doc: Document, attached: Attached<'_>) -> Result<Self, String> {
        if doc.version.as_deref().is_some_and(|v| v != "2012-10-17") {
            return Err("Version must be \"2012-10-17\"".into());
        }
        let statements = doc
            .statement
            .into_iter()
            .enumerate()
            .map(|(i, s)| statement(s, attached).map_err(|e| format!("statement {i}: {e}")))
            .collect::<Result<_, _>>()?;
        Ok(Self { statements })
    }

    /// Whether a `Deny` of `action` matches any object of `bucket`, or could.
    pub(crate) fn denies_within(&self, action: &str, bucket: &str, cx: &Context<'_>) -> bool {
        let objects = arn(bucket, Some(""));
        self.statements.iter().any(|s| {
            s.deny && s.applies(action, cx) && s.resources.iter().any(|r| reaches(r, &objects))
        })
    }

    pub fn evaluate(&self, action: &str, resource: &str, cx: &Context<'_>) -> Decision {
        let mut allowed = false;
        for s in &self.statements {
            if s.applies(action, cx) && s.resources.iter().any(|r| wildcard(r, resource)) {
                if s.deny {
                    return Decision::Deny;
                }
                allowed = true;
            }
        }
        if allowed {
            Decision::Allow
        } else {
            Decision::NoAllow
        }
    }
}

/// Action names compare without case, as in IAM.
fn action_matches(pattern: &str, action: &str) -> bool {
    wildcard(&pattern.to_ascii_lowercase(), &action.to_ascii_lowercase())
}

fn no_variables(s: &str) -> Result<(), String> {
    if s.contains("${") {
        return Err(format!("{s:?}: policy variables are not supported"));
    }
    Ok(())
}

fn statement(s: RawStatement, attached: Attached<'_>) -> Result<Statement, String> {
    let deny = match s.effect.as_str() {
        "Allow" => false,
        "Deny" => true,
        other => return Err(format!("Effect {other:?} is not Allow or Deny")),
    };
    let principals = match (attached, s.principal) {
        (Attached::Principal, None) => None,
        (Attached::Principal, Some(_)) => {
            return Err("Principal is only for bucket policies".into())
        }
        (Attached::Bucket(_), None) => {
            return Err("a bucket policy statement needs a Principal".into())
        }
        (Attached::Bucket(_), Some(RawPrincipal::Any(a))) if a == "*" => None,
        (Attached::Bucket(_), Some(RawPrincipal::Any(a))) => {
            return Err(format!(
                "Principal {a:?}: use \"*\" or {{\"AWS\": [...]}} with access keys"
            ))
        }
        (Attached::Bucket(_), Some(RawPrincipal::Named(mut m))) => {
            let names = m.0.remove("AWS").map(Many::list).unwrap_or_default();
            if names.is_empty() || !m.0.is_empty() {
                return Err("Principal takes only a non-empty \"AWS\" list".into());
            }
            if names.iter().any(|n| n == "*") {
                None
            } else {
                if let Some(n) = names.iter().find(|n| n.contains(['*', '?', '$'])) {
                    return Err(format!("Principal {n:?}: wildcards are not supported"));
                }
                Some(names)
            }
        }
    };
    let actions = s.action.list();
    if actions.is_empty() {
        return Err("Action is empty".into());
    }
    if let Some(a) = actions
        .iter()
        .find(|a| !ACTIONS.iter().any(|known| action_matches(a, known)))
    {
        return Err(format!(
            "Action {a:?} matches nothing the gateway authorizes"
        ));
    }
    let resources = s.resource.list();
    if resources.is_empty() {
        return Err("Resource is empty".into());
    }
    for r in &resources {
        no_variables(r)?;
        let ok = match attached {
            Attached::Principal => {
                r == "*" || r.strip_prefix(ARN).is_some_and(|rest| !rest.is_empty())
            }
            Attached::Bucket(b) => {
                r == "*"
                    || r.strip_prefix(ARN)
                        .and_then(|rest| rest.strip_prefix(b))
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            }
        };
        if !ok {
            return Err(match attached {
                Attached::Principal => {
                    format!("Resource {r:?} is not \"*\" or {ARN}<bucket>[/<key>]")
                }
                Attached::Bucket(b) => {
                    format!("Resource {r:?} is not within the policy's bucket {b}")
                }
            });
        }
    }
    let mut conditions = Vec::new();
    for (op_name, keys) in s.condition.0 {
        let op = match op_name.as_str() {
            "StringEquals" => Operator::StringEquals,
            "StringNotEquals" => Operator::StringNotEquals,
            "StringLike" => Operator::StringLike,
            "StringNotLike" => Operator::StringNotLike,
            "IpAddress" => Operator::IpAddress,
            "NotIpAddress" => Operator::NotIpAddress,
            "Bool" => Operator::Bool,
            _ => return Err(format!("condition operator {op_name:?} is not supported")),
        };
        if keys.0.is_empty() {
            return Err(format!("condition operator {op_name:?} names no key"));
        }
        for (key_name, value) in keys.0 {
            let key = match key_name.to_ascii_lowercase().as_str() {
                "aws:username" => Key::Username,
                "s3:prefix" => Key::Prefix,
                "aws:sourceip" => Key::SourceIp,
                "aws:securetransport" => Key::SecureTransport,
                _ => return Err(format!("condition key {key_name:?} is not supported")),
            };
            let fits = match key {
                Key::Username | Key::Prefix => matches!(
                    op,
                    Operator::StringEquals
                        | Operator::StringNotEquals
                        | Operator::StringLike
                        | Operator::StringNotLike
                ),
                Key::SourceIp => matches!(op, Operator::IpAddress | Operator::NotIpAddress),
                Key::SecureTransport => op == Operator::Bool,
            };
            if !fits {
                return Err(format!("{op_name} cannot be used with {key_name}"));
            }
            let values = match value {
                Value::Bool(b) if op == Operator::Bool => vec![b.to_string()],
                Value::Bool(_) => return Err(format!("{key_name} takes strings")),
                Value::Many(m) => m.list(),
            };
            if values.is_empty() {
                return Err(format!("{key_name} has no value"));
            }
            values.iter().try_for_each(|v| no_variables(v))?;
            if op == Operator::Bool && values.iter().any(|v| v != "true" && v != "false") {
                return Err(format!("{key_name} takes true or false"));
            }
            let networks = match key {
                Key::SourceIp => values
                    .iter()
                    .map(|v| Network::parse(v).ok_or_else(|| format!("{v:?} is not an address")))
                    .collect::<Result<_, _>>()?,
                _ => Vec::new(),
            };
            conditions.push(Condition {
                op,
                key,
                values,
                networks,
            });
        }
    }
    Ok(Statement {
        deny,
        principals,
        actions,
        resources,
        conditions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(statements: &str) -> Policy {
        Policy::parse(
            &format!(r#"{{"Version":"2012-10-17","Statement":[{statements}]}}"#),
            Attached::Principal,
        )
        .unwrap()
    }

    fn cx() -> Context<'static> {
        Context {
            principal: "alice",
            source_ip: Some("10.1.2.3".parse().unwrap()),
            secure: Some(true),
            prefix: None,
        }
    }

    const ALL: &str = r#"{"Effect":"Allow","Action":"s3:*","Resource":"*"}"#;

    #[test]
    fn matches_wildcards() {
        for (p, t) in [
            ("*", ""),
            ("a*", "a/b/c"),
            ("a?c", "abc"),
            ("*.log", "x/y.log"),
            ("a*b*c", "aXbYbZc"),
            ("é?", "éü"),
        ] {
            assert!(wildcard(p, t), "{p} {t}");
        }
        for (p, t) in [("", "a"), ("a?", "a"), ("a*b", "a"), ("*.log", "x.logs")] {
            assert!(!wildcard(p, t), "{p} {t}");
        }
    }

    #[test]
    fn finds_denials_anywhere_in_a_bucket() {
        let prefix = "arn:aws:s3:::data/";
        for p in [
            "*",
            "arn:aws:s3:::data/*",
            "arn:aws:s3:::data/keep/k",
            "arn:aws:s3:::dat*",
            "arn:aws:s3:::dat?/x",
            "arn:aws:s3:::*/x",
        ] {
            assert!(reaches(p, prefix), "{p}");
        }
        for p in [
            "arn:aws:s3:::data",
            "arn:aws:s3:::data-old/*",
            "arn:aws:s3:::other/*",
            "arn:aws:s3:::dat?",
        ] {
            assert!(!reaches(p, prefix), "{p}");
        }
    }

    #[test]
    fn denies_by_default_and_an_explicit_deny_wins() {
        let empty = policy("");
        let r = arn("b", Some("k"));
        assert_eq!(empty.evaluate(GET_OBJECT, &r, &cx()), Decision::NoAllow);
        let read = policy(
            r#"{"Effect":"Allow","Action":"s3:GetObject","Resource":"arn:aws:s3:::b/pub/*"}"#,
        );
        let ok = arn("b", Some("pub/x"));
        assert_eq!(read.evaluate(GET_OBJECT, &ok, &cx()), Decision::Allow);
        for (action, resource) in [
            (PUT_OBJECT, ok.clone()),
            (GET_OBJECT, arn("b", Some("public"))),
            (GET_OBJECT, arn("bb", Some("pub/x"))),
            (GET_OBJECT, arn("b", None)),
        ] {
            assert_eq!(
                read.evaluate(action, &resource, &cx()),
                Decision::NoAllow,
                "{action} {resource}"
            );
        }
        // A deny wins whichever side of the allow it is written on.
        let deny = r#"{"Effect":"Deny","Action":"s3:get*","Resource":"arn:aws:s3:::b/secret/*"}"#;
        for statements in [format!("{ALL},{deny}"), format!("{deny},{ALL}")] {
            let p = policy(&statements);
            let secret = arn("b", Some("secret/k"));
            assert_eq!(p.evaluate(GET_OBJECT, &secret, &cx()), Decision::Deny);
            assert_eq!(p.evaluate(PUT_OBJECT, &secret, &cx()), Decision::Allow);
        }
    }

    #[test]
    fn judges_conditions() {
        let with = |effect: &str, condition: &str| {
            policy(&format!(
                r#"{ALL},{{"Effect":"{effect}","Action":"s3:*","Resource":"*","Condition":{condition}}}"#
            ))
        };
        let denied = |p: &Policy, cx: &Context<'_>| {
            p.evaluate(GET_OBJECT, &arn("b", Some("k")), cx) == Decision::Deny
        };
        let net = with(
            "Deny",
            r#"{"NotIpAddress":{"aws:SourceIp":["10.0.0.0/8","::1"]}}"#,
        );
        assert!(!denied(&net, &cx()));
        let at = |ip: &str| Context {
            source_ip: Some(ip.parse().unwrap()),
            ..cx()
        };
        assert!(denied(&net, &at("11.0.0.1")));
        assert!(!denied(&net, &at("::ffff:10.9.9.9")));
        assert!(!denied(&net, &at("::1")));
        assert!(denied(&net, &at("::2")));
        // No address known: the deny applies.
        assert!(denied(
            &net,
            &Context {
                source_ip: None,
                ..cx()
            }
        ));
        let tls = with("Deny", r#"{"Bool":{"aws:SecureTransport":false}}"#);
        assert!(!denied(&tls, &cx()));
        assert!(denied(
            &tls,
            &Context {
                secure: Some(false),
                ..cx()
            }
        ));
        // Both keys of a condition must hold.
        let both = with(
            "Deny",
            r#"{"StringEquals":{"aws:username":"alice"},"Bool":{"aws:SecureTransport":"false"}}"#,
        );
        assert!(!denied(&both, &cx()));
        // An allow never applies on an unknown value, negated or not.
        for op in ["IpAddress", "NotIpAddress"] {
            let p = policy(&format!(
                r#"{{"Effect":"Allow","Action":"*","Resource":"*","Condition":{{"{op}":{{"aws:SourceIp":"10.0.0.0/8"}}}}}}"#
            ));
            let unknown = Context {
                source_ip: None,
                ..cx()
            };
            assert_eq!(
                p.evaluate(GET_OBJECT, "arn:aws:s3:::b/k", &unknown),
                Decision::NoAllow
            );
        }
        let list = policy(
            r#"{"Effect":"Allow","Action":"s3:ListBucket","Resource":"arn:aws:s3:::b","Condition":{"StringLike":{"s3:prefix":"home/*"}}}"#,
        );
        for (prefix, want) in [
            (Some("home/a"), Decision::Allow),
            (Some(""), Decision::NoAllow),
            (Some("other/"), Decision::NoAllow),
            (None, Decision::NoAllow),
        ] {
            let cx = Context { prefix, ..cx() };
            assert_eq!(
                list.evaluate(LIST_BUCKET, "arn:aws:s3:::b", &cx),
                want,
                "{prefix:?}"
            );
        }
    }

    #[test]
    fn refuses_whatever_it_does_not_understand() {
        let s = |body: &str| format!(r#"{{"Statement":[{body}]}}"#);
        let with = |extra: &str| {
            s(&format!(
                r#"{{"Effect":"Deny","Action":"s3:GetObject","Resource":"*",{extra}}}"#
            ))
        };
        let bad = [
            "{}".to_string(),
            r#"{"Version":"2008-10-17","Statement":[]}"#.into(),
            r#"{"Statement":[],"Extra":1}"#.into(),
            s(r#"{"Effect":"allow","Action":"*","Resource":"*"}"#),
            s(r#"{"Effect":"Deny","NotAction":"s3:GetObject","Resource":"*"}"#),
            s(r#"{"Effect":"Deny","Action":"*","NotResource":"*"}"#),
            s(r#"{"Effect":"Deny","Action":"s3:GetObjcet","Resource":"*"}"#),
            s(r#"{"Effect":"Deny","Action":[],"Resource":"*"}"#),
            s(r#"{"Effect":"Deny","Action":"*","Resource":"my-bucket/*"}"#),
            s(r#"{"Effect":"Deny","Action":"*","Resource":"arn:aws:s3:::b/${aws:username}/*"}"#),
            with(r#""Principal":"*""#),
            with(r#""Condition":{"NumericLessThan":{"s3:max-keys":"1"}}"#),
            with(r#""Condition":{"StringEquals":{"aws:Referer":"x"}}"#),
            with(r#""Condition":{"StringEquals":{"aws:SourceIp":"10.0.0.1"}}"#),
            with(r#""Condition":{"IpAddress":{"aws:SourceIp":"10.0.0.0/33"}}"#),
            with(r#""Condition":{"IpAddressIfExists":{"aws:SourceIp":"10.0.0.1"}}"#),
            with(r#""Condition":{"Bool":{"aws:SecureTransport":"no"}}"#),
            with(
                r#""Condition":{"StringEquals":{"aws:username":"a"},"StringEquals":{"s3:prefix":"b"}}"#,
            ),
        ];
        for json in bad {
            assert!(
                Policy::parse(&json, Attached::Principal).is_err(),
                "accepted {json}"
            );
        }
    }

    #[test]
    fn bucket_policies_name_principals_and_stay_in_their_bucket() {
        let parse = |principal: &str, resource: &str| {
            Policy::parse(
                &format!(
                    r#"{{"Statement":[{{"Effect":"Allow",{principal}"Action":"*","Resource":"{resource}"}}]}}"#
                ),
                Attached::Bucket("data"),
            )
        };
        let p = parse(r#""Principal":{"AWS":["alice"]},"#, "arn:aws:s3:::data/*").unwrap();
        let r = arn("data", Some("k"));
        assert_eq!(p.evaluate(GET_OBJECT, &r, &cx()), Decision::Allow);
        let bob = Context {
            principal: "bob",
            ..cx()
        };
        assert_eq!(p.evaluate(GET_OBJECT, &r, &bob), Decision::NoAllow);
        assert!(parse(r#""Principal":"*","#, "arn:aws:s3:::data").is_ok());
        for (principal, resource) in [
            ("", "arn:aws:s3:::data"),
            (r#""Principal":"alice","#, "*"),
            (r#""Principal":{"AWS":[]},"#, "*"),
            (r#""Principal":{"AWS":"a*"},"#, "*"),
            (r#""Principal":{"Service":"x"},"#, "*"),
            (r#""Principal":"*","#, "arn:aws:s3:::other/*"),
            (r#""Principal":"*","#, "arn:aws:s3:::data-old/*"),
            (r#""Principal":"*","#, "arn:aws:s3:::dat*"),
        ] {
            assert!(parse(principal, resource).is_err(), "{principal}{resource}");
        }
    }
}

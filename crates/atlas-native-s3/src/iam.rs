// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Access policies for keys, roles and buckets (`--iam-file`), and how they are applied to a
//! request. Policies only narrow: the key's or role's grant (its buckets and `read_only`) is
//! checked as before, and a policy can refuse what the grant allows, never add to it.

use std::{
    collections::{BTreeSet, HashMap},
    net::IpAddr,
    path::Path,
    sync::Arc,
};

use s3s::{
    access::{S3Access, S3AccessContext},
    auth::{S3Auth, SecretKey, SimpleAuth},
    path::S3Path,
    s3_error,
    service::S3ServiceBuilder,
    S3Error, S3ErrorCode, S3Result,
};
use serde::Deserialize;

use crate::{
    audit::{self, ConnInfo},
    policy::{self, arn, Attached, Context, Decision, Policy, Unique},
    service::{Gateway, Grant},
    sts::{self, OidcSpec, Sts, StsRoute},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    /// Access key → policy.
    #[serde(default)]
    keys: Unique<policy::Document>,
    /// Bucket → policy.
    #[serde(default)]
    buckets: Unique<policy::Document>,
    oidc: Option<OidcSpec>,
}

#[derive(Default)]
pub struct Iam {
    keys: HashMap<String, Policy>,
    buckets: HashMap<String, Policy>,
    sts: Option<Sts>,
}

impl Iam {
    /// Reads the policy file. Every key and bucket it names must be configured, so a misspelled
    /// name cannot leave one unrestricted. `base` resolves the file's relative paths.
    pub fn parse(
        json: &[u8],
        base: &Path,
        access_keys: &BTreeSet<&str>,
        buckets: &BTreeSet<&str>,
        sts_key: Option<&[u8]>,
    ) -> Result<Self, String> {
        let file: File = serde_json::from_slice(json).map_err(|e| e.to_string())?;
        let mut iam = Iam::default();
        for (key, doc) in file.keys.0 {
            if !access_keys.contains(key.as_str()) {
                return Err(format!("keys: access key {key:?} is not configured"));
            }
            let p = Policy::compile(doc, Attached::Principal)
                .map_err(|e| format!("policy of key {key}: {e}"))?;
            iam.keys.insert(key, p);
        }
        for (bucket, doc) in file.buckets.0 {
            if !buckets.contains(bucket.as_str()) {
                return Err(format!("buckets: bucket {bucket:?} is not configured"));
            }
            let p = Policy::compile(doc, Attached::Bucket(&bucket))
                .map_err(|e| format!("policy of bucket {bucket}: {e}"))?;
            iam.buckets.insert(bucket, p);
        }
        match (file.oidc, sts_key) {
            (Some(spec), Some(key)) => {
                if let Some(k) = access_keys.iter().find(|k| k.starts_with(sts::KEY_PREFIX)) {
                    return Err(format!(
                        "access key {k}: {} is reserved for temporary credentials",
                        sts::KEY_PREFIX
                    ));
                }
                iam.sts = Some(Sts::new(spec, key, base, buckets)?);
            }
            (Some(_), None) => return Err("oidc needs an STS signing key".into()),
            (None, Some(_)) => return Err("an STS signing key is given but no oidc".into()),
            (None, None) => {}
        }
        Ok(iam)
    }

    pub(crate) fn sts(&self) -> Option<&Sts> {
        self.sts.as_ref()
    }

    /// The grant of temporary credentials whose signature has been verified.
    pub(crate) fn role_grant(&self, access_key: &str) -> Option<&Grant> {
        let session = sts::parse_key_id(access_key)?;
        self.sts.as_ref()?.grant(session.role)
    }

    /// The name of the caller in policies and audit records, and its policy.
    fn principal(&self, access_key: &str) -> (String, Option<&Policy>) {
        if let Some(sts) = &self.sts {
            if let Some(s) = sts::parse_key_id(access_key) {
                return (format!("role:{}", s.role), sts.policy(s.role));
            }
        }
        (access_key.to_string(), self.keys.get(access_key))
    }

    /// Both the caller's policy and the bucket's, where set, must allow the request.
    fn evaluate(&self, access_key: &str, ask: &Ask<'_>) -> Result<(), &'static str> {
        let (name, own) = self.principal(access_key);
        let bucket = ask.bucket.and_then(|b| self.buckets.get(b));
        if own.is_none() && bucket.is_none() {
            // A temporary credential always has a policy; one without is of a removed role.
            if self.sts.is_some() && sts::parse_key_id(access_key).is_some() {
                return Err("the role no longer exists");
            }
            return Ok(());
        }
        let Some(action) = ask.action else {
            return Err("the operation is not one a policy can allow");
        };
        let resource = match ask.bucket {
            Some(b) => arn(b, ask.key),
            None => arn("*", None),
        };
        let cx = Context {
            principal: &name,
            source_ip: ask.source_ip,
            secure: ask.secure,
            prefix: ask.prefix,
        };
        for (policy, deny, missing) in [
            (
                own,
                "denied by the caller's policy",
                "not allowed by the caller's policy",
            ),
            (
                bucket,
                "denied by the bucket policy",
                "not allowed by the bucket policy",
            ),
        ] {
            let Some(policy) = policy else { continue };
            if policy::unversioned(action)
                .is_some_and(|a| policy.evaluate(a, &resource, &cx) == Decision::Deny)
                || ask.bucket.is_some_and(|b| {
                    policy::carried_out(action)
                        .iter()
                        .any(|a| policy.denies_within(a, b, &cx))
                })
            {
                return Err(deny);
            }
            match policy.evaluate(action, &resource, &cx) {
                Decision::Allow => {}
                Decision::Deny => return Err(deny),
                Decision::NoAllow => return Err(missing),
            }
        }
        Ok(())
    }
}

/// One thing a request wants to do.
struct Ask<'a> {
    action: Option<&'static str>,
    bucket: Option<&'a str>,
    key: Option<&'a str>,
    prefix: Option<&'a str>,
    source_ip: Option<IpAddr>,
    secure: Option<bool>,
}

fn refused(reason: &'static str) -> S3Error {
    tracing::debug!(reason, "refused by policy");
    s3_error!(AccessDenied)
}

impl Gateway {
    /// Applies the policies to one action. Without a policy file, or for a caller and bucket
    /// without policies, everything passes.
    pub(crate) fn permit(
        &self,
        access_key: Option<&str>,
        ext: &http::Extensions,
        action: Option<&'static str>,
        bucket: Option<&str>,
        key: Option<&str>,
        prefix: Option<&str>,
    ) -> S3Result<()> {
        let Some(iam) = self.iam() else { return Ok(()) };
        // Unauthenticated gateways (tests only) have no one to hold a policy.
        let Some(access_key) = access_key else {
            return Ok(());
        };
        let conn = ext.get::<ConnInfo>();
        let ask = Ask {
            action,
            bucket,
            key,
            prefix,
            source_ip: conn.and_then(|c| c.peer),
            secure: conn.map(|c| c.tls),
        };
        iam.evaluate(access_key, &ask).map_err(|reason| {
            audit::note(ext, |e| e.reason = Some(reason.into()));
            refused(reason)
        })
    }
}

/// The action of an operation that names its resource in the path.
enum Needs {
    Action(&'static str),
    /// The handler asks: it needs the listing prefix, or each key of the body.
    Handler,
    /// Not one a policy can allow (including browser form uploads, whose key is in the form).
    Unknown,
}

fn needs(operation: &str, versioned: bool) -> Needs {
    use policy as p;
    Needs::Action(match operation {
        // These ask in the handler, which knows the version of each entry or copy source.
        "ListObjects"
        | "ListObjectsV2"
        | "ListObjectVersions"
        | "ListMultipartUploads"
        | "DeleteObjects" => return Needs::Handler,
        // As in AWS, retention and legal hold have one action for every version.
        "GetObjectRetention" => p::GET_RETENTION,
        "PutObjectRetention" => p::PUT_RETENTION,
        "GetObjectLegalHold" => p::GET_LEGAL_HOLD,
        "PutObjectLegalHold" => p::PUT_LEGAL_HOLD,
        "HeadObject" | "GetObject" if versioned => p::GET_VERSION,
        "DeleteObject" if versioned => p::DELETE_VERSION,
        "GetObjectTagging" if versioned => p::GET_VERSION_TAGGING,
        "PutObjectTagging" if versioned => p::PUT_VERSION_TAGGING,
        "DeleteObjectTagging" if versioned => p::DELETE_VERSION_TAGGING,
        // Nothing else takes a version: a grant for it must not cover a request naming one.
        _ if versioned => return Needs::Unknown,
        "ListBuckets" => p::LIST_ALL_BUCKETS,
        "HeadBucket" => p::LIST_BUCKET,
        "GetBucketLocation" => p::GET_BUCKET_LOCATION,
        "CreateBucket" => p::CREATE_BUCKET,
        "DeleteBucket" => p::DELETE_BUCKET,
        "GetBucketVersioning" => p::GET_VERSIONING,
        "PutBucketVersioning" => p::PUT_VERSIONING,
        "GetObjectLockConfiguration" => p::GET_LOCK_CONFIG,
        "PutObjectLockConfiguration" => p::PUT_LOCK_CONFIG,
        "GetBucketLifecycleConfiguration" => p::GET_LIFECYCLE,
        // As in AWS, removing the rules is the same permission as setting them.
        "PutBucketLifecycleConfiguration" | "DeleteBucketLifecycle" => p::PUT_LIFECYCLE,
        "GetBucketTagging" => p::GET_BUCKET_TAGGING,
        // As in AWS, removing the tags is the same permission as setting them.
        "PutBucketTagging" | "DeleteBucketTagging" => p::PUT_BUCKET_TAGGING,
        "GetBucketEncryption" => p::GET_ENCRYPTION,
        // Removing the default is what weakens protection: no less a permission than setting it.
        "PutBucketEncryption" | "DeleteBucketEncryption" => p::PUT_ENCRYPTION,
        "HeadObject" | "GetObject" => p::GET_OBJECT,
        "PutObject"
        | "CopyObject"
        | "CreateMultipartUpload"
        | "UploadPart"
        | "UploadPartCopy"
        | "CompleteMultipartUpload" => p::PUT_OBJECT,
        "DeleteObject" => p::DELETE_OBJECT,
        "GetObjectTagging" => p::GET_TAGGING,
        "PutObjectTagging" => p::PUT_TAGGING,
        "DeleteObjectTagging" => p::DELETE_TAGGING,
        "AbortMultipartUpload" => p::ABORT_UPLOAD,
        "ListParts" => p::LIST_PARTS,
        _ => return Needs::Unknown,
    })
}

/// Runs before every S3 operation, after its signature is verified.
struct Access(Gateway);

#[async_trait::async_trait]
impl S3Access for Access {
    async fn check(&self, cx: &mut S3AccessContext<'_>) -> S3Result<()> {
        let operation = cx.s3_op().name().to_string();
        let (bucket, key) = match cx.s3_path() {
            S3Path::Root => (None, None),
            S3Path::Bucket { bucket } => (Some(bucket.to_string()), None),
            S3Path::Object { bucket, key } => (Some(bucket.to_string()), Some(key.to_string())),
        };
        let access_key = cx.credentials().map(|c| c.access_key.clone());
        let iam = self.0.iam();
        let principal = access_key.as_deref().map(|k| match iam {
            Some(iam) => iam.principal(k).0,
            None => k.to_string(),
        });
        let session = access_key
            .clone()
            .filter(|k| sts::parse_key_id(k).is_some() && iam.is_some_and(|i| i.sts.is_some()));
        // The token of temporary credentials; in the query string for a presigned URL.
        let token = cx
            .headers()
            .get("x-amz-security-token")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .or_else(|| {
                form_urlencoded::parse(cx.uri().query().unwrap_or("").as_bytes())
                    .find(|(k, _)| k.eq_ignore_ascii_case("x-amz-security-token"))
                    .map(|(_, v)| v.into_owned())
            });
        let tagged = cx.headers().contains_key("x-amz-tagging");
        let compares = cx
            .headers()
            .get("if-match")
            .is_some_and(|v| v.as_bytes() != b"*");
        let locks = cx.headers().contains_key("x-amz-object-lock-mode")
            || cx
                .headers()
                .contains_key("x-amz-object-lock-retain-until-date");
        let holds = cx.headers().contains_key("x-amz-object-lock-legal-hold");
        // A request naming a version needs the action on versions.
        let versioned = form_urlencoded::parse(cx.uri().query().unwrap_or("").as_bytes())
            .any(|(k, _)| k == "versionId");
        let ext: &http::Extensions = cx.extensions_mut();
        audit::note(ext, |e| {
            e.operation = Some(operation.clone());
            e.bucket.clone_from(&bucket);
            e.key.clone_from(&key);
            e.principal = principal;
            e.session.clone_from(&session);
        });
        // As without this hook: anonymous requests are refused.
        let access_key =
            access_key.ok_or_else(|| s3_error!(AccessDenied, "Signature is required"))?;
        if let (Some(id), Some(sts)) = (&session, iam.and_then(|i| i.sts())) {
            if !token.is_some_and(|t| sts.token_matches(id, &t)) {
                audit::note(ext, |e| {
                    e.reason = Some("wrong or missing session token".into())
                });
                return Err(S3Error::with_message(
                    S3ErrorCode::InvalidToken,
                    "the session token is wrong or missing",
                ));
            }
        }
        let permit = |action| {
            self.0.permit(
                Some(&access_key),
                ext,
                action,
                bucket.as_deref(),
                key.as_deref(),
                None,
            )
        };
        match needs(&operation, versioned) {
            Needs::Action(action) => {
                permit(Some(action))?;
                let writes_tags = matches!(
                    operation.as_str(),
                    "PutObject" | "CopyObject" | "CreateMultipartUpload"
                );
                // Comparing an ETag tells something about the content: it takes reading too.
                if operation == "DeleteObject" && compares {
                    permit(Some(policy::GET_OBJECT))?;
                }
                if tagged && writes_tags {
                    permit(Some(policy::PUT_TAGGING))?;
                }
                // Retention cannot be undone, so writing does not include setting it.
                if locks && writes_tags {
                    permit(Some(policy::PUT_RETENTION))?;
                }
                if holds && writes_tags {
                    permit(Some(policy::PUT_LEGAL_HOLD))?;
                }
                Ok(())
            }
            Needs::Handler => Ok(()),
            Needs::Unknown => permit(None),
        }
    }
}

/// Static access keys, and temporary ones when STS is configured.
struct Auth {
    keys: SimpleAuth,
    iam: Option<Arc<Iam>>,
}

#[async_trait::async_trait]
impl S3Auth for Auth {
    async fn get_secret_key(&self, access_key: &str) -> S3Result<SecretKey> {
        if let Some(sts) = self.iam.as_deref().and_then(Iam::sts) {
            if let Some(session) = sts::parse_key_id(access_key) {
                if sts.grant(session.role).is_none() {
                    return Err(s3_error!(InvalidAccessKeyId));
                }
                if session.expires <= sts::unix_now() {
                    return Err(S3Error::with_message(
                        S3ErrorCode::ExpiredToken,
                        "the temporary credentials have expired",
                    ));
                }
                return Ok(sts.secret_key(access_key).into());
            }
        }
        self.keys.get_secret_key(access_key).await
    }
}

/// The S3 service of an authenticated gateway: signatures, policies and, when configured, STS.
pub fn service_builder(gateway: Gateway, keys: SimpleAuth) -> S3ServiceBuilder {
    let iam = gateway.iam().cloned();
    let mut b = S3ServiceBuilder::new(gateway.clone());
    b.set_auth(Auth {
        keys,
        iam: iam.clone(),
    });
    b.set_access(Access(gateway));
    if let Some(iam) = iam.filter(|i| i.sts.is_some()) {
        b.set_route(StsRoute(iam));
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_names_that_are_not_configured() {
        let keys = BTreeSet::from(["alice"]);
        let buckets = BTreeSet::from(["data"]);
        let parse = |json: &str| {
            Iam::parse(json.as_bytes(), Path::new("."), &keys, &buckets, None).map(|_| ())
        };
        parse("{}").unwrap();
        parse(r#"{"keys":{"alice":{"Statement":[]}},"buckets":{"data":{"Statement":[]}}}"#)
            .unwrap();
        for bad in [
            r#"{"keys":{"alcie":{"Statement":[]}}}"#,
            r#"{"buckets":{"dta":{"Statement":[]}}}"#,
            r#"{"key":{}}"#,
            r#"{"keys":{"alice":{"Statement":[]},"alice":{"Statement":[]}}}"#,
            r#"{"oidc":{"providers":[],"roles":{}}}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(Iam::parse(b"{}", Path::new("."), &keys, &buckets, Some(&[0u8; 32])).is_err());
    }
}

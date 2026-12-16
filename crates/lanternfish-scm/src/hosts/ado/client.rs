//! The Azure DevOps classification table and cost learning (design §20.9,
//! §20.10). Pure functions over a response; the adapter's `call` applies
//! them.
//!
//! ADO-specific rows are decided here, before the shared
//! [`crate::error::classify`] table, so `error.rs` needs no ADO edits:
//! - **203**, or a non-JSON 2xx body on an `_apis` path, is the sign-in
//!   page a bad token gets (U, §20.11 N6): `CredentialFailure`, never a
//!   success (the shared table would take any 2xx as `Ok`);
//! - `TF401444` (sign-in required) and `TF400813` (not authorized) are
//!   `CredentialFailure` whatever the status;
//! - a 400 naming an unsupported api-version is `Protocol`, and the
//!   adapter re-probes the version (§20.1);
//! - 410, or a 4xx body naming global-PAT or Azure DevOps OAuth
//!   retirement, is `PlatformRetired`;
//! - a refused ACL, Identities or entitlements read for a resource (401,
//!   403, 203, a sign-in page, or a TF400813/TF401444 body) is
//!   `PermsUnreadable` (the repos go `unsynced`); this row is checked
//!   **first**, since ADO's usual answer to a missing scope is a 401
//!   TF400813, which would otherwise be a `CredentialFailure` and keep the
//!   last grants in force;
//! - everything else, including 200 + `Retry-After` (`OkThrottled`) and
//!   429 `TF400733` (`Throttled`), follows the shared table.

use std::time::Duration;

use crate::caps::HostKind;
use crate::error::{BucketId, Classified, HostError, Observation, RequestContext, classify};
use crate::http::Response;

use super::wire::{self, WError};

/// Error bodies larger than this are not parsed for codes.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// What a response body says, reduced to the facts classification needs.
/// The message itself never leaves this function (it is untrusted text).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BodyFacts {
    pub tf_code: Option<String>,
    pub version_error: bool,
    pub retired: bool,
    /// A 2xx body that is not JSON (an HTML sign-in page).
    pub not_json: bool,
}

/// Reduce a response body to [`BodyFacts`].
pub fn body_facts(resp: &Response) -> BodyFacts {
    let mut f = BodyFacts::default();
    let first = resp.body.iter().copied().find(|b| !b.is_ascii_whitespace());
    let html_type = resp
        .header("content-type")
        .is_some_and(|c| c.to_ascii_lowercase().contains("text/html"));
    if (200..300).contains(&resp.status)
        && ((first.is_some() && !matches!(first, Some(b'{') | Some(b'[') | Some(b'"')))
            || html_type)
    {
        f.not_json = true;
        return f;
    }
    if resp.status < 400 || resp.body.len() > MAX_ERROR_BODY {
        return f;
    }
    let Ok(e) = serde_json::from_slice::<WError>(&resp.body) else {
        return f;
    };
    let msg = e.message.unwrap_or_default();
    let lower = msg.to_ascii_lowercase();
    let key = e.type_key.unwrap_or_default();
    f.tf_code = wire::tf_code(&msg);
    // Shape inferred (VssVersionOutOfRangeException); see module docs.
    f.version_error = resp.status == 400
        && (key.contains("VersionOutOfRange")
            || (lower.contains("api version") || lower.contains("api-version"))
                && (lower.contains("out of range")
                    || lower.contains("not supported")
                    || lower.contains("unsupported")));
    let retire_word = lower.contains("retire")
        || lower.contains("deprecat")
        || lower.contains("no longer supported");
    f.retired = retire_word
        && ((lower.contains("global")
            && (lower.contains("personal access token") || lower.contains("pat")))
            || lower.contains("oauth"));
    f
}

/// Request flags that change classification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    /// The request reads an ACL, Identities or entitlements (§20.10).
    pub perm_endpoint: bool,
}

/// `Retry-After` in seconds (integer or decimal), clamped to
/// [`crate::cost::MAX_THROTTLE`] (review M2; was a day).
pub fn retry_after(resp: &Response) -> Option<Duration> {
    crate::cost::parse_retry_after(resp.header("retry-after")?)
}

/// The ADO table, then the shared one (module docs).
pub fn classify_ado(
    kind: HostKind,
    resp: &Response,
    facts: &BodyFacts,
    ctx: RequestContext,
    endpoint: String,
    flags: Flags,
    bucket: BucketId,
) -> Classified {
    let identity = match &ctx {
        RequestContext::SyncIdentity { identity }
        | RequestContext::Resource { identity, .. }
        | RequestContext::UserProbe { identity, .. }
        | RequestContext::Git { identity, .. }
        | RequestContext::SelfCheck { identity, .. } => identity.clone(),
    };
    let cred = |detail: String| {
        Classified::Err(HostError::CredentialFailure {
            identity: identity.clone(),
            detail,
        })
    };
    // A permission read the sync identity is refused, in any of ADO's
    // shapes (401/403, a TF400813/TF401444 body, a 203 or HTML sign-in
    // page): the resource's permissions are unreadable, so its repos go
    // `unsynced` at once (§20.10). Checked first: ADO's usual answer to a
    // missing scope is a 401 TF400813, and as a `CredentialFailure` the
    // daemon would keep serving the last sweep's grants.
    let refused = matches!(resp.status, 203 | 401 | 403)
        || facts.not_json
        || facts
            .tf_code
            .as_deref()
            .is_some_and(|tf| matches!(tf, "TF401444" | "TF400813"));
    if flags.perm_endpoint && refused {
        match &ctx {
            RequestContext::Resource { resource, .. }
            | RequestContext::SelfCheck { resource, .. } => {
                return Classified::Err(HostError::PermsUnreadable {
                    resource: resource.clone(),
                });
            }
            _ => {}
        }
    }
    if resp.status == 203 || facts.not_json {
        return cred(format!(
            "{endpoint}: {} with a non-JSON body: a sign-in page, the token was not accepted (design §20.11 N6)",
            resp.status
        ));
    }
    // A refused hook-management operation leaves the subscription in place.
    // Its caller distinguishes a management refusal from a missing record.
    if matches!(resp.status, 401 | 403)
        && let RequestContext::Resource {
            resource: resource @ crate::error::ResourceRef::Subscription { .. },
            ..
        } = &ctx
    {
        return Classified::Err(HostError::PermsUnreadable {
            resource: resource.clone(),
        });
    }
    if let Some(tf) = facts.tf_code.as_deref()
        && matches!(tf, "TF401444" | "TF400813")
    {
        return cred(format!("{endpoint}: {tf}"));
    }
    if facts.version_error {
        return Classified::Err(HostError::Protocol {
            detail: format!("{endpoint}: unsupported api-version"),
        });
    }
    if resp.status == 410 || ((400..500).contains(&resp.status) && facts.retired) {
        return Classified::Err(HostError::PlatformRetired {
            endpoint,
            code: facts.tf_code.clone(),
        });
    }
    if resp.status == 401 && kind == HostKind::AdoServer {
        return cred(format!(
            "{endpoint}: 401 (on Azure DevOps Server, IIS Basic Authentication must be disabled for PATs [AD38])"
        ));
    }
    let mut o = Observation::new(resp.status, ctx, endpoint);
    o.bucket = bucket;
    o.retry_after = retry_after(resp);
    classify(kind, &o)
}

/// TSTU facts from the rate-limit headers [AD24]: the request's cost
/// (`X-RateLimit-Cost`, "if present"), and the limit and remaining.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RateFacts {
    pub cost: Option<f64>,
    pub limit: Option<f64>,
    pub remaining: Option<f64>,
}

/// Parse the rate-limit headers. Values are untrusted: non-finite,
/// negative or absurd values are dropped.
pub fn rate_facts(resp: &Response) -> RateFacts {
    let num = |h: &str, max: f64| {
        resp.header(h)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0 && *v <= max)
    };
    RateFacts {
        cost: num("x-ratelimit-cost", 200.0),
        limit: num("x-ratelimit-limit", 1.0e6).filter(|v| *v > 0.0),
        remaining: num("x-ratelimit-remaining", 1.0e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{ErrorClass, ResourceRef};
    use crate::model::{HostId, HostRepoId, IdentityId, RepoKey};

    fn resp(status: u16, headers: &[(&str, &str)], body: &str) -> Response {
        Response {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn resource() -> RequestContext {
        RequestContext::Resource {
            identity: IdentityId("sync".into()),
            resource: ResourceRef::Repo {
                repo: RepoKey::new(
                    HostId::new("ado").unwrap(),
                    HostRepoId::new("00000000-0000-0000-0000-000000000001").unwrap(),
                ),
            },
        }
    }

    fn run(kind: HostKind, r: &Response, flags: Flags) -> Classified {
        classify_ado(
            kind,
            r,
            &body_facts(r),
            resource(),
            "GET /x".into(),
            flags,
            BucketId("tstu".into()),
        )
    }

    fn class(c: &Classified) -> Option<ErrorClass> {
        match c {
            Classified::Err(e) => Some(e.class()),
            _ => None,
        }
    }

    /// Every row of design §20.10 that a response can trigger.
    #[test]
    fn the_ado_table() {
        let s = HostKind::AdoServices;
        let none = Flags::default();
        // 200 + Retry-After: use the body, pause the bucket.
        assert!(matches!(
            run(s, &resp(200, &[("retry-after", "7")], "{}"), none),
            Classified::OkThrottled { retry_after, .. } if retry_after == Duration::from_secs(7)
        ));
        assert_eq!(run(s, &resp(200, &[], "{}"), none), Classified::Ok);
        // 429 TF400733.
        let t = run(
            s,
            &resp(
                429,
                &[("retry-after", "30")],
                r#"{"message":"TF400733: The request has been canceled"}"#,
            ),
            none,
        );
        assert!(
            matches!(t, Classified::Err(HostError::Throttled { retry_after: Some(d), .. }) if d == Duration::from_secs(30))
        );
        // 401, TF401444, TF400813 (even on a 404).
        for r in [
            resp(401, &[], "{}"),
            resp(401, &[], r#"{"message":"TF401444: Please sign-in"}"#),
            resp(404, &[], r#"{"message":"TF400813: not authorized"}"#),
        ] {
            assert_eq!(
                class(&run(s, &r, none)),
                Some(ErrorClass::CredentialFailure)
            );
        }
        // 203 and a 200 HTML sign-in page.
        assert_eq!(
            class(&run(s, &resp(203, &[], "{}"), none)),
            Some(ErrorClass::CredentialFailure)
        );
        assert_eq!(
            class(&run(s, &resp(200, &[], "<html>sign in</html>"), none)),
            Some(ErrorClass::CredentialFailure)
        );
        assert_eq!(
            class(&run(
                s,
                &resp(200, &[("content-type", "text/html")], "{}"),
                none
            )),
            Some(ErrorClass::CredentialFailure)
        );
        // 403 on a permission read: PermsUnreadable, never gone.
        assert_eq!(
            class(&run(
                s,
                &resp(403, &[], "{}"),
                Flags {
                    perm_endpoint: true
                }
            )),
            Some(ErrorClass::PermsUnreadable)
        );
        // ADO's usual missing-scope answer on a permission read, a 401
        // with a TF400813 body (or a sign-in page): still PermsUnreadable.
        let perm = Flags {
            perm_endpoint: true,
        };
        for r in [
            resp(
                401,
                &[],
                r#"{"message":"TF400813: The user 'x' is not authorized to access this resource."}"#,
            ),
            resp(404, &[], r#"{"message":"TF400813: not authorized"}"#),
            resp(401, &[], r#"{"message":"TF401444: Please sign-in"}"#),
            resp(203, &[], "{}"),
            resp(200, &[], "<html>sign in</html>"),
            resp(
                401,
                &[],
                r#"{"message":"Global personal access tokens are retired."}"#,
            ),
        ] {
            assert_eq!(
                class(&run(s, &r, perm)),
                Some(ErrorClass::PermsUnreadable),
                "{}",
                r.status
            );
        }
        // A sync-identity read (entitlements) keeps the credential row.
        let e = classify_ado(
            s,
            &resp(401, &[], r#"{"message":"TF400813: no"}"#),
            &body_facts(&resp(401, &[], r#"{"message":"TF400813: no"}"#)),
            RequestContext::SyncIdentity {
                identity: IdentityId("sync".into()),
            },
            "GET /x".into(),
            perm,
            BucketId("tstu".into()),
        );
        assert_eq!(class(&e), Some(ErrorClass::CredentialFailure));
        // 404 on a repo: unconfirmed gone.
        assert_eq!(
            class(&run(s, &resp(404, &[], "{}"), none)),
            Some(ErrorClass::ResourceGoneUnconfirmed)
        );
        // Unsupported api-version (shape inferred).
        let v = resp(
            400,
            &[],
            r#"{"message":"The requested REST API version of 7.1 is out of range for this server.","typeKey":"VssVersionOutOfRangeException"}"#,
        );
        assert!(body_facts(&v).version_error);
        assert_eq!(class(&run(s, &v, none)), Some(ErrorClass::Protocol));
        // A different 400 is not a version error.
        let other = resp(400, &[], r#"{"message":"bad filter"}"#);
        assert!(!body_facts(&other).version_error);
        // 410 and retirement bodies.
        assert_eq!(
            class(&run(s, &resp(410, &[], ""), none)),
            Some(ErrorClass::PlatformRetired)
        );
        assert_eq!(
            class(&run(
                s,
                &resp(
                    401,
                    &[],
                    r#"{"message":"Global personal access tokens are retired."}"#
                ),
                none
            )),
            Some(ErrorClass::PlatformRetired)
        );
        // Server 401 names the IIS cause.
        assert!(matches!(
            run(HostKind::AdoServer, &resp(401, &[], ""), none),
            Classified::Err(HostError::CredentialFailure { detail, .. }) if detail.contains("IIS")
        ));
        // 5xx transient.
        assert_eq!(
            class(&run(s, &resp(503, &[], ""), none)),
            Some(ErrorClass::Transient)
        );
    }

    #[test]
    fn rate_headers_are_bounded() {
        let r = resp(
            200,
            &[
                ("x-ratelimit-cost", "0.01234"),
                ("x-ratelimit-limit", "200"),
                ("x-ratelimit-remaining", "150.5"),
            ],
            "{}",
        );
        assert_eq!(
            rate_facts(&r),
            RateFacts {
                cost: Some(0.01234),
                limit: Some(200.0),
                remaining: Some(150.5)
            }
        );
        let bad = resp(
            200,
            &[
                ("x-ratelimit-cost", "NaN"),
                ("x-ratelimit-limit", "-1"),
                ("x-ratelimit-remaining", "inf"),
            ],
            "{}",
        );
        assert_eq!(rate_facts(&bad), RateFacts::default());
        assert_eq!(
            retry_after(&resp(200, &[("retry-after", "1.5")], "")),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(retry_after(&resp(200, &[("retry-after", "x")], "")), None);
    }
}

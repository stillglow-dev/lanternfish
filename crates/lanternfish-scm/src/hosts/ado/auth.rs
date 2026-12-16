//! Credentials for the Azure DevOps adapter (design §20.2).
//!
//! What is accepted:
//! - **Services**: Entra managed identity, Entra service principal with a
//!   federated assertion or a client secret (warned), and an
//!   organization-scoped PAT (warned, declared expiry). The certificate
//!   form needs a JWT signer that the workspace does not have yet (design
//!   §20.13 A-M8), so it is refused with that reason.
//! - **Server**: a PAT only (HTTP Basic with an empty user, declared
//!   expiry). Entra is Services-only; NTLM and Kerberos are out of scope.
//! - **Always refused**: global PATs (retired 2027-01-27 [AD26]; the PAT
//!   page still also says 2026-12-01 [AD38], a recorded conflict that is
//!   moot since both dates refuse it) and Azure DevOps OAuth (deprecated,
//!   removal "in 2026" [AD28], [AD29]).
//!
//! Access tokens live in memory only, are refreshed from the returned
//! `expires_in` (never parsed from the token, never hard-coded [AD30]),
//! and never reach `Debug` or an error message.

use crate::cred::{CredKind, Secret, SecretRef};
use crate::error::{BucketId, HostError};
use crate::http::{HeaderValue, Method, Request, Response};
use crate::model::{IdentityId, UnixMillis};

use super::AdoFlavor;
use super::wire::{self, WToken, WTokenError};

/// The Azure DevOps resource id (the same resource as
/// `https://app.vssps.visualstudio.com`) [AD18], [AD40].
pub const ADO_RESOURCE: &str = "499b84ac-1321-427f-aa17-267ca6975798";
/// The client-credentials scope for that resource.
pub const ADO_SCOPE: &str = "499b84ac-1321-427f-aa17-267ca6975798/.default";
/// The federated client-assertion type.
pub const JWT_BEARER: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
/// The bucket token-endpoint throttles are recorded on.
pub const TOKEN_BUCKET: &str = "entra";
/// Longest token lifetime believed from an answer (untrusted input).
const MAX_LIFETIME_S: u64 = 24 * 3600;

/// One configured credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoCred {
    /// An organization-scoped PAT (Services) or a PAT (Server).
    Pat { secret: SecretRef },
    /// Entra service principal, client secret.
    EntraSecret {
        client_id: String,
        secret: SecretRef,
    },
    /// Entra service principal, workload-identity federation: the handle
    /// names a file (or env var) holding the external JWT; it is read again
    /// on every token request, since the platform rotates it.
    EntraFederated {
        client_id: String,
        assertion: SecretRef,
    },
    /// Entra managed identity (IMDS). `client_id` selects a user-assigned
    /// identity.
    EntraManagedIdentity { client_id: Option<String> },
    /// Entra service principal, certificate (refused until A-M8).
    EntraCertificate { client_id: String, key: SecretRef },
}

impl AdoCred {
    pub fn form(&self) -> &'static str {
        match self {
            Self::Pat { .. } => "pat",
            Self::EntraSecret { .. } => "entra_sp_secret",
            Self::EntraFederated { .. } => "entra_sp_federated",
            Self::EntraManagedIdentity { .. } => "entra_managed_identity",
            Self::EntraCertificate { .. } => "entra_sp_cert",
        }
    }

    pub fn is_entra(&self) -> bool {
        !matches!(self, Self::Pat { .. })
    }

    /// The handle a credential record must carry for this credential.
    pub fn secret_ref(&self) -> Option<&SecretRef> {
        match self {
            Self::Pat { secret } | Self::EntraSecret { secret, .. } => Some(secret),
            Self::EntraFederated { assertion, .. } => Some(assertion),
            Self::EntraCertificate { key, .. } => Some(key),
            Self::EntraManagedIdentity { .. } => None,
        }
    }

    fn client_id(&self) -> Option<&str> {
        match self {
            Self::EntraSecret { client_id, .. }
            | Self::EntraFederated { client_id, .. }
            | Self::EntraCertificate { client_id, .. } => Some(client_id),
            Self::EntraManagedIdentity { client_id } => client_id.as_deref(),
            Self::Pat { .. } => None,
        }
    }

    /// Why this credential cannot be used on `flavor`, if it cannot.
    pub fn refusal(&self, flavor: AdoFlavor) -> Option<String> {
        if let Some(c) = self.client_id()
            && wire::guid(c).is_none()
        {
            return Some("Entra client_id must be a GUID".into());
        }
        match (flavor, self) {
            (AdoFlavor::Server, c) if c.is_entra() => Some(
                "Entra credentials are Services-only [AD18], [AD30]; Azure DevOps Server takes a PAT"
                    .into(),
            ),
            (_, Self::EntraCertificate { .. }) => Some(
                "the Entra certificate form needs a JWT client-assertion signer that the workspace does not ship yet (design §20.13 A-M8); use workload-identity federation or a client secret".into(),
            ),
            _ => None,
        }
    }

    /// A warning that does not refuse the credential.
    pub fn warning(&self, flavor: AdoFlavor) -> Option<&'static str> {
        match (flavor, self) {
            (AdoFlavor::Services, Self::Pat { .. }) => Some(
                "an organization-scoped PAT is accepted but warned: prefer a managed identity or a service principal (design §20.2)",
            ),
            (_, Self::EntraSecret { .. }) => Some(
                "client-secret service principal: prefer a certificate or workload-identity federation [AD18]",
            ),
            _ => None,
        }
    }
}

/// Why a declared credential kind is refused on `flavor` for `cred`, if
/// it is (design §20.2). The record's kind must name the configured form.
pub fn kind_refusal(kind: CredKind, flavor: AdoFlavor, cred: &AdoCred) -> Option<String> {
    let r = |s: &str| Some(s.to_string());
    match kind {
        CredKind::GlobalPat => r(
            "global PATs stop working on 2027-01-27 [AD26] and cannot be probed for scope; use an organization-scoped PAT or Entra",
        ),
        CredKind::OAuth => r(
            "Azure DevOps OAuth is deprecated and scheduled for removal in 2026 [AD28], [AD29]; use Entra",
        ),
        CredKind::Ntlm => r(
            "NTLM and Kerberos are out of scope in v1 (design §20.2): no documented REST integration, and they widen the hardened git surface",
        ),
        CredKind::Pat if flavor == AdoFlavor::Services => r(
            "declare kind scoped_pat: a PAT cannot be probed for global vs organization scope, so the scope must be declared",
        ),
        CredKind::Pat | CredKind::ScopedPat => (!matches!(cred, AdoCred::Pat { .. }))
            .then(|| "record kind is a PAT but the configured credential is not".to_string()),
        CredKind::EntraServicePrincipal => (!cred.is_entra())
            .then(|| "record kind is Entra but the configured credential is a PAT".to_string()),
        other => Some(format!("{other:?} is not accepted on Azure DevOps")),
    }
}

/// `Authorization` for a PAT: Basic with an empty user [AD38].
pub fn pat_header(pat: &Secret) -> Secret {
    Secret::from_owned(format!(
        "Basic {}",
        crate::hosts::bbdc::wire::base64(format!(":{}", pat.expose()).as_bytes())
    ))
}

/// `Authorization` for an Entra access token.
pub fn bearer_header(token: &Secret) -> Secret {
    Secret::from_owned(format!("Bearer {}", token.expose()))
}

fn form_value(v: &str) -> String {
    wire::encode_segment(v)
}

/// The client-credentials request to
/// `login.microsoftonline.com/{tenant}/oauth2/v2.0/token` [AD18].
pub fn entra_request(iid: &IdentityId, tenant: &str, cred: &AdoCred) -> Result<Request, HostError> {
    let fail = |d: &str| HostError::CredentialFailure {
        identity: iid.clone(),
        detail: d.to_string(),
    };
    if !wire::valid_tenant(tenant) {
        return Err(fail("Entra tenant is not a GUID or a domain name"));
    }
    let (client_id, auth) = match cred {
        AdoCred::EntraSecret { client_id, secret } => {
            let s = secret.resolve().map_err(|e| fail(&e.to_string()))?;
            if s.expose().is_empty() {
                return Err(fail("client secret is empty"));
            }
            (
                client_id,
                format!("client_secret={}", form_value(s.expose())),
            )
        }
        AdoCred::EntraFederated {
            client_id,
            assertion,
        } => {
            let a = assertion.resolve().map_err(|e| fail(&e.to_string()))?;
            if !wire::valid_bearer(a.expose()) {
                return Err(fail("federated assertion is empty or not a JWT"));
            }
            (
                client_id,
                format!(
                    "client_assertion_type={}&client_assertion={}",
                    form_value(JWT_BEARER),
                    form_value(a.expose())
                ),
            )
        }
        _ => return Err(fail("not a client-credentials form")),
    };
    let body = format!(
        "client_id={}&scope={}&grant_type=client_credentials&{auth}",
        form_value(client_id),
        form_value(ADO_SCOPE)
    );
    Ok(Request {
        method: Method::Post,
        path_and_query: format!("/{tenant}/oauth2/v2.0/token"),
        headers: vec![
            (
                "Content-Type".into(),
                HeaderValue::plain("application/x-www-form-urlencoded"),
            ),
            ("Accept".into(), HeaderValue::plain("application/json")),
        ],
        body: Some(body.into_bytes()),
    })
}

/// The managed-identity request to the instance metadata endpoint.
pub fn imds_request(client_id: Option<&str>) -> Request {
    let mut q =
        format!("/metadata/identity/oauth2/token?api-version=2018-02-01&resource={ADO_RESOURCE}");
    if let Some(c) = client_id {
        q.push_str("&client_id=");
        q.push_str(&form_value(c));
    }
    let mut r = Request::get(q);
    r.headers
        .push(("Metadata".into(), HeaderValue::plain("true")));
    r
}

/// Read a token answer: the token and its lifetime in seconds. A failed
/// answer is classified here (design §20.10): 4xx means the credential was
/// rejected (with the OAuth `error` code only, never the description),
/// 429 throttles the token bucket, 5xx and timeouts are transient.
pub fn parse_token(iid: &IdentityId, resp: &Response) -> Result<(Secret, u64), HostError> {
    let fail = |d: String| HostError::CredentialFailure {
        identity: iid.clone(),
        detail: d,
    };
    match resp.status {
        200 => {}
        429 => {
            return Err(HostError::Throttled {
                retry_after: resp
                    .header("retry-after")
                    .and_then(crate::cost::parse_retry_after),
                bucket: BucketId(TOKEN_BUCKET.into()),
            });
        }
        0 | 408 | 500..=599 => {
            return Err(HostError::Transient {
                detail: format!("token endpoint: status {}", resp.status),
            });
        }
        400..=499 => {
            let code = serde_json::from_slice::<WTokenError>(&resp.body)
                .ok()
                .and_then(|e| e.error)
                .filter(|c| c.len() <= 64 && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
                .unwrap_or_else(|| "unknown".into());
            return Err(fail(format!(
                "token endpoint refused the credential ({}, {code})",
                resp.status
            )));
        }
        s => {
            return Err(HostError::Protocol {
                detail: format!("token endpoint: unexpected status {s}"),
            });
        }
    }
    let t: WToken = serde_json::from_slice(&resp.body).map_err(|_| HostError::Protocol {
        detail: "token endpoint: bad JSON".into(),
    })?;
    if !t
        .token_type
        .as_deref()
        .is_none_or(|ty| ty.eq_ignore_ascii_case("bearer"))
    {
        return Err(HostError::Protocol {
            detail: "token endpoint: not a bearer token".into(),
        });
    }
    if !wire::valid_bearer(&t.access_token) {
        return Err(HostError::Protocol {
            detail: "token endpoint: malformed access token".into(),
        });
    }
    let secs = t
        .expires_in_secs()
        .filter(|s| *s > 0)
        .ok_or_else(|| HostError::Protocol {
            detail: "token endpoint: missing or zero expires_in".into(),
        })?
        .min(MAX_LIFETIME_S);
    Ok((Secret::from_owned(t.access_token), secs))
}

/// A cached access token and when to fetch the next one (monotonic ms).
#[derive(Debug, Clone)]
pub struct CachedToken {
    pub token: Secret,
    pub refresh_at_ms: u64,
}

impl CachedToken {
    /// Refresh at `min(5 min, lifetime / 2)` before the token expires.
    pub fn new(token: Secret, lifetime_s: u64, now_ms: u64) -> Self {
        let life = lifetime_s.saturating_mul(1000);
        let margin = (life / 2).min(300_000);
        Self {
            token,
            refresh_at_ms: now_ms.saturating_add(life - margin),
        }
    }
    pub fn fresh(&self, now_ms: u64) -> bool {
        now_ms < self.refresh_at_ms
    }
}

/// A PAT must have a declared expiry: none can be read without a
/// user-delegated Entra token [AD38]. Returns the rejection, if any, and
/// the expiry warning.
pub fn pat_expiry(
    declared: Option<UnixMillis>,
    now: UnixMillis,
) -> (Option<String>, Option<String>) {
    match declared {
        None => (
            Some(
                "declare the PAT's expires_at: Azure DevOps cannot report it to a PAT [AD38]"
                    .into(),
            ),
            None,
        ),
        Some(e) => match crate::cred::expiry_warning(Some(e), now) {
            Some("expired") => (Some("PAT expired".into()), None),
            Some(w) => (None, Some(format!("PAT {w}"))),
            None => (None, None),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iid() -> IdentityId {
        IdentityId("sync".into())
    }

    #[test]
    fn pat_header_is_basic_with_empty_user() {
        let h = pat_header(&Secret::for_test("abc"));
        // base64(":abc")
        assert_eq!(h.expose(), "Basic OmFiYw==");
        assert!(!format!("{h:?}").contains("abc"));
    }

    #[test]
    fn refusals() {
        let pat = AdoCred::Pat {
            secret: SecretRef::Env("X".into()),
        };
        let mi = AdoCred::EntraManagedIdentity { client_id: None };
        let cert = AdoCred::EntraCertificate {
            client_id: "00000000-0000-0000-0000-000000000001".into(),
            key: SecretRef::Env("K".into()),
        };
        assert!(mi.refusal(AdoFlavor::Server).is_some());
        assert!(mi.refusal(AdoFlavor::Services).is_none());
        assert!(cert.refusal(AdoFlavor::Services).unwrap().contains("A-M8"));
        let bad_client = AdoCred::EntraManagedIdentity {
            client_id: Some("x".into()),
        };
        assert!(bad_client.refusal(AdoFlavor::Services).is_some());
        assert!(pat.refusal(AdoFlavor::Server).is_none());
        let s = AdoFlavor::Services;
        assert!(
            kind_refusal(CredKind::GlobalPat, s, &pat)
                .unwrap()
                .contains("2027-01-27")
        );
        assert!(
            kind_refusal(CredKind::OAuth, s, &mi)
                .unwrap()
                .contains("2026")
        );
        assert!(kind_refusal(CredKind::Ntlm, AdoFlavor::Server, &pat).is_some());
        assert!(
            kind_refusal(CredKind::Pat, s, &pat)
                .unwrap()
                .contains("scoped_pat")
        );
        assert!(kind_refusal(CredKind::ScopedPat, s, &pat).is_none());
        assert!(kind_refusal(CredKind::Pat, AdoFlavor::Server, &pat).is_none());
        assert!(kind_refusal(CredKind::EntraServicePrincipal, s, &mi).is_none());
        assert!(kind_refusal(CredKind::EntraServicePrincipal, s, &pat).is_some());
        assert!(kind_refusal(CredKind::ScopedPat, s, &mi).is_some());
        assert!(kind_refusal(CredKind::HttpAccessToken, s, &pat).is_some());
    }

    #[test]
    fn token_answers() {
        let ok = |b: &str| Response {
            status: 200,
            headers: vec![],
            body: b.as_bytes().to_vec(),
        };
        let (t, s) = parse_token(
            &iid(),
            &ok(r#"{"token_type":"Bearer","expires_in":3599,"access_token":"eyJ.a.b"}"#),
        )
        .unwrap();
        assert_eq!((t.expose(), s), ("eyJ.a.b", 3599));
        // IMDS: string expires_in.
        let (_, s) = parse_token(
            &iid(),
            &ok(r#"{"token_type":"Bearer","expires_in":"86399","access_token":"x"}"#),
        )
        .unwrap();
        assert_eq!(s, 86399);
        // Huge lifetimes are capped; header injection is refused.
        let (_, s) =
            parse_token(&iid(), &ok(r#"{"expires_in":99999999,"access_token":"x"}"#)).unwrap();
        assert_eq!(s, MAX_LIFETIME_S);
        assert!(parse_token(&iid(), &ok(r#"{"expires_in":1,"access_token":"a\r\nb"}"#)).is_err());
        assert!(parse_token(&iid(), &ok(r#"{"expires_in":0,"access_token":"a"}"#)).is_err());
        assert!(
            parse_token(
                &iid(),
                &ok(r#"{"token_type":"mac","expires_in":5,"access_token":"a"}"#)
            )
            .is_err()
        );
        let refused = Response {
            status: 401,
            headers: vec![],
            body: br#"{"error":"invalid_client","error_description":"secret s3cr3t"}"#.to_vec(),
        };
        let e = parse_token(&iid(), &refused).unwrap_err();
        assert!(
            matches!(&e, HostError::CredentialFailure { detail, .. } if detail.contains("invalid_client") && !detail.contains("s3cr3t"))
        );
        let busy = Response {
            status: 503,
            headers: vec![],
            body: vec![],
        };
        assert!(matches!(
            parse_token(&iid(), &busy),
            Err(HostError::Transient { .. })
        ));
    }

    #[test]
    fn token_refresh_margin() {
        let c = CachedToken::new(Secret::for_test("t"), 3600, 1_000);
        assert!(c.fresh(1_000 + 3_300_000 - 1));
        assert!(!c.fresh(1_000 + 3_300_000));
        let short = CachedToken::new(Secret::for_test("t"), 10, 0);
        assert!(short.fresh(4_999) && !short.fresh(5_000));
    }

    #[test]
    fn requests_never_carry_secrets_in_the_url() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s");
        std::fs::write(&p, "s3cr3t&x=y\n").unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let cred = AdoCred::EntraSecret {
            client_id: "00000000-0000-0000-0000-000000000002".into(),
            secret: SecretRef::File(p),
        };
        let r = entra_request(&iid(), "contoso.example.test", &cred).unwrap();
        assert_eq!(r.path_and_query, "/contoso.example.test/oauth2/v2.0/token");
        let body = String::from_utf8(r.body.unwrap()).unwrap();
        assert!(body.contains("client_secret=s3cr3t%26x%3Dy"));
        assert!(body.contains("grant_type=client_credentials"));
        assert!(entra_request(&iid(), "../evil", &cred).is_err());
        let m = imds_request(None);
        assert!(m.path_and_query.contains(ADO_RESOURCE));
        assert_eq!(m.header("Metadata").unwrap().expose(), "true");
    }

    #[test]
    fn pat_expiry_must_be_declared() {
        let now = UnixMillis(1_000_000_000_000);
        assert!(pat_expiry(None, now).0.is_some());
        assert!(pat_expiry(Some(UnixMillis(now.0 - 1)), now).0.is_some());
        let (r, w) = pat_expiry(Some(UnixMillis(now.0 + 86_400_000 * 3)), now);
        assert!(r.is_none() && w.unwrap().contains("7 days"));
    }
}

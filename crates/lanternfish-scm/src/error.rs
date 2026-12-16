//! Host error taxonomy and per-host classification (design §3.1, §3.2).
//!
//! This replaces strategy P7's "on 401/403/410, revoke immediately". The
//! classifier is pure: an adapter reduces a response to an [`Observation`]
//! (status, a few parsed body facts, the request context) and the table for
//! its [`HostKind`] decides the class. Two properties hold for every host
//! and are tested exhaustively over status codes:
//! - classification alone never yields `ResourceGone { confirmed: true }`;
//!   confirmation needs a direct re-check and a complete listing (§3.1);
//! - an unrecognised status never yields a revocation or a gone resource;
//!   it is `Transient` (5xx-like) or `Protocol`.

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::caps::HostKind;
use crate::model::{HostAccount, IdentityId, RepoKey};

/// The resource a request was about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceRef {
    Repo {
        repo: RepoKey,
    },
    Group {
        host: crate::model::HostId,
        group: String,
    },
    Account {
        account: HostAccount,
    },
    Subscription {
        host: crate::model::HostId,
        id: String,
    },
}

/// A named rate-limit bucket (see [`crate::cost`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BucketId(pub String);

impl fmt::Display for BucketId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The taxonomy (design §3.1).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostError {
    /// The sync identity or a user's delegated credential was rejected.
    #[error("credential failure for {identity:?}: {detail}")]
    CredentialFailure {
        identity: IdentityId,
        detail: String,
    },
    /// A user-scoped probe says this principal may not see this resource.
    #[error("principal {principal:?} may not read {resource:?}")]
    PrincipalRevoked {
        principal: HostAccount,
        resource: ResourceRef,
    },
    /// A known resource is not there (deleted, hidden, not visible to us).
    #[error("resource gone (confirmed={confirmed}): {resource:?}")]
    ResourceGone {
        resource: ResourceRef,
        confirmed: bool,
    },
    /// The endpoint or auth scheme has been retired by the vendor.
    #[error("platform retired {endpoint} ({code:?})")]
    PlatformRetired {
        endpoint: String,
        code: Option<String>,
    },
    /// 429, or a delayed 200 with Retry-After (ADO).
    #[error("throttled on {bucket} (retry after {retry_after:?})")]
    Throttled {
        retry_after: Option<Duration>,
        bucket: BucketId,
    },
    /// 5xx, timeouts, connection errors.
    #[error("transient: {detail}")]
    Transient { detail: String },
    /// The response did not parse or violated a cap. Untrusted input.
    #[error("protocol: {detail}")]
    Protocol { detail: String },
    /// (Design §3.1 amendment, §18.2.) The sync identity cannot read this
    /// resource's ACL (BBDC 401/403 on a permission endpoint). The resource
    /// is not gone and no principal was revoked: it becomes `unsynced`,
    /// denied to every principal, and is never committed as an empty
    /// snapshot (that would read as "nobody has access", confirmed).
    #[error("permissions unreadable: {resource:?}")]
    PermsUnreadable { resource: ResourceRef },
    /// (TM-G8, security-gaps §3.3.) git's fetch-time object checks refused
    /// the host's pack: nothing moved, the previous tips keep serving. A
    /// content fault, not a transport one: never retried at once and never
    /// a throttle. `msg_id` and `object` come from git's own stderr and are
    /// validated (`fsck::classify`).
    #[error("object check failed: {msg_id} in object {object}")]
    ObjectCheck { msg_id: String, object: String },
}

/// The coarse class, for tables, metrics and the guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    CredentialFailure,
    PrincipalRevoked,
    ResourceGoneUnconfirmed,
    ResourceGoneConfirmed,
    PlatformRetired,
    Throttled,
    Transient,
    Protocol,
    PermsUnreadable,
    ObjectCheck,
}

impl HostError {
    pub fn class(&self) -> ErrorClass {
        match self {
            Self::CredentialFailure { .. } => ErrorClass::CredentialFailure,
            Self::PrincipalRevoked { .. } => ErrorClass::PrincipalRevoked,
            Self::ResourceGone {
                confirmed: false, ..
            } => ErrorClass::ResourceGoneUnconfirmed,
            Self::ResourceGone {
                confirmed: true, ..
            } => ErrorClass::ResourceGoneConfirmed,
            Self::PlatformRetired { .. } => ErrorClass::PlatformRetired,
            Self::Throttled { .. } => ErrorClass::Throttled,
            Self::Transient { .. } => ErrorClass::Transient,
            Self::Protocol { .. } => ErrorClass::Protocol,
            Self::PermsUnreadable { .. } => ErrorClass::PermsUnreadable,
            Self::ObjectCheck { .. } => ErrorClass::ObjectCheck,
        }
    }
}

/// The access and destructive effect of each class (design §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassEffect {
    /// Suspend the (principal, unit) grant at once (fail closed).
    pub suspend_grant: bool,
    /// Suspend the repo for every principal at once (fail closed).
    pub suspend_repo: bool,
    /// May lead to a destructive follow-up, only after guard confirmation.
    pub destructive_after_guard: bool,
    /// Keep the last committed state and let it age (S4).
    pub ages: bool,
    /// Always alert (operator action needed).
    pub always_alert: bool,
    /// Mark the repo `unsynced` at once (`set_repo_state`), so it is
    /// denied to every principal and its permissions go `pending`.
    pub unsync_repo: bool,
}

impl ErrorClass {
    pub fn effect(self) -> ClassEffect {
        let base = ClassEffect {
            suspend_grant: false,
            suspend_repo: false,
            destructive_after_guard: false,
            ages: false,
            always_alert: false,
            unsync_repo: false,
        };
        match self {
            Self::CredentialFailure => ClassEffect {
                ages: true,
                always_alert: true,
                ..base
            },
            Self::PrincipalRevoked => ClassEffect {
                suspend_grant: true,
                destructive_after_guard: true,
                ..base
            },
            Self::ResourceGoneUnconfirmed => ClassEffect {
                suspend_repo: true,
                ..base
            },
            Self::ResourceGoneConfirmed => ClassEffect {
                suspend_repo: true,
                destructive_after_guard: true,
                ..base
            },
            Self::PlatformRetired => ClassEffect {
                ages: true,
                always_alert: true,
                ..base
            },
            Self::Throttled | Self::Transient => ClassEffect { ages: true, ..base },
            Self::Protocol => ClassEffect {
                ages: true,
                always_alert: true,
                ..base
            },
            // Keep serving the last good tips and alert; the reconciler
            // records and discloses it (security-gaps §3.3).
            Self::ObjectCheck => ClassEffect {
                ages: true,
                always_alert: true,
                ..base
            },
            // Counts as a deny transition in the guard (design §3.2).
            Self::PermsUnreadable => ClassEffect {
                always_alert: true,
                unsync_repo: true,
                ..base
            },
        }
    }
}

/// What a request was for. The same status means different things
/// depending on whose credential asked about what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestContext {
    /// An identity-wide call with the sync identity (listing, whoami).
    SyncIdentity { identity: IdentityId },
    /// A call about one resource made with the sync identity.
    Resource {
        identity: IdentityId,
        resource: ResourceRef,
    },
    /// A user-scoped probe: impersonation, a delegated token, or Gerrit
    /// `check.access` for `principal` on `resource`.
    UserProbe {
        identity: IdentityId,
        principal: HostAccount,
        resource: ResourceRef,
    },
    /// A git transport operation.
    Git {
        identity: IdentityId,
        resource: ResourceRef,
    },
    /// (Design §19.2.) The sync identity probing its own access to one
    /// resource (Gerrit `check.access` for the sync account). Any answer
    /// other than "allowed" means we cannot see what we would index, so the
    /// resource is `PermsUnreadable` (`unsynced`), never "absent → public"
    /// and never a principal revocation.
    SelfCheck {
        identity: IdentityId,
        resource: ResourceRef,
    },
}

impl RequestContext {
    fn identity(&self) -> &IdentityId {
        match self {
            Self::SyncIdentity { identity }
            | Self::Resource { identity, .. }
            | Self::UserProbe { identity, .. }
            | Self::Git { identity, .. }
            | Self::SelfCheck { identity, .. } => identity,
        }
    }
    fn resource(&self) -> Option<&ResourceRef> {
        match self {
            Self::SyncIdentity { .. } => None,
            Self::Resource { resource, .. }
            | Self::UserProbe { resource, .. }
            | Self::Git { resource, .. }
            | Self::SelfCheck { resource, .. } => Some(resource),
        }
    }
}

/// Scope of the token used, where the adapter knows it (Gitea ≥ 28).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TokenScope {
    Full,
    Narrow,
    #[default]
    Unknown,
}

/// A response reduced to the facts the classifier needs. Adapters fill it
/// from untrusted bytes with bounded parsing; the classifier never sees
/// the raw body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// HTTP status, or 0 for a connection-level failure (timeout, reset).
    pub status: u16,
    pub context: RequestContext,
    pub retry_after: Option<Duration>,
    pub bucket: BucketId,
    /// A status embedded in a 200 body (Gerrit `check.access` `{status:403}`).
    pub body_status: Option<u16>,
    /// A vendor retirement code in the body (BBC `CHANGE-####`).
    pub retirement_code: Option<String>,
    /// The request fell in a configured vendor brownout window.
    pub in_brownout: bool,
    /// GitLab Sudo `404 User … Not Found`: the impersonated account is gone.
    pub sudo_user_not_found: bool,
    /// The body says `error = insufficient_scope` (GitLab, an OAuth-style
    /// 403 for a token missing a scope [GLX4]): a fact about our token.
    pub insufficient_scope: bool,
    /// Gitea "not a member" style answer to an org/role probe.
    pub non_member_answer: bool,
    pub token_scope: TokenScope,
    /// The body failed to parse, exceeded a cap, or held impossible values.
    pub body_invalid: bool,
    /// The request read a resource's ACL (BBDC `/permissions/...`).
    pub perm_endpoint: bool,
    /// The request authenticated with HTTP basic auth (BBDC 10.x disables
    /// it for REST by default [BD5]).
    pub basic_auth: bool,
    /// (GitHub, `scm-github.md` §10.) The response carries a rate-limit
    /// marker: a 429, a 403 with `retry-after`, `x-ratelimit-remaining: 0`,
    /// or "rate limit" in its bounded error message (F53). Only read for
    /// 403 and 429: a 200 with `remaining: 0` is still a usable answer.
    pub rate_limited: bool,
    pub endpoint: String,
}

impl Observation {
    /// A minimal observation; adapters set the extra facts they have.
    pub fn new(status: u16, context: RequestContext, endpoint: impl Into<String>) -> Self {
        Self {
            status,
            context,
            retry_after: None,
            bucket: BucketId("default".into()),
            body_status: None,
            retirement_code: None,
            in_brownout: false,
            sudo_user_not_found: false,
            insufficient_scope: false,
            non_member_answer: false,
            token_scope: TokenScope::Unknown,
            body_invalid: false,
            perm_endpoint: false,
            basic_auth: false,
            rate_limited: false,
            endpoint: endpoint.into(),
        }
    }
}

/// Result of classifying one response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Classified {
    /// Success; the body may be used.
    Ok,
    /// Success, but the host asked us to slow down (ADO delayed 200 with
    /// Retry-After): use the body and honour the delay (R§1.5).
    OkThrottled {
        retry_after: Duration,
        bucket: BucketId,
    },
    Err(HostError),
}

/// Classify one observation for a host kind (design §3.1 table).
pub fn classify(kind: HostKind, o: &Observation) -> Classified {
    // GitHub (`scm-github.md` §10), one block ahead of every other row so
    // the shared BBDC/BBC permission rule below never sees a GitHub
    // answer (R5). Order matters: a rate-limited 403 must never be read
    // as a deny, a gone resource or unreadable permissions (F53).
    if kind == HostKind::GitHub {
        if o.status == 429 || (o.rate_limited && o.status == 403) {
            return Classified::Err(HostError::Throttled {
                retry_after: o.retry_after,
                bucket: o.bucket.clone(),
            });
        }
        // An unsupported API version answers 410 (or 400 for one that
        // does not exist, which the adapter marks with
        // `retirement_code`): never a gone resource (F2).
        if o.status == 410 || (o.status == 400 && o.retirement_code.is_some()) {
            return Classified::Err(HostError::PlatformRetired {
                endpoint: o.endpoint.clone(),
                code: Some(
                    o.retirement_code
                        .clone()
                        .unwrap_or_else(|| "api-version".into()),
                ),
            });
        }
        // 401 is a credential failure in every context, the collaborator
        // listing included (the adapter re-mints an App token once before
        // it gets here).
        if o.status == 401 {
            return Classified::Err(HostError::CredentialFailure {
                identity: o.context.identity().clone(),
                detail: "401 unauthorized".into(),
            });
        }
        // The repo was just read; only its ACL is refused (403), or hidden
        // from this token (404, F7).
        if o.perm_endpoint
            && matches!(o.status, 403 | 404)
            && let RequestContext::Resource { resource, .. } = &o.context
        {
            return Classified::Err(HostError::PermsUnreadable {
                resource: resource.clone(),
            });
        }
        // 451 on one repository: we cannot read it, so nobody may (S3).
        if o.status == 451
            && let RequestContext::Resource { resource, .. } | RequestContext::Git { resource, .. } =
                &o.context
        {
            return Classified::Err(HostError::ResourceGone {
                resource: resource.clone(),
                confirmed: false,
            });
        }
    }
    // Vendor retirement first: BBC CHANGE-#### bodies and brownouts make
    // 404/410 (and git 410) mean "endpoint gone", never "resource gone".
    if kind == HostKind::Bbc
        && (o.retirement_code.is_some()
            || (o.in_brownout && matches!(o.status, 401 | 403 | 404 | 410)))
    {
        return Classified::Err(HostError::PlatformRetired {
            endpoint: o.endpoint.clone(),
            code: o.retirement_code.clone(),
        });
    }
    // BBC 410 on git or on any REST call (the swagger's 410 on
    // `/repositories/{w}` is "workspace marked spam"): never a mass "gone"
    // (design §21.8).
    if kind == HostKind::Bbc && o.status == 410 {
        return Classified::Err(HostError::PlatformRetired {
            endpoint: o.endpoint.clone(),
            code: None,
        });
    }

    let cred = |detail: &str| {
        Classified::Err(HostError::CredentialFailure {
            identity: o.context.identity().clone(),
            detail: detail.to_string(),
        })
    };
    let protocol = |detail: String| Classified::Err(HostError::Protocol { detail });
    let gone = |r: &ResourceRef| {
        Classified::Err(HostError::ResourceGone {
            resource: r.clone(),
            confirmed: false,
        })
    };

    // GitLab (scm-gitlab.md GL§10): a 403 whose body says the token lacks a
    // scope says nothing about the resource or the principal, whatever the
    // context. Checked before the permission-endpoint rule below.
    if kind == HostKind::GitLab && o.insufficient_scope && o.status == 403 {
        return cred("403 insufficient_scope: the token lost a scope");
    }
    // GitLab (GL§10): the sync identity cannot read one project or its
    // members (403 only; a 401 stays a credential failure).
    if kind == HostKind::GitLab
        && o.perm_endpoint
        && o.status == 403
        && let RequestContext::Resource { resource, .. } = &o.context
    {
        return Classified::Err(HostError::PermsUnreadable {
            resource: resource.clone(),
        });
    }

    // BBDC (design §18.2, §18.7): the sync identity cannot read one
    // resource's ACL. Not a credential failure (that would let the old
    // grants age in place) and not a gone repo: `PermsUnreadable`.
    // BBC (§21.4, §21.8) follows the same rule.
    if matches!(kind, HostKind::Bbdc | HostKind::Bbc)
        && o.perm_endpoint
        && matches!(o.status, 401 | 403)
        && let RequestContext::Resource { resource, .. } = &o.context
    {
        return Classified::Err(HostError::PermsUnreadable {
            resource: resource.clone(),
        });
    }
    // BBC (R110, audit A5): a 404 on a workspace-scope permission call
    // (the sweep) is the perms account losing sight of the workspace, not
    // a gone repo: fail the workspace closed, as a 403 does. A 404 on one
    // repo's rows (a repo ref) stays a gone repo.
    if kind == HostKind::Bbc
        && o.perm_endpoint
        && o.status == 404
        && let RequestContext::Resource { resource, .. } = &o.context
        && let ResourceRef::Group { group, .. } = resource
        && group.starts_with("workspace:")
    {
        return Classified::Err(HostError::PermsUnreadable {
            resource: resource.clone(),
        });
    }
    if kind == HostKind::Bbdc && o.basic_auth && o.status == 401 {
        return cred(
            "401 under basic auth: Bitbucket 10.0 disables basic auth for REST by default [BD5]",
        );
    }

    match o.status {
        200..=299 => {
            if o.body_invalid {
                return protocol(format!("{}: invalid body", o.endpoint));
            }
            // Gerrit check.access answers 200 with an embedded status
            // [GR18] (design §19.6, §19.8). Under a user probe, 200 and 403
            // are normal outcomes (allowed / denied: the adapter reads the
            // body); 404 is an unknown account on that project, which is
            // never widened to the account (§16 N6). A missing or unknown
            // status is `Protocol`, never "allowed".
            if kind == HostKind::Gerrit
                && let RequestContext::UserProbe {
                    principal,
                    resource,
                    ..
                } = &o.context
            {
                match o.body_status {
                    Some(200) | Some(403) => {}
                    Some(404) => {
                        return Classified::Err(HostError::PrincipalRevoked {
                            principal: principal.clone(),
                            resource: resource.clone(),
                        });
                    }
                    None => {
                        return protocol(format!("{}: check.access without status", o.endpoint));
                    }
                    Some(s) => {
                        return protocol(format!("{}: unexpected embedded status {s}", o.endpoint));
                    }
                }
            }
            // The sync account's own check: anything but 200 means it
            // cannot read what it would index (§19.2).
            if let RequestContext::SelfCheck { resource, .. } = &o.context {
                match o.body_status {
                    Some(200) => {}
                    None if kind != HostKind::Gerrit => {}
                    _ => {
                        return Classified::Err(HostError::PermsUnreadable {
                            resource: resource.clone(),
                        });
                    }
                }
            }
            if let Some(d) = o.retry_after
                && matches!(kind, HostKind::AdoServices | HostKind::AdoServer)
            {
                return Classified::OkThrottled {
                    retry_after: d,
                    bucket: o.bucket.clone(),
                };
            }
            Classified::Ok
        }
        401 => cred("401 unauthorized"),
        403 | 404 => {
            // A self-check that is refused or not found: we cannot read the
            // resource's ACL, so nobody may see it (§19.2).
            if let RequestContext::SelfCheck { resource, .. } = &o.context {
                return Classified::Err(HostError::PermsUnreadable {
                    resource: resource.clone(),
                });
            }
            // Gerrit check.access answered HTTP 404 for a user probe: the
            // project is not visible to the sync account. That is a fact
            // about us, never a user deny (§19.6).
            if kind == HostKind::Gerrit
                && let RequestContext::UserProbe { resource, .. } = &o.context
            {
                return Classified::Err(HostError::PermsUnreadable {
                    resource: resource.clone(),
                });
            }
            // Gitea ≥ 28 with a narrow (or unknown) token answers
            // "non-member" for org roles: insufficient scope, not a revoke
            // [GT20].
            if matches!(kind, HostKind::Gitea | HostKind::Forgejo)
                && o.non_member_answer
                && o.token_scope != TokenScope::Full
            {
                return cred("token scope too narrow for membership probe");
            }
            match &o.context {
                RequestContext::SyncIdentity { .. } => {
                    if o.status == 403 {
                        cred("403 on identity-wide call (insufficient scope)")
                    } else {
                        protocol(format!("{}: 404 on identity-wide call", o.endpoint))
                    }
                }
                RequestContext::UserProbe {
                    principal,
                    resource,
                    ..
                } => {
                    // GitLab Sudo refused (not an administrator, or no
                    // `sudo` scope): a fact about our token, never a user
                    // deny (GL§10). The adapter decides with a self-Sudo
                    // whether the round stops or one account is skipped.
                    if kind == HostKind::GitLab && o.status == 403 {
                        return cred("403 on a Sudo request: sudo refused for the sync token");
                    }
                    if kind == HostKind::GitLab && o.status == 404 && !o.sudo_user_not_found {
                        // A listing under Sudo has no "not found" (GL§10).
                        return protocol(format!("{}: 404 under Sudo", o.endpoint));
                    }
                    if kind == HostKind::GitLab && o.sudo_user_not_found {
                        // The account itself is gone [GL17].
                        let account = ResourceRef::Account {
                            account: principal.clone(),
                        };
                        return Classified::Err(HostError::PrincipalRevoked {
                            principal: principal.clone(),
                            resource: account,
                        });
                    }
                    Classified::Err(HostError::PrincipalRevoked {
                        principal: principal.clone(),
                        resource: resource.clone(),
                    })
                }
                // Gerrit 404 = "not found or not visible" [GR28]; BBDC 404 on
                // a listed repo = OFFLINE; both unconfirmed. A 403 on one
                // resource with the sync identity also fails closed as
                // unconfirmed-gone: we cannot see it, so nobody may (S3).
                RequestContext::Resource { resource, .. }
                | RequestContext::Git { resource, .. }
                | RequestContext::SelfCheck { resource, .. } => gone(resource),
            }
        }
        410 => match o.context.resource() {
            Some(r) => gone(r),
            None => protocol(format!("{}: 410 on identity-wide call", o.endpoint)),
        },
        429 => Classified::Err(HostError::Throttled {
            retry_after: o.retry_after,
            bucket: o.bucket.clone(),
        }),
        0 | 408 | 500..=599 => Classified::Err(HostError::Transient {
            detail: format!("{}: status {}", o.endpoint, o.status),
        }),
        s => protocol(format!("{}: unexpected status {s}", o.endpoint)),
    }
}

/// Confirm an unconfirmed `ResourceGone` (design §3.1): only after a direct
/// re-check with the sync identity also failed as gone, and, where the
/// host lists, the repo is absent from a complete listing. Anything else
/// keeps it unconfirmed.
pub fn confirm_gone(
    err: HostError,
    recheck: &Classified,
    absent_from_complete_listing: Option<bool>,
) -> HostError {
    match err {
        HostError::ResourceGone {
            resource,
            confirmed: false,
        } => {
            let recheck_gone = matches!(recheck, Classified::Err(HostError::ResourceGone { .. }));
            let listing_ok = absent_from_complete_listing.unwrap_or(true);
            HostError::ResourceGone {
                resource,
                confirmed: recheck_gone && listing_ok,
            }
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HostId, HostRepoId};

    fn host() -> HostId {
        HostId::new("h").unwrap()
    }
    fn ident() -> IdentityId {
        IdentityId("sync".into())
    }
    fn repo() -> ResourceRef {
        ResourceRef::Repo {
            repo: RepoKey::new(host(), HostRepoId::new("42").unwrap()),
        }
    }
    fn acct() -> HostAccount {
        HostAccount {
            host: host(),
            account: "alice".into(),
        }
    }
    fn res_ctx() -> RequestContext {
        RequestContext::Resource {
            identity: ident(),
            resource: repo(),
        }
    }
    fn probe_ctx() -> RequestContext {
        RequestContext::UserProbe {
            identity: ident(),
            principal: acct(),
            resource: repo(),
        }
    }
    fn self_ctx() -> RequestContext {
        RequestContext::SelfCheck {
            identity: ident(),
            resource: repo(),
        }
    }
    fn class_of(c: &Classified) -> Option<ErrorClass> {
        match c {
            Classified::Err(e) => Some(e.class()),
            _ => None,
        }
    }

    /// Fixture table: the design §3.1 examples a generic mapping gets wrong.
    #[test]
    fn fixture_table() {
        use ErrorClass as C;
        struct Case {
            name: &'static str,
            kind: HostKind,
            obs: Observation,
            want: Option<ErrorClass>,
        }
        let mut cases = Vec::new();
        cases.push(Case {
            name: "gerrit 404 project",
            kind: HostKind::Gerrit,
            obs: Observation::new(404, res_ctx(), "/projects/p"),
            want: Some(C::ResourceGoneUnconfirmed),
        });
        // Design §19.8 rows.
        let mut o = Observation::new(200, probe_ctx(), "/projects/p/check.access");
        o.body_status = Some(403);
        cases.push(Case {
            name: "gerrit check.access 200/403 under a user probe is a deny outcome",
            kind: HostKind::Gerrit,
            obs: o.clone(),
            want: None,
        });
        o.body_status = Some(404);
        cases.push(Case {
            name: "gerrit check.access 200/404 under a user probe",
            kind: HostKind::Gerrit,
            obs: o.clone(),
            want: Some(C::PrincipalRevoked),
        });
        o.body_status = None;
        cases.push(Case {
            name: "gerrit check.access without status",
            kind: HostKind::Gerrit,
            obs: o.clone(),
            want: Some(C::Protocol),
        });
        o.body_status = Some(500);
        cases.push(Case {
            name: "gerrit check.access odd status",
            kind: HostKind::Gerrit,
            obs: o,
            want: Some(C::Protocol),
        });
        cases.push(Case {
            name: "gerrit check.access HTTP 404 is ours, not the user's",
            kind: HostKind::Gerrit,
            obs: Observation::new(404, probe_ctx(), "/projects/p/check.access"),
            want: Some(C::PermsUnreadable),
        });
        for body in [Some(403), Some(404), None] {
            let mut o = Observation::new(200, self_ctx(), "/projects/p/check.access");
            o.body_status = body;
            cases.push(Case {
                name: "gerrit self-check refused",
                kind: HostKind::Gerrit,
                obs: o,
                want: Some(C::PermsUnreadable),
            });
        }
        let mut o = Observation::new(200, self_ctx(), "/projects/p/check.access");
        o.body_status = Some(200);
        cases.push(Case {
            name: "gerrit self-check allowed",
            kind: HostKind::Gerrit,
            obs: o,
            want: None,
        });
        for status in [403, 404] {
            cases.push(Case {
                name: "gerrit self-check HTTP refusal",
                kind: HostKind::Gerrit,
                obs: Observation::new(status, self_ctx(), "/projects/p/check.access"),
                want: Some(C::PermsUnreadable),
            });
        }
        for status in [409, 412, 422] {
            cases.push(Case {
                name: "gerrit 409/412/422",
                kind: HostKind::Gerrit,
                obs: Observation::new(status, res_ctx(), "/projects/p"),
                want: Some(C::Protocol),
            });
        }
        let mut o = Observation::new(404, probe_ctx(), "/projects?sudo=alice");
        o.sudo_user_not_found = true;
        cases.push(Case {
            name: "gitlab sudo user not found",
            kind: HostKind::GitLab,
            obs: o,
            want: Some(C::PrincipalRevoked),
        });
        cases.push(Case {
            name: "gitlab 401 sync token",
            kind: HostKind::GitLab,
            obs: Observation::new(
                401,
                RequestContext::SyncIdentity { identity: ident() },
                "/projects",
            ),
            want: Some(C::CredentialFailure),
        });
        // scm-gitlab.md GL§10 rows.
        cases.push(Case {
            name: "gitlab sudo 403 is our token, never a user deny",
            kind: HostKind::GitLab,
            obs: Observation::new(403, probe_ctx(), "/api/v4/projects"),
            want: Some(C::CredentialFailure),
        });
        cases.push(Case {
            name: "gitlab 404 under sudo without the user-not-found body",
            kind: HostKind::GitLab,
            obs: Observation::new(404, probe_ctx(), "/api/v4/projects"),
            want: Some(C::Protocol),
        });
        for ctx in [
            RequestContext::SyncIdentity { identity: ident() },
            res_ctx(),
            probe_ctx(),
        ] {
            let mut o = Observation::new(403, ctx, "/api/v4/projects/42/members/all");
            o.insufficient_scope = true;
            o.perm_endpoint = true;
            cases.push(Case {
                name: "gitlab insufficient_scope in any context",
                kind: HostKind::GitLab,
                obs: o,
                want: Some(C::CredentialFailure),
            });
        }
        let mut o = Observation::new(403, res_ctx(), "/api/v4/projects/42/members/all");
        o.perm_endpoint = true;
        cases.push(Case {
            name: "gitlab members/all 403",
            kind: HostKind::GitLab,
            obs: o.clone(),
            want: Some(C::PermsUnreadable),
        });
        o.status = 401;
        cases.push(Case {
            name: "gitlab members/all 401 stays a credential failure",
            kind: HostKind::GitLab,
            obs: o.clone(),
            want: Some(C::CredentialFailure),
        });
        o.status = 404;
        cases.push(Case {
            name: "gitlab project 404 unconfirmed gone",
            kind: HostKind::GitLab,
            obs: o,
            want: Some(C::ResourceGoneUnconfirmed),
        });
        cases.push(Case {
            name: "gitlab 403 on one project without the perm flag",
            kind: HostKind::GitLab,
            obs: Observation::new(403, res_ctx(), "/api/v4/projects/42"),
            want: Some(C::ResourceGoneUnconfirmed),
        });
        let mut o = Observation::new(403, probe_ctx(), "/api/v4/projects");
        o.insufficient_scope = true;
        cases.push(Case {
            name: "insufficient_scope flag means nothing off gitlab",
            kind: HostKind::Gitea,
            obs: o,
            want: Some(C::PrincipalRevoked),
        });
        let mut o = Observation::new(410, res_ctx(), "/2.0/repositories/w");
        o.retirement_code = Some("CHANGE-2770".into());
        cases.push(Case {
            name: "bbc 410 CHANGE",
            kind: HostKind::Bbc,
            obs: o,
            want: Some(C::PlatformRetired),
        });
        let mut o = Observation::new(404, res_ctx(), "/2.0/repositories/w/r");
        o.in_brownout = true;
        cases.push(Case {
            name: "bbc brownout 404",
            kind: HostKind::Bbc,
            obs: o,
            want: Some(C::PlatformRetired),
        });
        cases.push(Case {
            name: "bbc git 410",
            kind: HostKind::Bbc,
            obs: Observation::new(
                410,
                RequestContext::Git {
                    identity: ident(),
                    resource: repo(),
                },
                "git-upload-pack",
            ),
            want: Some(C::PlatformRetired),
        });
        // Design §21.8 rows.
        for ctx in [
            RequestContext::SyncIdentity { identity: ident() },
            res_ctx(),
        ] {
            cases.push(Case {
                name: "bbc 410 listing or repo (spam-marked workspace)",
                kind: HostKind::Bbc,
                obs: Observation::new(410, ctx, "/2.0/repositories/{w}"),
                want: Some(C::PlatformRetired),
            });
        }
        let mut o = Observation::new(401, res_ctx(), "/2.0/user");
        o.retirement_code = Some("CHANGE-3222".into());
        cases.push(Case {
            name: "bbc 401 CHANGE",
            kind: HostKind::Bbc,
            obs: o,
            want: Some(C::PlatformRetired),
        });
        for status in [401, 403] {
            let mut o = Observation::new(status, res_ctx(), "/2.0/workspaces/w/permissions");
            o.perm_endpoint = true;
            cases.push(Case {
                name: "bbc perms unreadable",
                kind: HostKind::Bbc,
                obs: o,
                want: Some(C::PermsUnreadable),
            });
        }
        // R110 (audit A5): a 404 on the workspace-scope permission sweep is
        // the perms account losing sight of the workspace, not a gone
        // repo: fail the workspace closed, as a 403 does.
        let ws_ctx = RequestContext::Resource {
            identity: ident(),
            resource: ResourceRef::Group {
                host: host(),
                group: "workspace:{w}".into(),
            },
        };
        let mut o = Observation::new(404, ws_ctx, "/2.0/workspaces/w/permissions");
        o.perm_endpoint = true;
        cases.push(Case {
            name: "bbc 404 workspace perm sweep",
            kind: HostKind::Bbc,
            obs: o,
            want: Some(C::PermsUnreadable),
        });
        // A 404 on one repo's permission rows stays a gone repo.
        let mut o = Observation::new(404, res_ctx(), "/2.0/workspaces/w/permissions/r");
        o.perm_endpoint = true;
        cases.push(Case {
            name: "bbc 404 repo perm rows",
            kind: HostKind::Bbc,
            obs: o,
            want: Some(C::ResourceGoneUnconfirmed),
        });
        cases.push(Case {
            name: "bbc 404 known repo",
            kind: HostKind::Bbc,
            obs: Observation::new(404, res_ctx(), "/2.0/repositories/w/r"),
            want: Some(C::ResourceGoneUnconfirmed),
        });
        cases.push(Case {
            name: "bbc 401 sync identity",
            kind: HostKind::Bbc,
            obs: Observation::new(
                401,
                RequestContext::SyncIdentity { identity: ident() },
                "/2.0/user",
            ),
            want: Some(C::CredentialFailure),
        });
        cases.push(Case {
            name: "bbc 429",
            kind: HostKind::Bbc,
            obs: Observation::new(429, res_ctx(), "/2.0/repositories/w"),
            want: Some(C::Throttled),
        });
        let mut o = Observation::new(200, res_ctx(), "/_apis/git/repositories");
        o.retry_after = Some(Duration::from_secs(3));
        cases.push(Case {
            name: "ado delayed 200",
            kind: HostKind::AdoServices,
            obs: o,
            want: None,
        });
        let mut o = Observation::new(404, probe_ctx(), "/api/v1/orgs/o/members/alice");
        o.non_member_answer = true;
        o.token_scope = TokenScope::Narrow;
        cases.push(Case {
            name: "gitea narrow non-member",
            kind: HostKind::Gitea,
            obs: o.clone(),
            want: Some(C::CredentialFailure),
        });
        o.token_scope = TokenScope::Full;
        cases.push(Case {
            name: "gitea full non-member",
            kind: HostKind::Gitea,
            obs: o,
            want: Some(C::PrincipalRevoked),
        });
        cases.push(Case {
            name: "bbdc offline repo",
            kind: HostKind::Bbdc,
            obs: Observation::new(404, res_ctx(), "/rest/api/latest/projects/P/repos/r"),
            want: Some(C::ResourceGoneUnconfirmed),
        });
        let mut o = Observation::new(200, res_ctx(), "/rest/api/latest/repos");
        o.body_invalid = true;
        cases.push(Case {
            name: "any bad body",
            kind: HostKind::Bbdc,
            obs: o,
            want: Some(C::Protocol),
        });
        cases.push(Case {
            name: "429",
            kind: HostKind::GitLab,
            obs: Observation::new(429, res_ctx(), "/x"),
            want: Some(C::Throttled),
        });
        cases.push(Case {
            name: "503",
            kind: HostKind::Gerrit,
            obs: Observation::new(503, res_ctx(), "/x"),
            want: Some(C::Transient),
        });
        cases.push(Case {
            name: "timeout",
            kind: HostKind::Gerrit,
            obs: Observation::new(0, res_ctx(), "/x"),
            want: Some(C::Transient),
        });
        cases.push(Case {
            name: "403 identity-wide",
            kind: HostKind::Bbdc,
            obs: Observation::new(
                403,
                RequestContext::SyncIdentity { identity: ident() },
                "/rest/api/latest/repos",
            ),
            want: Some(C::CredentialFailure),
        });
        // Design §18.7 rows.
        for status in [401, 403] {
            let mut o = Observation::new(
                status,
                res_ctx(),
                "/rest/api/latest/projects/P/repos/r/permissions/users",
            );
            o.perm_endpoint = true;
            cases.push(Case {
                name: "bbdc permission endpoint unreadable",
                kind: HostKind::Bbdc,
                obs: o.clone(),
                want: Some(C::PermsUnreadable),
            });
            // The same flag means nothing on other hosts.
            cases.push(Case {
                name: "perm flag ignored off bbdc",
                kind: HostKind::Gitea,
                obs: o,
                want: Some(if status == 401 {
                    C::CredentialFailure
                } else {
                    C::ResourceGoneUnconfirmed
                }),
            });
        }
        let mut o = Observation::new(
            403,
            RequestContext::SyncIdentity { identity: ident() },
            "/rest/api/latest/projects/P/permissions/users",
        );
        o.perm_endpoint = true;
        cases.push(Case {
            name: "bbdc identity-wide perm call stays credential",
            kind: HostKind::Bbdc,
            obs: o,
            want: Some(C::CredentialFailure),
        });
        let mut o = Observation::new(429, res_ctx(), "/rest/api/latest/repos");
        o.retry_after = None;
        cases.push(Case {
            name: "bbdc 429 without retry-after",
            kind: HostKind::Bbdc,
            obs: o,
            want: Some(C::Throttled),
        });
        let mut o = Observation::new(
            401,
            RequestContext::SyncIdentity { identity: ident() },
            "/rest/api/latest/repos",
        );
        o.basic_auth = true;
        cases.push(Case {
            name: "bbdc 401 under basic auth",
            kind: HostKind::Bbdc,
            obs: o.clone(),
            want: Some(C::CredentialFailure),
        });
        assert!(matches!(
            classify(HostKind::Bbdc, &o),
            Classified::Err(HostError::CredentialFailure { detail, .. }) if detail.contains("10.0")
        ));

        for c in cases {
            let got = classify(c.kind, &c.obs);
            assert_eq!(class_of(&got), c.want, "{}: {got:?}", c.name);
        }
        let mut o = Observation::new(200, res_ctx(), "/_apis/git/repositories");
        o.retry_after = Some(Duration::from_secs(3));
        assert!(matches!(
            classify(HostKind::AdoServices, &o),
            Classified::OkThrottled { .. }
        ));
    }

    #[test]
    fn exhaustive_status_properties() {
        let contexts = [
            RequestContext::SyncIdentity { identity: ident() },
            res_ctx(),
            probe_ctx(),
            RequestContext::Git {
                identity: ident(),
                resource: repo(),
            },
        ];
        for kind in HostKind::ALL {
            for status in 0..=999u16 {
                for ctx in &contexts {
                    for brown in [false, true] {
                        let mut o = Observation::new(status, ctx.clone(), "/e");
                        o.in_brownout = brown;
                        let c = classify(kind, &o);
                        // Classification never confirms a gone resource.
                        assert_ne!(class_of(&c), Some(ErrorClass::ResourceGoneConfirmed));
                        // Unknown statuses never revoke or suspend.
                        // GitHub 451 on one repository fails closed as
                        // unconfirmed gone (`scm-github.md` §10 row 9).
                        let known = matches!(status, 200..=299 | 401 | 403 | 404 | 410)
                            || (kind == HostKind::GitHub && status == 451);
                        if !known {
                            assert!(
                                matches!(
                                    class_of(&c),
                                    Some(
                                        ErrorClass::Transient
                                            | ErrorClass::Protocol
                                            | ErrorClass::Throttled
                                            | ErrorClass::PlatformRetired
                                    )
                                ),
                                "{kind:?} {status} {c:?}"
                            );
                        }
                        // Unreadable permissions need the BBDC flag, or a
                        // Gerrit check.access answered HTTP 403/404.
                        if !(kind == HostKind::Gerrit
                            && matches!(ctx, RequestContext::UserProbe { .. })
                            && matches!(status, 403 | 404))
                        {
                            assert_ne!(class_of(&c), Some(ErrorClass::PermsUnreadable));
                        }
                        // A Gerrit check.access with no embedded status is
                        // never "allowed".
                        if kind == HostKind::Gerrit
                            && matches!(ctx, RequestContext::UserProbe { .. })
                        {
                            assert_ne!(c, Classified::Ok, "{status}");
                        }
                        // An identity-wide call never revokes or suspends.
                        if matches!(ctx, RequestContext::SyncIdentity { .. }) {
                            assert!(
                                !matches!(
                                    class_of(&c),
                                    Some(
                                        ErrorClass::PrincipalRevoked
                                            | ErrorClass::ResourceGoneUnconfirmed
                                    )
                                ),
                                "{kind:?} {status}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// A self-check never revokes a principal, never confirms a gone
    /// resource, and is usable only on an embedded 200 (Gerrit).
    #[test]
    fn self_check_properties() {
        for kind in HostKind::ALL {
            for status in 0..=999u16 {
                for body in [None, Some(200), Some(403), Some(404), Some(500)] {
                    let mut o = Observation::new(status, self_ctx(), "/check.access");
                    o.body_status = body;
                    let c = classify(kind, &o);
                    assert_ne!(class_of(&c), Some(ErrorClass::PrincipalRevoked));
                    assert_ne!(class_of(&c), Some(ErrorClass::ResourceGoneConfirmed));
                    if kind == HostKind::Gerrit && c == Classified::Ok {
                        assert_eq!(body, Some(200), "{status}");
                    }
                    if kind == HostKind::Gerrit && matches!(status, 403 | 404) {
                        assert_eq!(class_of(&c), Some(ErrorClass::PermsUnreadable));
                    }
                }
            }
        }
    }

    #[test]
    fn confirmation_needs_recheck_and_listing() {
        let e = HostError::ResourceGone {
            resource: repo(),
            confirmed: false,
        };
        let gone = Classified::Err(HostError::ResourceGone {
            resource: repo(),
            confirmed: false,
        });
        assert_eq!(
            confirm_gone(e.clone(), &Classified::Ok, Some(true)).class(),
            ErrorClass::ResourceGoneUnconfirmed
        );
        assert_eq!(
            confirm_gone(e.clone(), &gone, Some(false)).class(),
            ErrorClass::ResourceGoneUnconfirmed
        );
        let transient = Classified::Err(HostError::Transient { detail: "x".into() });
        assert_eq!(
            confirm_gone(e.clone(), &transient, Some(true)).class(),
            ErrorClass::ResourceGoneUnconfirmed
        );
        assert_eq!(
            confirm_gone(e, &gone, Some(true)).class(),
            ErrorClass::ResourceGoneConfirmed
        );
    }

    #[test]
    fn class_effects_match_design_table() {
        for c in [
            ErrorClass::CredentialFailure,
            ErrorClass::Throttled,
            ErrorClass::Transient,
            ErrorClass::PlatformRetired,
            ErrorClass::Protocol,
        ] {
            let e = c.effect();
            assert!(
                e.ages && !e.suspend_grant && !e.suspend_repo && !e.destructive_after_guard,
                "{c:?}"
            );
        }
        assert!(ErrorClass::PrincipalRevoked.effect().suspend_grant);
        assert!(ErrorClass::ResourceGoneUnconfirmed.effect().suspend_repo);
        assert!(
            !ErrorClass::ResourceGoneUnconfirmed
                .effect()
                .destructive_after_guard
        );
        assert!(
            ErrorClass::ResourceGoneConfirmed
                .effect()
                .destructive_after_guard
        );
        // Unreadable permissions never age in place: the repo unsyncs.
        let e = ErrorClass::PermsUnreadable.effect();
        assert!(e.unsync_repo && e.always_alert && !e.ages && !e.destructive_after_guard);
        for c in [
            ErrorClass::CredentialFailure,
            ErrorClass::PrincipalRevoked,
            ErrorClass::ResourceGoneUnconfirmed,
            ErrorClass::Protocol,
        ] {
            assert!(!c.effect().unsync_repo, "{c:?}");
        }
    }

    /// With the BBDC permission-endpoint flag set, every status and context:
    /// `PermsUnreadable` only for 401/403 on one resource, never a revoke,
    /// never a confirmed gone, and 2xx stays usable.
    #[test]
    fn bbdc_perm_endpoint_properties() {
        let contexts = [
            RequestContext::SyncIdentity { identity: ident() },
            res_ctx(),
            probe_ctx(),
        ];
        for status in 0..=999u16 {
            for ctx in &contexts {
                for basic in [false, true] {
                    let mut o = Observation::new(status, ctx.clone(), "/permissions/users");
                    o.perm_endpoint = true;
                    o.basic_auth = basic;
                    let c = classify(HostKind::Bbdc, &o);
                    let unreadable = class_of(&c) == Some(ErrorClass::PermsUnreadable);
                    let want = matches!(status, 401 | 403)
                        && matches!(ctx, RequestContext::Resource { .. });
                    assert_eq!(unreadable, want, "{status} {ctx:?}");
                    assert_ne!(class_of(&c), Some(ErrorClass::ResourceGoneConfirmed));
                    if matches!(ctx, RequestContext::Resource { .. }) {
                        assert_ne!(class_of(&c), Some(ErrorClass::PrincipalRevoked));
                    }
                    if (200..=299).contains(&status) {
                        assert_eq!(c, Classified::Ok);
                    }
                }
            }
        }
    }

    /// The GitHub rows of `scm-github.md` §10, one by one.
    #[test]
    fn github_rows() {
        use ErrorClass as C;
        let gh = |o: &Observation| class_of(&classify(HostKind::GitHub, o));
        let sync = || RequestContext::SyncIdentity { identity: ident() };
        let collab = |status: u16, ctx: RequestContext| {
            let mut o = Observation::new(status, ctx, "GET /repos/o/r/collaborators");
            o.perm_endpoint = true;
            o
        };
        // Row 1: a rate-limited 403 is `Throttled` before any deny row, in
        // every context, the collaborator listing included; 429 always.
        for ctx in [sync(), res_ctx(), probe_ctx()] {
            for perm in [false, true] {
                let mut o = collab(403, ctx.clone());
                o.perm_endpoint = perm;
                o.rate_limited = true;
                o.retry_after = Some(Duration::from_secs(7));
                assert!(
                    matches!(
                        classify(HostKind::GitHub, &o),
                        Classified::Err(HostError::Throttled {
                            retry_after: Some(d),
                            ..
                        }) if d == Duration::from_secs(7)
                    ),
                    "{ctx:?} perm={perm}"
                );
                o.status = 429;
                o.rate_limited = false;
                assert_eq!(gh(&o), Some(C::Throttled));
            }
        }
        // A rate-limit marker on a success or a 404 changes nothing: the
        // body is used, and a 404 still fails closed.
        let mut o = Observation::new(200, res_ctx(), "GET /repos/o/r");
        o.rate_limited = true;
        assert_eq!(classify(HostKind::GitHub, &o), Classified::Ok);
        o.status = 404;
        assert_eq!(gh(&o), Some(C::ResourceGoneUnconfirmed));
        // Row 2: 410 anywhere, and a 400 the adapter marked as an
        // unsupported API version, are `PlatformRetired`.
        for ctx in [sync(), res_ctx(), probe_ctx()] {
            assert_eq!(
                gh(&Observation::new(410, ctx.clone(), "/x")),
                Some(C::PlatformRetired)
            );
            let mut o = Observation::new(400, ctx, "/x");
            assert_eq!(gh(&o), Some(C::Protocol));
            o.retirement_code = Some("api-version".into());
            assert_eq!(gh(&o), Some(C::PlatformRetired));
        }
        // Rows 3 and 11: 401 is a credential failure, also on the
        // collaborator listing (never `PermsUnreadable`, R5).
        for ctx in [sync(), res_ctx(), probe_ctx()] {
            assert_eq!(gh(&collab(401, ctx)), Some(C::CredentialFailure));
        }
        // Row 6: 403 and 404 on the collaborator listing in a resource
        // context; identity-wide it stays the generic row.
        for status in [403, 404] {
            assert_eq!(gh(&collab(status, res_ctx())), Some(C::PermsUnreadable));
        }
        assert_eq!(gh(&collab(403, sync())), Some(C::CredentialFailure));
        assert_eq!(gh(&collab(404, sync())), Some(C::Protocol));
        // Rows 8 and 9: a repository read that is refused or hidden, or 451.
        for status in [403, 404, 451] {
            assert_eq!(
                gh(&Observation::new(status, res_ctx(), "GET /repos/o/r")),
                Some(C::ResourceGoneUnconfirmed),
                "{status}"
            );
        }
        assert_eq!(gh(&Observation::new(451, sync(), "/x")), Some(C::Protocol));
        // Row 12: a 304 is never expected (no conditional request is sent).
        assert_eq!(
            gh(&Observation::new(304, res_ctx(), "GET /repos/o/r")),
            Some(C::Protocol)
        );
        // Row 13.
        for status in [0, 500, 502, 503] {
            assert_eq!(
                gh(&Observation::new(status, res_ctx(), "/x")),
                Some(C::Transient)
            );
        }
        assert_eq!(
            gh(&Observation::new(422, res_ctx(), "/x")),
            Some(C::Protocol)
        );
    }

    /// Exhaustively over status, context and the two GitHub flags: the
    /// block never confirms a gone resource, never revokes on an
    /// identity-wide call, throttles every rate-limited 403, and reports
    /// unreadable permissions only for 403/404 on the collaborator listing
    /// of one resource when the answer is not a rate limit.
    #[test]
    fn github_block_properties() {
        let contexts = [
            RequestContext::SyncIdentity { identity: ident() },
            res_ctx(),
            probe_ctx(),
            RequestContext::Git {
                identity: ident(),
                resource: repo(),
            },
        ];
        for status in 0..=999u16 {
            for ctx in &contexts {
                for perm in [false, true] {
                    for rate in [false, true] {
                        for retired in [None, Some("api-version".to_string())] {
                            let mut o = Observation::new(status, ctx.clone(), "/e");
                            o.perm_endpoint = perm;
                            o.rate_limited = rate;
                            o.retirement_code = retired.clone();
                            let c = class_of(&classify(HostKind::GitHub, &o));
                            let at =
                                format!("{status} {ctx:?} perm={perm} rate={rate} {retired:?}");
                            assert_ne!(c, Some(ErrorClass::ResourceGoneConfirmed), "{at}");
                            if status == 429 || (rate && status == 403) {
                                assert_eq!(c, Some(ErrorClass::Throttled), "{at}");
                            }
                            if status == 410 {
                                assert_eq!(c, Some(ErrorClass::PlatformRetired), "{at}");
                            }
                            if status == 401 {
                                assert_eq!(c, Some(ErrorClass::CredentialFailure), "{at}");
                            }
                            let unreadable = perm
                                && matches!(status, 403 | 404)
                                && !(rate && status == 403)
                                && matches!(ctx, RequestContext::Resource { .. });
                            assert_eq!(c == Some(ErrorClass::PermsUnreadable), unreadable, "{at}");
                            if matches!(ctx, RequestContext::SyncIdentity { .. }) {
                                assert!(
                                    !matches!(
                                        c,
                                        Some(
                                            ErrorClass::PrincipalRevoked
                                                | ErrorClass::ResourceGoneUnconfirmed
                                        )
                                    ),
                                    "{at}"
                                );
                            }
                            if (200..=299).contains(&status) {
                                assert_eq!(c, None, "{at}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// The GitHub block leaves every other kind exactly as it was: the
    /// new flag means nothing elsewhere.
    #[test]
    fn github_flag_is_inert_for_other_hosts() {
        for kind in HostKind::ALL {
            if kind == HostKind::GitHub {
                continue;
            }
            for status in 0..=999u16 {
                for ctx in [
                    RequestContext::SyncIdentity { identity: ident() },
                    res_ctx(),
                    probe_ctx(),
                ] {
                    for perm in [false, true] {
                        let mut a = Observation::new(status, ctx.clone(), "/e");
                        a.perm_endpoint = perm;
                        let mut b = a.clone();
                        b.rate_limited = true;
                        assert_eq!(classify(kind, &a), classify(kind, &b), "{kind:?} {status}");
                    }
                }
            }
        }
    }

    /// The Bitbucket Cloud rows (design §21.8: 410 on any call, and
    /// `PermsUnreadable` on the perms endpoint) are scoped to `Bbc`. Every
    /// other host keeps the answers it had before the BBC and ADO lanes
    /// merged (checked exhaustively against main at merge time; these are
    /// the rows the BBC edits touch).
    #[test]
    fn bbc_rows_leave_other_hosts_unchanged() {
        use ErrorClass as C;
        for kind in HostKind::ALL {
            // GitHub has its own block (410 is `PlatformRetired`, a 403 on
            // the collaborator listing `PermsUnreadable`), pinned by
            // `github_block_properties`.
            if matches!(kind, HostKind::Bbc | HostKind::GitHub) {
                continue;
            }
            for (ctx, want) in [
                (
                    RequestContext::SyncIdentity { identity: ident() },
                    C::Protocol,
                ),
                (res_ctx(), C::ResourceGoneUnconfirmed),
            ] {
                let o = Observation::new(410, ctx, "/2.0/repositories/w");
                assert_eq!(class_of(&classify(kind, &o)), Some(want), "{kind:?} 410");
            }
            for (status, other) in [
                (401, C::CredentialFailure),
                (403, C::ResourceGoneUnconfirmed),
            ] {
                let mut o = Observation::new(status, res_ctx(), "/2.0/workspaces/w/permissions");
                o.perm_endpoint = true;
                // GitLab: a 403 on the project or members endpoint is
                // `PermsUnreadable` too (scm-gitlab.md GL§10); its 401 is not.
                let want = if kind == HostKind::Bbdc || (kind == HostKind::GitLab && status == 403)
                {
                    C::PermsUnreadable
                } else {
                    other
                };
                assert_eq!(
                    class_of(&classify(kind, &o)),
                    Some(want),
                    "{kind:?} {status} perm endpoint"
                );
            }
        }
    }
}

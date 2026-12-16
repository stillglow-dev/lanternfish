//! Webhooks: organisation hooks, their health, the verifier and delivery
//! parsing (`scm-github.md` §9). Hints only, never authoritative.
//!
//! - **Scope**: one organisation hook per configured organisation
//!   (`SubScope::Group(<login>)`, F65). Repository hooks are not built
//!   (OD14). A 403/404 on creation leaves the host unmanaged (poll-only).
//! - **Credential**: the hooks identity (or the sync identity). An App
//!   mints a separate, uncached installation token narrowed to
//!   `organization_hooks` (write to create, read for health) and
//!   `metadata: read`; the read-only token the sync identity caches and
//!   hands to git never carries a hook permission. A PAT is used as is
//!   (classic: `admin:org_hook`).
//! - **Secret**: required and at least [`MIN_SECRET_LEN`] bytes; GitHub
//!   sends no signature at all when the secret is empty (F58).
//! - **Signature**: HMAC-SHA256 of the raw body in `X-Hub-Signature-256`
//!   (`sha256=<hex>`), checked by [`crate::receiver::receive`] in constant
//!   time ([`verifier`]). The legacy SHA-1 `X-Hub-Signature` is never read:
//!   a delivery that carries only it has no signature and is rejected, as
//!   is an unsigned one. No timestamp: a replay only schedules a poll (S2).
//! - **`parse_hint`** reads only `X-GitHub-Event`, `action` and numeric ids
//!   (`repository.id`, `member.id`, `membership.user.id`,
//!   `repositories_added[].id`, `repositories_removed[].id`). Tips, `ref`,
//!   `before`/`after`, commits, logins, names and URLs are never read.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::Value;

use crate::cred::Secret;
use crate::error::{HostError, RequestContext, ResourceRef};
use crate::host::{Delivery, Hint, Identity, ReceiverTarget, SubHealth, SubScope, Subscription};
use crate::http::{HeaderValue, Method, Request};
use crate::model::{HostRepoId, IdentityId};
use crate::receiver::Verifier;

use super::wire::{WHook, WHookDelivery, error_text};
use super::{Auth, GhCred, GhRole, GitHubHost, PLAIN, parse_json, protocol};

/// The header GitHub signs deliveries in (F58). Never the SHA-1
/// `X-Hub-Signature`.
pub const HOOK_SIGNATURE_HEADER: &str = "X-Hub-Signature-256";

/// Minimum hook secret length in bytes (§9.2: a 32-byte secret) [T].
pub const MIN_SECRET_LEN: usize = 32;

/// Events of an organisation hook (§9.3, F60–F62).
pub const ORG_HOOK_EVENTS: [&str; 10] = [
    "push",
    "create",
    "delete",
    "repository",
    "public",
    "member",
    "membership",
    "organization",
    "team",
    "team_add",
];

/// Added when a policy uses `open_pr_sources`.
pub const PR_HOOK_EVENT: &str = "pull_request";

/// `installation_repositories` ids turned into hints before the delivery
/// is `Unparsed` instead [T].
pub const MAX_LISTED_REPOS: usize = 256;

/// Recent deliveries health reads (one page) [T].
const DELIVERY_PAGE: u32 = 30;

/// Delivery ids remembered for replay counting [T].
const SEEN_CAP: usize = 4096;

/// The receiver's verifier for a GitHub subscription.
pub fn verifier(secret: Secret) -> Verifier {
    Verifier::HmacSha256 {
        header: HOOK_SIGNATURE_HEADER.into(),
        secret,
    }
}

/// Delivery counters (diagnostics only).
#[derive(Debug, Default)]
pub(super) struct DeliveryLog {
    seen: BTreeSet<String>,
    order: VecDeque<String>,
    replays: u64,
    dropped: u64,
}

impl DeliveryLog {
    fn note(&mut self, delivery_id: Option<&str>) {
        let Some(id) = delivery_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        let id: String = id.chars().take(64).collect();
        if !self.seen.insert(id.clone()) {
            self.replays += 1;
            return;
        }
        self.order.push_back(id);
        if self.order.len() > SEEN_CAP
            && let Some(old) = self.order.pop_front()
        {
            self.seen.remove(&old);
        }
    }
}

/// Delivery counters of one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeliveryStats {
    /// Deliveries whose `X-GitHub-Delivery` was seen before.
    pub replays: u64,
    /// Verified deliveries that named nothing to poll: dropped.
    pub dropped: u64,
}

fn header<'a>(d: &'a Delivery, name: &str) -> Option<&'a str> {
    d.headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// A positive integer id at `v[path…]`: `Ok(None)` when the object is
/// absent, `Err(())` when present but not a positive integer.
fn id_at(v: &Value, path: &[&str]) -> Result<Option<i64>, ()> {
    let mut cur = v;
    for (i, k) in path.iter().enumerate() {
        match cur.get(k) {
            Some(Value::Null) | None if i + 1 < path.len() => return Ok(None),
            None => return Err(()),
            Some(x) => cur = x,
        }
    }
    match cur.as_i64() {
        Some(n) if n > 0 && cur.is_i64() => Ok(Some(n)),
        _ => Err(()),
    }
}

/// What a delivery parses to.
#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Hints(Vec<Hint>),
    Unparsed,
    Dropped,
}

/// The pure part of `parse_hint` (§9.3).
fn parse(event: &str, v: &Value) -> Parsed {
    let repo = match id_at(v, &["repository", "id"]) {
        Ok(r) => r.and_then(|i| HostRepoId::new(i.to_string()).ok()),
        Err(()) => return Parsed::Unparsed,
    };
    let action = v.get("action").and_then(Value::as_str).unwrap_or("");
    let one = |h: Hint| Parsed::Hints(vec![h]);
    let user = |path: &[&str]| match id_at(v, path) {
        Ok(Some(u)) => one(Hint::Membership {
            subject: u.to_string(),
        }),
        // A membership change of an unnamed user: every answer may move.
        Ok(None) => one(Hint::AclHost),
        Err(()) => Parsed::Unparsed,
    };
    match event {
        "ping" => Parsed::Hints(vec![]),
        "push" | "create" | "delete" | "pull_request" => match repo {
            Some(repo) => one(Hint::Refs { repo }),
            None => Parsed::Dropped,
        },
        "repository" | "public" => match repo {
            // A `deleted` hint schedules the get_repo, listing and guard
            // path; it never deletes.
            Some(repo) => one(Hint::RepoLifecycle { repo }),
            None => Parsed::Unparsed,
        },
        "member" | "team_add" => match repo {
            Some(repo) => one(Hint::Acl { repo }),
            None => one(Hint::AclHost),
        },
        "team" => match (action, repo) {
            ("added_to_repository" | "removed_from_repository", Some(repo)) => {
                one(Hint::Acl { repo })
            }
            _ => one(Hint::AclHost),
        },
        "membership" => user(&["member", "id"]),
        "organization" => match action {
            "member_added" | "member_removed" => user(&["membership", "user", "id"]),
            // An invitation is not a membership (F30).
            "member_invited" => Parsed::Dropped,
            _ => one(Hint::AclHost),
        },
        "installation" => one(Hint::AclHost),
        "installation_repositories" => {
            let mut out = Vec::new();
            for key in ["repositories_added", "repositories_removed"] {
                let Some(arr) = v.get(key).and_then(Value::as_array) else {
                    return Parsed::Unparsed;
                };
                for r in arr {
                    match id_at(r, &["id"]) {
                        Ok(Some(i)) => match HostRepoId::new(i.to_string()) {
                            Ok(repo) => out.push(Hint::RepoLifecycle { repo }),
                            Err(_) => return Parsed::Unparsed,
                        },
                        _ => return Parsed::Unparsed,
                    }
                }
            }
            if out.len() > MAX_LISTED_REPOS {
                return Parsed::Unparsed;
            }
            Parsed::Hints(out)
        }
        _ => match repo {
            Some(repo) => one(Hint::Refs { repo }),
            None => Parsed::Dropped,
        },
    }
}

impl GitHubHost {
    /// Delivery counters since start.
    pub fn delivery_stats(&self) -> DeliveryStats {
        let l = self.deliveries.lock().expect("deliveries");
        DeliveryStats {
            replays: l.replays,
            dropped: l.dropped,
        }
    }

    /// The events an organisation hook subscribes to.
    pub fn hook_events(&self) -> Vec<&'static str> {
        let mut e = ORG_HOOK_EVENTS.to_vec();
        if self.cfg.pr_sources {
            e.push(PR_HOOK_EVENT);
        }
        e
    }

    fn require_hooks(&self, iid: &IdentityId) -> Result<(), HostError> {
        let i = self.ident(iid)?;
        if *iid == self.sync || i.role == GhRole::Hooks {
            Ok(())
        } else {
            Err(HostError::CredentialFailure {
                identity: iid.clone(),
                detail: "identity holds neither the hooks nor the sync role".into(),
            })
        }
    }

    fn hook_org(&self, scope: &SubScope) -> Result<usize, HostError> {
        match scope {
            SubScope::Group(login) => self
                .cfg
                .orgs
                .iter()
                .position(|o| o.login.eq_ignore_ascii_case(login))
                .ok_or_else(|| protocol(format!("organisation {login:?} is not configured"))),
            _ => Err(protocol(
                "github hooks are per organisation (SubScope::Group)",
            )),
        }
    }

    /// The credential for hook calls on `org`: a separate App token narrowed
    /// to `organization_hooks: level` (never cached, never the git token),
    /// or the PAT. `Ok(None)` when the App cannot get one (unmanaged).
    async fn hook_auth(
        &self,
        iid: &IdentityId,
        org: usize,
        level: &'static str,
    ) -> Result<Option<Auth>, HostError> {
        match &self.ident(iid)?.cred {
            GhCred::App { .. } => {
                let perms = self
                    .cfg
                    .downscope_token
                    .then(|| BTreeMap::from([("metadata", "read"), ("organization_hooks", level)]));
                match self.mint_with(iid, org, perms).await {
                    Ok(t) => Ok(Some(Auth::Token(org, t.token))),
                    Err(HostError::CredentialFailure { .. }) => Ok(None),
                    Err(e) => Err(e),
                }
            }
            GhCred::Pat | GhCred::FineGrainedPat => Ok(Some(Auth::Own(iid.clone()))),
            GhCred::UserToken => Err(HostError::CredentialFailure {
                identity: iid.clone(),
                detail: "a user token never manages hooks".into(),
            }),
        }
    }

    pub(super) async fn subscribe_inner(
        &self,
        id: &Identity,
        scope: &SubScope,
        target: &ReceiverTarget,
    ) -> Result<Subscription, HostError> {
        self.require_hooks(&id.id)?;
        let org = self.hook_org(scope)?;
        if !target.url.starts_with("https://") {
            return Err(protocol(
                "receiver URL must be https (insecure_ssl stays \"0\"): this host runs poll-only",
            ));
        }
        let secret = target
            .secret
            .as_ref()
            .ok_or_else(|| protocol("github hooks require an HMAC secret (unsigned otherwise)"))?
            .resolve()
            .map_err(|e| protocol(format!("hook secret: {e}")))?;
        if secret.expose().len() < MIN_SECRET_LEN {
            return Err(protocol(format!(
                "hook secret is empty or shorter than {MIN_SECRET_LEN} bytes; refusing to register"
            )));
        }
        let unmanaged = || {
            protocol(
                "the hooks identity may not manage organisation hooks (owner, admin:org_hook or the App's organization_hooks permission): unmanaged, poll-only",
            )
        };
        let Some(auth) = self.hook_auth(&id.id, org, "write").await? else {
            return Err(unmanaged());
        };
        let path = self.path(&format!("/orgs/{}/hooks", self.cfg.orgs[org].login));
        let body = serde_json::json!({
            "name": "web",
            "active": true,
            "events": self.hook_events(),
            "config": {
                "url": target.url,
                "content_type": "json",
                "secret": secret.expose(),
                "insecure_ssl": "0",
            },
        });
        let mut req = Request::get(path.clone());
        req.method = Method::Post;
        req.headers.push((
            "Content-Type".into(),
            HeaderValue::plain("application/json"),
        ));
        req.body = Some(serde_json::to_vec(&body).map_err(|e| protocol(e.to_string()))?);
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: self.org_ref(org),
        };
        let resp = self.call(auth, req, ctx, PLAIN, &[403, 404, 422]).await?;
        match resp.status {
            403 | 404 => return Err(unmanaged()),
            422 => {
                return Err(protocol(super::with_text(
                    format!("{path}: hook refused (status 422)"),
                    &error_text(&resp.body),
                )));
            }
            200 | 201 => {}
            s => return Err(protocol(format!("{path}: status {s}"))),
        }
        let h: WHook = parse_json(&resp, "POST /orgs/{org}/hooks")?;
        if h.id <= 0 {
            return Err(protocol("hook id"));
        }
        Ok(Subscription {
            id: format!("{}:hook:{}", self.id, h.id),
            host: self.id.clone(),
            host_sub_id: Some(h.id.to_string()),
            scope: scope.clone(),
            target_url: Some(target.url.clone()),
        })
    }

    pub(super) async fn subscription_health_inner(
        &self,
        id: &Identity,
        sub: &Subscription,
    ) -> Result<SubHealth, HostError> {
        self.require_hooks(&id.id)?;
        if sub.host != self.id {
            return Err(protocol("subscription belongs to another host"));
        }
        let org = self.hook_org(&sub.scope)?;
        let hid = sub
            .host_sub_id
            .as_deref()
            .and_then(|s| {
                s.parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0 && n.to_string() == s)
            })
            .ok_or_else(|| protocol("subscription has no github hook id"))?;
        let Some(auth) = self.hook_auth(&id.id, org, "read").await? else {
            return Ok(SubHealth::Unmanaged);
        };
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: ResourceRef::Subscription {
                host: self.id.clone(),
                id: sub.id.clone(),
            },
        };
        let path = self.path(&format!("/orgs/{}/hooks/{hid}", self.cfg.orgs[org].login));
        let r = self
            .call(
                auth.clone(),
                Request::get(path.clone()),
                ctx.clone(),
                PLAIN,
                &[403, 404],
            )
            .await?;
        match r.status {
            404 => return Ok(SubHealth::Missing),
            403 => return Ok(SubHealth::Unmanaged),
            _ => {}
        }
        let h: WHook = parse_json(&r, "GET /orgs/{org}/hooks/{id}")?;
        if h.id != hid {
            return Err(protocol("hook id mismatch"));
        }
        if h.active != Some(true) {
            return Ok(SubHealth::Disabled { by_host: false });
        }
        let cfg = h.config.clone().unwrap_or(super::wire::WHookConfig {
            url: None,
            content_type: None,
            insecure_ssl: None,
        });
        if let Some(want) = &sub.target_url
            && cfg.url.as_ref() != Some(want)
        {
            return Ok(SubHealth::Degraded("hook points at another URL".into()));
        }
        if cfg.content_type.as_deref() != Some("json") {
            return Ok(SubHealth::Degraded("hook content_type is not json".into()));
        }
        if !cfg.verifies_tls() {
            return Ok(SubHealth::Degraded(
                "hook does not verify TLS (insecure_ssl is not \"0\")".into(),
            ));
        }
        let missing: Vec<&str> = self
            .hook_events()
            .into_iter()
            .filter(|e| !h.events.iter().any(|x| x == e || x == "*"))
            .collect();
        if !missing.is_empty() {
            return Ok(SubHealth::Degraded(format!(
                "hook lacks events {}",
                missing.join(", ")
            )));
        }
        // One page of recent deliveries (F65): failures are reported.
        let dpath = format!("{path}/deliveries?per_page={DELIVERY_PAGE}");
        let r = self
            .call(auth, Request::get(dpath), ctx, PLAIN, &[403, 404])
            .await?;
        if r.status != 200 {
            return Ok(SubHealth::Degraded(format!(
                "recent deliveries unreadable (status {})",
                r.status
            )));
        }
        let ds: Vec<WHookDelivery> = parse_json(&r, "GET /orgs/{org}/hooks/{id}/deliveries")?;
        let failed: Vec<i64> = ds
            .iter()
            .filter_map(|d| d.status_code)
            .filter(|c| !(200..300).contains(c))
            .collect();
        if !failed.is_empty() {
            return Ok(SubHealth::Degraded(format!(
                "{} of {} recent deliveries failed (status codes {:?})",
                failed.len(),
                ds.len(),
                failed.iter().collect::<BTreeSet<_>>()
            )));
        }
        Ok(SubHealth::Healthy)
    }

    pub(super) fn parse_hint_inner(&self, d: &Delivery) -> Vec<Hint> {
        let unparsed = || {
            vec![Hint::Unparsed {
                subscription: d.subscription.clone(),
            }]
        };
        self.deliveries
            .lock()
            .expect("deliveries")
            .note(header(d, "X-GitHub-Delivery"));
        if d.truncated {
            return unparsed();
        }
        let Some(event) = header(d, "X-GitHub-Event").map(str::trim) else {
            return unparsed();
        };
        let Ok(v) = serde_json::from_slice::<Value>(&d.body_prefix) else {
            return unparsed();
        };
        if !v.is_object() {
            return unparsed();
        }
        match parse(event, &v) {
            Parsed::Hints(h) => h,
            Parsed::Unparsed => unparsed(),
            Parsed::Dropped => {
                self.deliveries.lock().expect("deliveries").dropped += 1;
                vec![]
            }
        }
    }
}

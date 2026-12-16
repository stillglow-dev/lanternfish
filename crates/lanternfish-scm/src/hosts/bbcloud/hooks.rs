//! Webhooks: subscriptions, their health, and delivery parsing (design
//! §21.6, §8, §9).
//!
//! - **Scope**: a workspace hook (only owners may install one [BC6]) or a
//!   repo hook. Repo hooks carry no create, delete, transfer, import or
//!   project events, so discovery then relies on the inventory pass.
//! - **Receiver URL**: Bitbucket Cloud refuses internal, non-routed URLs
//!   [BC6], so `subscribe` refuses anything but a public `https` URL before
//!   sending; the host then runs poll-only (never an error for sync).
//! - **Secret**: required and at least [`MIN_SECRET_LEN`] bytes. An empty
//!   secret would leave deliveries unsigned [BC6]; health reads
//!   `secret_set` and reports `Degraded("secret not set")` when it is
//!   false, and the receiver refuses unsigned deliveries like any bad MAC.
//! - **Signature**: HMAC-SHA256 of the raw body in `X-Hub-Signature:
//!   sha256=<hex>` ([`verifier`], checked by [`crate::receiver::receive`]
//!   over every byte, in constant time). The scheme has no timestamp, so
//!   a replayed delivery cannot be told from a retry: it is accepted, and
//!   that is harmless because a delivery only ever schedules a poll (S2).
//!   `X-Request-UUID` repeats are counted for diagnostics.
//! - **`parse_hint`** reads only `X-Event-Key`, `repository.uuid` and, for
//!   `project:updated`, `project.uuid`. A body that is truncated or does
//!   not parse is `Unparsed` (poll everything the subscription covers).

use std::collections::{BTreeSet, VecDeque};

use crate::cred::Secret;
use crate::error::{HostError, RequestContext, ResourceRef};
use crate::host::{Delivery, Hint, Identity, ReceiverTarget, SubHealth, SubScope, Subscription};
use crate::http::{HeaderValue, Method, Request, origin_of};
use crate::model::HostRepoId;
use crate::receiver::Verifier;

use super::wire::{WDelivery, WHook, encode, norm_uuid};
use super::{BbcHost, BbcRole, HOOKS, parse_json, protocol};

/// The header Bitbucket Cloud signs deliveries in [BC6].
pub const HOOK_SIGNATURE_HEADER: &str = "X-Hub-Signature";

/// Minimum hook secret length in bytes (the design generates 32 random
/// bytes per hook; shorter configured secrets are refused **[T]**).
pub const MIN_SECRET_LEN: usize = 16;

/// Events of a workspace hook (§21.6).
pub const WORKSPACE_HOOK_EVENTS: [&str; 7] = [
    "repo:push",
    "repo:updated",
    "repo:transfer",
    "repo:created",
    "repo:deleted",
    "repo:imported",
    "project:updated",
];

/// Events of a repo hook: repo hooks lack the lifecycle and project events
/// [BC7].
pub const REPO_HOOK_EVENTS: [&str; 2] = ["repo:push", "repo:updated"];

/// PR events, only when a policy uses `open_pr_sources`.
pub const PR_HOOK_EVENTS: [&str; 5] = [
    "pullrequest:created",
    "pullrequest:updated",
    "pullrequest:push",
    "pullrequest:fulfilled",
    "pullrequest:rejected",
];

/// Events that only hint a lifecycle change (never delete anything).
const LIFECYCLE_EVENTS: [&str; 5] = [
    "repo:updated",
    "repo:transfer",
    "repo:created",
    "repo:imported",
    "repo:deleted",
];

/// Request ids remembered for replay counting **[T]**.
const SEEN_CAP: usize = 4096;

/// The receiver's verifier for a Bitbucket Cloud subscription.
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
    fn note(&mut self, request_id: Option<&str>) {
        let Some(id) = request_id.map(str::trim).filter(|s| !s.is_empty()) else {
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
    /// Deliveries whose `X-Request-UUID` was seen before (retries or
    /// replays; both only schedule polls).
    pub replays: u64,
    /// Verified deliveries with no repository and no project: dropped.
    pub dropped: u64,
}

fn header<'a>(d: &'a Delivery, name: &str) -> Option<&'a str> {
    d.headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Whether `url` is a public `https` URL Bitbucket Cloud could deliver to:
/// no IP literal in a loopback, private, link-local or unspecified range,
/// no `localhost`, no single-label or `.local`/`.internal`/`.test` name.
pub(super) fn publicly_routable(url: &str) -> bool {
    let Some(origin) = origin_of(url) else {
        return false;
    };
    let Some(auth) = origin.strip_prefix("https://") else {
        return false;
    };
    let host = if let Some(rest) = auth.strip_prefix('[') {
        match rest.split_once(']') {
            Some((h, _)) => h.to_string(),
            None => return false,
        }
    } else {
        auth.rsplit_once(':')
            .filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit()))
            .map_or(auth, |(h, _)| h)
            .to_string()
    };
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v) => {
                !(v.is_loopback()
                    || v.is_private()
                    || v.is_link_local()
                    || v.is_unspecified()
                    || v.is_broadcast()
                    || v.is_documentation()
                    || v.octets()[0] == 100 && (64..128).contains(&v.octets()[1]))
            }
            std::net::IpAddr::V6(v) => {
                let seg = v.segments()[0];
                !(v.is_loopback()
                    || v.is_unspecified()
                    || (seg & 0xfe00) == 0xfc00
                    || (seg & 0xffc0) == 0xfe80
                    || v.to_ipv4_mapped().is_some())
            }
        };
    }
    let h = host.to_ascii_lowercase();
    h.contains('.')
        && h != "localhost"
        && ![
            ".localhost",
            ".local",
            ".internal",
            ".test",
            ".invalid",
            ".lan",
        ]
        .iter()
        .any(|s| h.ends_with(s))
}

impl BbcHost {
    /// Delivery counters since start.
    pub fn delivery_stats(&self) -> DeliveryStats {
        let l = self.deliveries.lock().expect("deliveries");
        DeliveryStats {
            replays: l.replays,
            dropped: l.dropped,
        }
    }

    fn events_for(&self, scope: &SubScope) -> Vec<&'static str> {
        let mut e: Vec<&'static str> = match scope {
            SubScope::Workspace(_) => WORKSPACE_HOOK_EVENTS.to_vec(),
            _ => REPO_HOOK_EVENTS.to_vec(),
        };
        if self.cfg.pr_events {
            e.extend(PR_HOOK_EVENTS);
        }
        e
    }

    /// The hooks path of a scope, and the resource it concerns.
    async fn hook_base(
        &self,
        iid: &crate::model::IdentityId,
        scope: &SubScope,
    ) -> Result<(String, ResourceRef), HostError> {
        match scope {
            SubScope::Workspace(slug) => {
                let i = self
                    .cfg
                    .workspaces
                    .iter()
                    .position(|w| w.eq_ignore_ascii_case(slug))
                    .ok_or_else(|| protocol(format!("workspace {slug:?} is not configured")))?;
                let ws = self.ws_uuid(iid, i).await?;
                Ok((
                    format!("/2.0/workspaces/{}/hooks", encode(&ws)),
                    self.ws_ref(&ws),
                ))
            }
            SubScope::Repo(r) => {
                let (uuid, rec) = self.rec(r)?;
                let ws = self.ws_uuid(iid, rec.ws).await?;
                Ok((
                    format!("/2.0/repositories/{}/{}/hooks", encode(&ws), encode(&uuid)),
                    self.repo_ref(&uuid),
                ))
            }
            _ => Err(protocol("bbc hooks are per workspace or per repo")),
        }
    }

    pub(super) async fn subscribe_inner(
        &self,
        id: &Identity,
        scope: &SubScope,
        target: &ReceiverTarget,
    ) -> Result<Subscription, HostError> {
        self.require(&id.id, BbcRole::Hooks)?;
        if !publicly_routable(&target.url) {
            return Err(protocol(
                "receiver URL is not a public https URL; Bitbucket Cloud refuses internal, non-routed addresses [BC6]: this host runs poll-only",
            ));
        }
        let secret = target
            .secret
            .as_ref()
            .ok_or_else(|| protocol("bbc hooks require an HMAC secret (unsigned otherwise)"))?
            .resolve()
            .map_err(|e| protocol(format!("hook secret: {e}")))?;
        if secret.expose().len() < MIN_SECRET_LEN {
            return Err(protocol(format!(
                "hook secret is empty or shorter than {MIN_SECRET_LEN} bytes; refusing to register"
            )));
        }
        let (path, resource) = self.hook_base(&id.id, scope).await?;
        let body = serde_json::json!({
            "description": "lanternfish",
            "url": target.url,
            "active": true,
            "secret": secret.expose(),
            "events": self.events_for(scope),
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
            resource,
        };
        let resp = self.call(&id.id, req, ctx, HOOKS, &[403]).await?;
        if resp.status == 403 {
            return Err(protocol(
                "the hooks identity may not manage hooks here (403; workspace hooks need an owner): unmanaged, poll-only",
            ));
        }
        let h: WHook = parse_json(&resp, &path)?;
        let uid = norm_uuid(&h.uuid).ok_or_else(|| protocol("hook uuid"))?;
        if h.secret_set == Some(false) {
            return Err(protocol(
                "the host registered the hook without a secret; refusing an unsigned hook",
            ));
        }
        Ok(Subscription {
            id: format!("{}:hook:{uid}", self.id),
            host: self.id.clone(),
            host_sub_id: Some(uid),
            scope: scope.clone(),
            target_url: Some(target.url.clone()),
        })
    }

    pub(super) async fn subscription_health_inner(
        &self,
        id: &Identity,
        sub: &Subscription,
    ) -> Result<SubHealth, HostError> {
        self.require(&id.id, BbcRole::Hooks)?;
        if sub.host != self.id {
            return Err(protocol("subscription belongs to another host"));
        }
        let uid = sub
            .host_sub_id
            .as_deref()
            .and_then(norm_uuid)
            .ok_or_else(|| protocol("subscription has no bbc hook uuid"))?;
        let (base, _) = self.hook_base(&id.id, &sub.scope).await?;
        let ctx = RequestContext::Resource {
            identity: id.id.clone(),
            resource: ResourceRef::Subscription {
                host: self.id.clone(),
                id: sub.id.clone(),
            },
        };
        let path = format!("{base}/{}", encode(&uid));
        let r = self
            .call(&id.id, Request::get(path.clone()), ctx, HOOKS, &[403, 404])
            .await?;
        match r.status {
            404 => return Ok(SubHealth::Missing),
            403 => return Ok(SubHealth::Unmanaged),
            _ => {}
        }
        let h: WHook = parse_json(&r, &path)?;
        if norm_uuid(&h.uuid).as_deref() != Some(uid.as_str()) {
            return Err(protocol("hook uuid mismatch"));
        }
        if h.active != Some(true) {
            return Ok(SubHealth::Disabled { by_host: false });
        }
        if let Some(want) = &sub.target_url
            && h.url.as_ref() != Some(want)
        {
            return Ok(SubHealth::Degraded("hook points at another URL".into()));
        }
        if h.secret_set != Some(true) {
            // Deliveries would be unsigned [BC6]: the receiver rejects them.
            return Ok(SubHealth::Degraded("secret not set".into()));
        }
        let missing: Vec<&str> = self
            .events_for(&sub.scope)
            .into_iter()
            .filter(|e| !h.events.iter().any(|x| x == e))
            .collect();
        if !missing.is_empty() {
            return Ok(SubHealth::Degraded(format!(
                "hook lacks events {}",
                missing.join(", ")
            )));
        }
        // No delivery statistics API: recall is the only delivery signal.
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
            .note(header(d, "X-Request-UUID"));
        if d.truncated {
            return unparsed();
        }
        let Some(key) = header(d, "X-Event-Key").map(str::trim) else {
            return unparsed();
        };
        let Ok(w) = serde_json::from_slice::<WDelivery>(&d.body_prefix) else {
            return unparsed();
        };
        let repo = w
            .repository
            .as_ref()
            .and_then(|r| norm_uuid(&r.uuid))
            .and_then(|u| HostRepoId::new(u).ok());
        if key == "project:updated" {
            let Some(p) = w.project.as_ref().and_then(|p| norm_uuid(&p.uuid)) else {
                return unparsed();
            };
            let recs = self.recs.lock().expect("recs");
            let mut out: Vec<Hint> = recs
                .iter()
                .filter(|(_, r)| r.project.as_ref() == Some(&Some(p.clone())))
                .filter_map(|(u, _)| HostRepoId::new(u.clone()).ok())
                .map(|repo| Hint::RepoLifecycle { repo })
                .collect();
            // A repo whose project is not known yet (seeded after a
            // restart) may be in this project; so may a repo no listing has
            // reached. Poll everything rather than miss it.
            if out.is_empty() || recs.values().any(|r| r.project.is_none()) {
                out.extend(unparsed());
            }
            return out;
        }
        let Some(repo) = repo else {
            self.deliveries.lock().expect("deliveries").dropped += 1;
            return vec![];
        };
        if LIFECYCLE_EVENTS.contains(&key) {
            // A delete only schedules the get_repo + listing + guard path
            // (§21.3); it never deletes.
            vec![Hint::RepoLifecycle { repo }]
        } else {
            // `repo:push`, `pullrequest:*`, and any unknown key with a
            // repository: refs may have moved. Payload tips are ignored.
            vec![Hint::Refs { repo }]
        }
    }
}

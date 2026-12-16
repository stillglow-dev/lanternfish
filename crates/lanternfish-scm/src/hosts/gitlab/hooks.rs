//! System hooks as hints (GL§8). Run live against CE 19.6.2
//! (`docs/status/gitlab-live.md`); no daemon consumer yet.
//!
//! - **Scope**: `SubScope::System` only (administrators, self-managed,
//!   F21). Group and project hooks are not built.
//! - **Version**: signing tokens need GitLab 19.1 (F23, the conservative
//!   reading of "19.0 behind a default-on flag"). Below it, or when the
//!   version does not parse, `subscribe` refuses and `subscription_health`
//!   is `Unsupported`; the host runs poll-only.
//! - **Signature**: Standard Webhooks ([`verifier`], checked by
//!   [`crate::receiver::receive`]). A hook is never registered unsigned:
//!   the target secret must be a `whsec_` token of a 32-byte key, and a
//!   host answer without `signing_token_present = true` is refused. The
//!   plain-text `X-Gitlab-Token` scheme is not implemented (O7).
//! - **`parse_hint`** reads the event name and, per event, one documented
//!   id field ([GLX7], re-read 2026-12-02); nothing else in a payload is
//!   read into any state (S2). What hooks never report (visibility,
//!   archive, block, shares, expiry, pushes of more than three refs) is
//!   left to polling.

use crate::cred::Secret;
use crate::error::{HostError, RequestContext, ResourceRef};
use crate::host::{Delivery, Hint, Identity, ReceiverTarget, SubHealth, SubScope, Subscription};
use crate::http::{HeaderValue, Method, Request, origin_of};
use crate::model::{HostRepoId, UnixMillis};
use crate::receiver::{STANDARD_WEBHOOKS_TOLERANCE, Verifier, standard_webhooks_key};

use super::wire::{WHook, parse_id, parse_rfc3339};
use super::{F_API, GitLabHost, parse_json, protocol};

/// The first version whose hooks take a signing token (F23).
pub const MIN_HOOK_VERSION: (u32, u32) = (19, 1);

/// The event flags a lanternfish system hook needs, all `true`.
pub const HOOK_EVENT_FLAGS: [&str; 4] = [
    "push_events",
    "tag_push_events",
    "merge_requests_events",
    "repository_update_events",
];

/// The header every system-hook delivery carries ([GLX7]).
pub const SYSTEM_HOOK_EVENT: &str = "System Hook";

/// The receiver's verifier for a GitLab system hook: Standard Webhooks
/// with the default tolerance (GL§8.1).
pub fn verifier(signing_token: Secret) -> Verifier {
    Verifier::StandardWebhooks {
        secret: signing_token,
        tolerance: STANDARD_WEBHOOKS_TOLERANCE,
    }
}

/// Delivery counters (diagnostics only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HookStats {
    /// Verified deliveries of an event that yields no hint (unknown
    /// events, `group_create`, `user_create`, `key_*`, ...).
    pub ignored: u64,
    /// Verified deliveries answered with `Unparsed` (poll everything).
    pub unparsed: u64,
}

impl HookStats {
    fn bump(&mut self, hints: &[Hint]) {
        if hints.is_empty() {
            self.ignored += 1;
        } else if hints.iter().any(|h| matches!(h, Hint::Unparsed { .. })) {
            self.unparsed += 1;
        }
    }
}

fn header<'a>(d: &'a Delivery, name: &str) -> Option<&'a str> {
    d.headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// A positive integer id at `path` in `v`, else `None` (strings, floats,
/// zero and negatives do not count).
fn pos_id(v: &serde_json::Value, path: &[&str]) -> Option<i64> {
    path.iter()
        .try_fold(v, |v, k| v.get(*k))
        .and_then(serde_json::Value::as_i64)
        .filter(|i| *i > 0)
}

fn repo(id: i64) -> Option<HostRepoId> {
    HostRepoId::new(id.to_string()).ok()
}

/// The hint table of GL§8.3 over a parsed body. `None` means "verified
/// but not understood" (`Unparsed`); an empty vector means "nothing to do".
fn hints_for(v: &serde_json::Value) -> Option<Vec<Hint>> {
    let event = v
        .get("event_name")
        .and_then(serde_json::Value::as_str)
        .or_else(|| v.get("object_kind").and_then(serde_json::Value::as_str))?;
    let membership = |s: String| Hint::Membership { subject: s };
    Some(match event {
        "push" | "tag_push" | "repository_update" => {
            vec![Hint::Refs {
                repo: repo(pos_id(v, &["project_id"])?)?,
            }]
        }
        "merge_request" => {
            // The documented example carries both `project.id` and
            // `object_attributes.target_project_id` with different values
            // ([GLX7]); both are polled (a hint only schedules a poll).
            let mut ids: Vec<i64> = [
                pos_id(v, &["object_attributes", "target_project_id"]),
                pos_id(v, &["project", "id"]),
            ]
            .into_iter()
            .flatten()
            .collect();
            ids.dedup();
            if ids.is_empty() {
                return None;
            }
            ids.into_iter()
                .map(|i| repo(i).map(|repo| Hint::Refs { repo }))
                .collect::<Option<Vec<_>>>()?
        }
        "project_create" | "project_destroy" | "project_rename" | "project_transfer"
        | "project_update" => vec![Hint::RepoLifecycle {
            repo: repo(pos_id(v, &["project_id"])?)?,
        }],
        "user_add_to_team" | "user_remove_from_team" | "user_update_for_team" => vec![
            membership(format!("project:{}", pos_id(v, &["project_id"])?)),
            membership(format!("user:{}", pos_id(v, &["user_id"])?)),
        ],
        "user_add_to_group" | "user_remove_from_group" | "user_update_for_group" => vec![
            membership(format!("group:{}", pos_id(v, &["group_id"])?)),
            membership(format!("user:{}", pos_id(v, &["user_id"])?)),
        ],
        "group_destroy" | "group_rename" => {
            vec![membership(format!("group:{}", pos_id(v, &["group_id"])?))]
        }
        "user_destroy" | "user_rename" | "user_failed_login" => {
            vec![membership(format!("user:{}", pos_id(v, &["user_id"])?))]
        }
        // `group_create`, `user_create`, `key_*`, access requests,
        // subscription approvals and any event GitLab adds later: nothing.
        // Never `Unparsed`, which on a system hook means "every repo".
        _ => vec![],
    })
}

impl GitLabHost {
    /// Delivery counters since start.
    pub fn hook_stats(&self) -> HookStats {
        *self.hooks.lock().expect("hook stats")
    }

    /// Whether this host's version takes signing tokens. `Ok(false)` for
    /// an unparseable version.
    async fn hooks_supported(&self, iid: &crate::model::IdentityId) -> Result<bool, HostError> {
        Ok(matches!(self.version(iid).await?, Some((a, b, _)) if (a, b) >= MIN_HOOK_VERSION))
    }

    pub(super) async fn subscribe_inner(
        &self,
        id: &Identity,
        scope: &SubScope,
        target: &ReceiverTarget,
    ) -> Result<Subscription, HostError> {
        if *scope != SubScope::System {
            return Err(protocol("gitlab: system hooks only (GL§8.2)"));
        }
        let iid = &id.id;
        self.ident(iid)?;
        let origin = origin_of(&target.url)
            .ok_or_else(|| protocol("receiver URL must be http(s) without userinfo"))?;
        if !target.url.starts_with(&origin) {
            return Err(protocol("receiver URL must be http(s) without userinfo"));
        }
        let token = target
            .secret
            .as_ref()
            .ok_or_else(|| protocol("gitlab hooks need a signing token (never unsigned)"))?
            .resolve()
            .map_err(|e| protocol(format!("signing token: {e}")))?;
        if standard_webhooks_key(token.expose()).is_none() {
            return Err(protocol(
                "signing token must be whsec_ followed by base64 of exactly 32 bytes; refusing to register",
            ));
        }
        if !self.hooks_supported(iid).await? {
            return Err(protocol(format!(
                "gitlab hook signing needs GitLab {}.{} (F23); this host runs poll-only",
                MIN_HOOK_VERSION.0, MIN_HOOK_VERSION.1
            )));
        }
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let existing: Vec<WHook> = self
            .collect_offset(iid, "/api/v4/hooks", &ctx, F_API)
            .await?;
        let mine = existing
            .iter()
            .filter(|h| h.id > 0 && h.url.as_deref() == Some(target.url.as_str()))
            .map(|h| h.id)
            .min();
        let mut body = serde_json::json!({
            "url": target.url,
            "name": "lanternfish",
            "signing_token": token.expose(),
            "enable_ssl_verification": true,
        });
        for f in HOOK_EVENT_FLAGS {
            body[f] = serde_json::Value::Bool(true);
        }
        let (method, path) = match mine {
            Some(h) => (Method::Put, format!("/api/v4/hooks/{h}")),
            None => (Method::Post, "/api/v4/hooks".to_string()),
        };
        let mut req = Request::get(path.clone());
        req.method = method;
        req.headers.push((
            "Content-Type".into(),
            HeaderValue::plain("application/json"),
        ));
        req.body = Some(serde_json::to_vec(&body).map_err(|e| protocol(e.to_string()))?);
        let r = self.call(iid, req, ctx, F_API, None, &[]).await?;
        let h: WHook = parse_json(&r, "/api/v4/hooks")?;
        if h.id <= 0 || mine.is_some_and(|m| m != h.id) {
            return Err(protocol("hook id in the answer is not the one asked for"));
        }
        if h.url.as_deref() != Some(target.url.as_str()) {
            return Err(protocol("the host registered the hook for another URL"));
        }
        if h.signing_token_present != Some(true) {
            return Err(protocol(
                "the host registered the hook without a signing token; refusing an unsigned hook",
            ));
        }
        Ok(Subscription {
            id: format!("{}:system-hook:{}", self.id, h.id),
            host: self.id.clone(),
            host_sub_id: Some(h.id.to_string()),
            scope: SubScope::System,
            target_url: Some(target.url.clone()),
        })
    }

    pub(super) async fn subscription_health_inner(
        &self,
        id: &Identity,
        sub: &Subscription,
    ) -> Result<SubHealth, HostError> {
        if sub.host != self.id {
            return Err(protocol("subscription belongs to another host"));
        }
        if sub.scope != SubScope::System {
            return Err(protocol("gitlab: system hooks only (GL§8.2)"));
        }
        let iid = &id.id;
        self.ident(iid)?;
        let n = sub
            .host_sub_id
            .as_deref()
            .and_then(parse_id)
            .ok_or_else(|| protocol("subscription has no gitlab hook id"))?;
        if !self.hooks_supported(iid).await? {
            return Ok(SubHealth::Unsupported);
        }
        let ctx = RequestContext::Resource {
            identity: iid.clone(),
            resource: ResourceRef::Subscription {
                host: self.id.clone(),
                id: sub.id.clone(),
            },
        };
        let path = format!("/api/v4/hooks/{n}");
        let r = self
            .call(iid, Request::get(path.clone()), ctx, F_API, None, &[404])
            .await?;
        if r.status == 404 {
            return Ok(SubHealth::Missing);
        }
        let h: WHook = parse_json(&r, "/api/v4/hooks/:id")?;
        if h.id != n {
            return Err(protocol(format!("asked for hook {n}, got {}", h.id)));
        }
        let suspended = match &h.disabled_until {
            None | Some(serde_json::Value::Null) => false,
            // Unparseable: read as suspended (the reading that polls more).
            Some(v) => v
                .as_str()
                .and_then(parse_rfc3339)
                .is_none_or(|t| t > UnixMillis::now().0),
        };
        if suspended || h.alert_status.as_deref().is_some_and(|s| s != "executable") {
            return Ok(SubHealth::Disabled { by_host: true });
        }
        if let Some(want) = &sub.target_url
            && h.url.as_ref() != Some(want)
        {
            return Ok(SubHealth::Degraded("hook points at another URL".into()));
        }
        if h.signing_token_present != Some(true) {
            // Deliveries would be unsigned: the receiver rejects them.
            return Ok(SubHealth::Degraded("signing token not set".into()));
        }
        let flags = [
            h.push_events,
            h.tag_push_events,
            h.merge_requests_events,
            h.repository_update_events,
        ];
        let off: Vec<&str> = HOOK_EVENT_FLAGS
            .iter()
            .zip(flags)
            .filter(|(_, v)| *v != Some(true))
            .map(|(n, _)| *n)
            .collect();
        if !off.is_empty() {
            return Ok(SubHealth::Degraded(format!(
                "hook lacks events {}",
                off.join(", ")
            )));
        }
        Ok(SubHealth::Healthy)
    }

    pub(super) fn parse_hint_inner(&self, d: &Delivery) -> Vec<Hint> {
        let unparsed = vec![Hint::Unparsed {
            subscription: d.subscription.clone(),
        }];
        let out = if d.truncated
            || !header(d, "X-Gitlab-Event")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case(SYSTEM_HOOK_EVENT))
        {
            // Truncated, or not marked as a system hook although signed
            // with our key: poll everything rather than guess.
            unparsed
        } else {
            match serde_json::from_slice::<serde_json::Value>(&d.body_prefix)
                .ok()
                .filter(serde_json::Value::is_object)
                .and_then(|v| hints_for(&v))
            {
                Some(h) => h,
                None => unparsed,
            }
        };
        self.hooks.lock().expect("hook stats").bump(&out);
        out
    }
}

//! Service hooks: subscriptions, their health, and delivery parsing
//! (design §20.6, slice A6).
//!
//! - **One record, several host subscriptions.** `subscribe` takes a
//!   `SubScope::Project(guid)` and creates one Web Hooks subscription per
//!   event type ([`EVENTS`], plus [`PR_EVENTS`] when
//!   `AdoConfig::pr_events`). The record's `id` is
//!   `ado-project-<guid>` (so [`parse_hint`] is pure and survives a
//!   restart); `host_sub_id` holds the `event=guid` pairs, `;`-joined. A
//!   partial failure deletes what was created and fails.
//! - **Receiver auth** is HTTP Basic (`basicAuthUsername` /
//!   `basicAuthPassword`), which ADO documents for Web Hooks and which
//!   needs an https receiver [AD5]. The password is `ReceiverTarget.secret`
//!   (resolved here, never logged, never compared against what a GET
//!   returns, which may be masked); the user is `lf-` + the first 8
//!   characters of the URL's last segment. `httpHeaders` is never used:
//!   headers are "viewable by anyone who has access" [AD7]. The receiver
//!   checks both in constant time (`receiver::Verifier::BasicAuth`).
//! - **Health** is the worst state over the record's subscriptions
//!   (§20.6 table). No PUT: a disabled or missing subscription is
//!   re-created (delete every old id, 404 is fine, then create), which the
//!   design allows; [`HookTracker`] decides when to re-create and when to
//!   rescan (the gap rule).
//! - **`parse_hint`** reads `eventType`, the repo id and the project id
//!   only. Tips are never taken from a payload (S2). An event naming
//!   another project than the record's is dropped and counted; anything
//!   unparseable, or a truncated body, hints the whole project.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::error::{HostError, RequestContext, ResourceRef};
use crate::host::{Delivery, Hint, Identity, ReceiverTarget, SubHealth, SubScope, Subscription};
use crate::http::{HeaderValue, Method, Request};
use crate::model::{HostRepoId, IdentityId};

use super::client::Flags;
use super::wire::{self, WSubscription};
use super::{AdoHost, parse_json, protocol};

/// Event types every project subscribes to.
pub const EVENTS: [&str; 5] = [
    "git.push",
    "git.repo.created",
    "git.repo.deleted",
    "git.repo.renamed",
    "git.repo.statuschanged",
];
/// Added when a branch policy uses `open_pr_sources` [AD1].
pub const PR_EVENTS: [&str; 3] = [
    "git.pullrequest.created",
    "git.pullrequest.updated",
    "git.pullrequest.merged",
];

const SUB_PREFIX: &str = "ado-project-";
const DELIVERY_FAILED: &str = "delivery failed";

/// The record id for a project's subscriptions.
pub fn record_id(project: &str) -> String {
    format!("{SUB_PREFIX}{project}")
}

/// The project GUID of a record id.
pub fn record_project(id: &str) -> Option<String> {
    wire::guid(id.strip_prefix(SUB_PREFIX)?)
}

/// The Basic-auth user for a receiver URL: `lf-` + the first 8 characters
/// of its last path segment (the subscription token).
pub fn basic_user(url: &str) -> Option<String> {
    let seg = url.trim_end_matches('/').rsplit('/').next()?;
    let head: String = seg.chars().take(8).collect();
    (head.len() == 8
        && head
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then(|| format!("lf-{head}"))
}

fn split_ids(s: &str) -> Vec<(String, String)> {
    s.split(';')
        .filter_map(|p| p.split_once('='))
        .filter_map(|(e, g)| Some((e.to_string(), wire::guid(g)?)))
        .collect()
}

/// What the health loop should do after one observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookAction {
    None,
    /// Hint every repo of the project once (events may have been lost).
    Rescan,
    /// Re-create the subscriptions, then rescan.
    RecreateAndRescan,
    /// The sync identity may not manage subscriptions: poll only, alert.
    PollOnly,
}

/// The §20.6 gap rule over observed health, per record. Pure; the caller
/// feeds it each `subscription_health` answer.
#[derive(Debug, Default)]
pub struct HookTracker {
    last: BTreeMap<String, SubHealth>,
}

impl HookTracker {
    pub fn observe(&mut self, record: &str, h: &SubHealth) -> HookAction {
        let prev = self.last.insert(record.to_string(), h.clone());
        match h {
            SubHealth::Disabled { .. } | SubHealth::Missing => HookAction::RecreateAndRescan,
            SubHealth::Unmanaged | SubHealth::Unsupported => HookAction::PollOnly,
            // A failed delivery is evidence of a gap even if a different
            // event type was already quiet, or the previous window also lost events.
            SubHealth::Degraded(reason) if reason == DELIVERY_FAILED => HookAction::Rescan,
            SubHealth::Degraded(reason) => match prev {
                Some(SubHealth::Degraded(previous)) if &previous == reason => HookAction::None,
                _ => HookAction::Rescan,
            },
            SubHealth::Healthy => match prev {
                // Daemon start, or back from any other state.
                None => HookAction::Rescan,
                Some(SubHealth::Healthy) => HookAction::None,
                Some(_) => HookAction::Rescan,
            },
        }
    }
}

fn rank(h: &SubHealth) -> u8 {
    match h {
        SubHealth::Healthy => 0,
        SubHealth::Degraded(_) => 1,
        SubHealth::Disabled { .. } => 2,
        SubHealth::Missing => 3,
        SubHealth::Unsupported => 4,
        SubHealth::Unmanaged => 5,
    }
}

impl AdoHost {
    fn event_types(&self) -> Vec<&'static str> {
        let mut v: Vec<&'static str> = EVENTS.to_vec();
        if self.cfg.pr_events {
            v.extend(PR_EVENTS);
        }
        v
    }

    fn hook_context(&self, iid: &IdentityId, id: &str) -> RequestContext {
        RequestContext::Resource {
            identity: iid.clone(),
            resource: ResourceRef::Subscription {
                host: self.id.clone(),
                id: id.to_owned(),
            },
        }
    }

    async fn delete_sub(&self, iid: &crate::model::IdentityId, gid: &str) -> Result<(), HostError> {
        let ver = self.api_version(iid).await?.as_str();
        let path = self.url(&format!("/_apis/hooks/subscriptions/{gid}"), &[], ver);
        let req = Request {
            method: Method::Delete,
            path_and_query: path,
            headers: vec![],
            body: None,
        };
        match self
            .call(
                iid,
                "subscribe",
                req,
                self.hook_context(iid, gid),
                Flags::default(),
            )
            .await
        {
            Ok(_) | Err(HostError::ResourceGone { .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub(super) async fn subscribe_inner(
        &self,
        id: &Identity,
        scope: &SubScope,
        target: &ReceiverTarget,
    ) -> Result<Subscription, HostError> {
        let SubScope::Project(p) = scope else {
            return Err(protocol("Azure DevOps subscriptions are per project"));
        };
        let pid = wire::guid(p).ok_or_else(|| protocol("project id is not a GUID"))?;
        let url = &target.url;
        if !url.starts_with("https://")
            || crate::http::origin_of(url).is_none()
            || url.contains('?')
            || url.contains('#')
        {
            return Err(protocol(
                "an Azure DevOps receiver must be an https URL without userinfo or query (basic auth needs https [AD5])",
            ));
        }
        let user = basic_user(url).ok_or_else(|| {
            protocol("the receiver URL's last segment (the subscription token) is too short")
        })?;
        let password = target
            .secret
            .as_ref()
            .ok_or_else(|| protocol("an Azure DevOps hook needs a basic-auth secret"))?
            .resolve()
            .map_err(|e| protocol(format!("hook secret: {e}")))?;
        if password.expose().len() < 16 {
            return Err(protocol(
                "hook secret is empty or shorter than 16 bytes; refusing to register",
            ));
        }
        let ver = self.api_version(&id.id).await?.as_str();
        let mut created: Vec<(String, String)> = Vec::new();
        for ev in self.event_types() {
            let body = serde_json::json!({
                "publisherId": "tfs",
                "eventType": ev,
                "resourceVersion": "1.0",
                "consumerId": "webHooks",
                "consumerActionId": "httpRequest",
                "publisherInputs": {"projectId": pid},
                "consumerInputs": {
                    "url": url,
                    "basicAuthUsername": user,
                    "basicAuthPassword": password.expose(),
                    "resourceDetailsToSend": "minimal",
                },
            });
            let req = Request {
                method: Method::Post,
                path_and_query: self.url("/_apis/hooks/subscriptions", &[], ver),
                headers: vec![(
                    "Content-Type".into(),
                    HeaderValue::plain("application/json"),
                )],
                body: Some(serde_json::to_vec(&body).expect("json")),
            };
            let ctx = RequestContext::SyncIdentity {
                identity: id.id.clone(),
            };
            let r = self
                .call(&id.id, "subscribe", req, ctx, Flags::default())
                .await
                .and_then(|resp| parse_json::<WSubscription>(&resp, "/_apis/hooks/subscriptions"))
                .and_then(|w| {
                    wire::guid(&w.id).ok_or_else(|| protocol("subscription id is not a GUID"))
                });
            match r {
                Ok(g) => created.push((ev.to_string(), g)),
                Err(e) => {
                    for (_, g) in &created {
                        let _ = self.delete_sub(&id.id, g).await;
                    }
                    return Err(e);
                }
            }
        }
        Ok(Subscription {
            id: record_id(&pid),
            host: self.id.clone(),
            host_sub_id: Some(
                created
                    .iter()
                    .map(|(e, g)| format!("{e}={g}"))
                    .collect::<Vec<_>>()
                    .join(";"),
            ),
            scope: SubScope::Project(pid),
            target_url: Some(url.clone()),
        })
    }

    /// Delete every host subscription of a record (404 is fine).
    pub async fn unsubscribe(&self, id: &Identity, sub: &Subscription) -> Result<(), HostError> {
        for (_, g) in split_ids(sub.host_sub_id.as_deref().unwrap_or("")) {
            self.delete_sub(&id.id, &g).await?;
        }
        Ok(())
    }

    /// Re-create a record's subscriptions (old ids deleted first), and the
    /// rescan hints for its project.
    pub async fn recreate(
        &self,
        id: &Identity,
        sub: &Subscription,
        target: &ReceiverTarget,
    ) -> Result<(Subscription, Vec<Hint>), HostError> {
        self.unsubscribe(id, sub).await?;
        let s = self.subscribe_inner(id, &sub.scope, target).await?;
        let hints = self.project_hints(&sub.id);
        Ok((s, hints))
    }

    /// One hint per repo of the record's project, from the last listing;
    /// `Unparsed` (every repo the record covers) when none is known.
    pub fn project_hints(&self, record: &str) -> Vec<Hint> {
        let Some(pid) = record_project(record) else {
            return vec![Hint::Unparsed {
                subscription: record.to_string(),
            }];
        };
        let hints: Vec<Hint> = self
            .listing
            .lock()
            .expect("listing")
            .iter()
            .filter(|(_, p)| **p == pid)
            .filter_map(|(r, _)| HostRepoId::new(r.clone()).ok())
            .map(|repo| Hint::Refs { repo })
            .collect();
        if hints.is_empty() {
            vec![Hint::Unparsed {
                subscription: record.to_string(),
            }]
        } else {
            hints
        }
    }

    pub(super) async fn subscription_health_inner(
        &self,
        id: &Identity,
        sub: &Subscription,
    ) -> Result<SubHealth, HostError> {
        let ids = split_ids(sub.host_sub_id.as_deref().unwrap_or(""));
        if ids.is_empty() {
            return Ok(SubHealth::Missing);
        }
        let want = self.event_types();
        if want.iter().any(|e| !ids.iter().any(|(x, _)| x == e)) {
            // An event type the policy now needs is not subscribed.
            return Ok(SubHealth::Missing);
        }
        let ver = self.api_version(&id.id).await?.as_str();
        let mut worst = SubHealth::Healthy;
        let mut enabled = BTreeSet::new();
        for (ev, g) in ids {
            let path = self.url(&format!("/_apis/hooks/subscriptions/{g}"), &[], ver);
            let status = self
                .call(
                    &id.id,
                    "subscription_health",
                    Request::get(path),
                    self.hook_context(&id.id, &g),
                    Flags::default(),
                )
                .await;
            let h = match status {
                Err(HostError::PermsUnreadable { .. }) => SubHealth::Unmanaged,
                Err(HostError::ResourceGone { .. }) => SubHealth::Missing,
                Err(error) => return Err(error),
                Ok(resp) => {
                    let w: WSubscription = parse_json(&resp, "/_apis/hooks/subscriptions/{id}")?;
                    if wire::guid(&w.id).as_deref() != Some(g.as_str())
                        || w.event_type.as_deref().is_some_and(|e| e != ev)
                    {
                        SubHealth::Missing
                    } else {
                        match w.status.as_deref() {
                            Some("enabled") => {
                                enabled.insert(g);
                                SubHealth::Healthy
                            }
                            Some("onProbation") => SubHealth::Degraded("probation".into()),
                            Some("disabledByUser") => SubHealth::Disabled { by_host: false },
                            Some(
                                "disabledBySystem"
                                | "disabledByInactiveIdentity"
                                | "disabledByInputs",
                            ) => SubHealth::Disabled { by_host: true },
                            _ => SubHealth::Degraded("unknown status".into()),
                        }
                    }
                }
            };
            if rank(&h) > rank(&worst) {
                worst = h;
            }
        }
        if enabled.is_empty() || !matches!(worst, SubHealth::Healthy | SubHealth::Degraded(_)) {
            return Ok(worst);
        }
        let history = self.delivery_health(&id.id, &sub.id, &enabled, ver).await?;
        // A missed delivery calls for a new scan even while another
        // subscription stays on probation across successive polls.
        if matches!(&history, SubHealth::Degraded(reason) if reason == DELIVERY_FAILED)
            || rank(&history) > rank(&worst)
        {
            Ok(history)
        } else {
            Ok(worst)
        }
    }

    /// Request one hour of counts for the record's event subscriptions.
    /// A later success in the same window does not erase a missed delivery.
    async fn delivery_health(
        &self,
        iid: &IdentityId,
        record: &str,
        ids: &BTreeSet<String>,
        ver: &str,
    ) -> Result<SubHealth, HostError> {
        use lanternfish_core::time::rfc3339;
        let end = SystemTime::now();
        let start = end
            .checked_sub(Duration::from_secs(3600))
            .unwrap_or(UNIX_EPOCH);
        let body = serde_json::json!({"includeDetails":false, "subscriptionIds":ids,
            "minCreatedDate":rfc3339(start), "maxCreatedDate":rfc3339(end)});
        let endpoint = "/_apis/hooks/notificationsquery";
        let req = Request {
            method: Method::Post,
            path_and_query: self.url(endpoint, &[], ver),
            headers: vec![(
                "Content-Type".into(),
                HeaderValue::plain("application/json"),
            )],
            body: Some(serde_json::to_vec(&body).expect("json")),
        };
        let resp = match self
            .call(
                iid,
                "subscription_health",
                req,
                self.hook_context(iid, record),
                Flags::default(),
            )
            .await
        {
            Ok(resp) => resp,
            Err(HostError::PermsUnreadable { .. }) => return Ok(SubHealth::Unmanaged),
            Err(HostError::ResourceGone { .. }) => {
                return Err(protocol("hook delivery history is unavailable"));
            }
            Err(e) => return Err(e),
        };
        let query: wire::WNotificationsQuery = parse_json(&resp, endpoint)?;
        let mut seen = BTreeSet::new();
        let mut successes = 0;
        let mut failed = false;
        for sub in query.summary {
            let id = wire::guid(&sub.subscription_id)
                .ok_or_else(|| protocol("invalid hook summary subscription id"))?;
            if !ids.contains(&id) || !seen.insert(id) {
                return Err(protocol("unexpected hook summary subscription"));
            }
            let mut delivered = false;
            for count in sub.results {
                match count.result.as_str() {
                    "succeeded" => delivered |= count.notification_count > 0,
                    "failed" => failed |= count.notification_count > 0,
                    "filtered" | "pending" => {}
                    _ => return Err(protocol("unknown hook notification result")),
                }
            }
            successes += usize::from(delivered);
        }
        if failed {
            Ok(SubHealth::Degraded(DELIVERY_FAILED.into()))
        } else if successes != ids.len() {
            Ok(SubHealth::Degraded("no recent delivery".into()))
        } else {
            Ok(SubHealth::Healthy)
        }
    }

    /// Parse a verified delivery (module docs). Pure.
    pub(super) fn parse_hint_inner(&self, d: &Delivery) -> Vec<Hint> {
        let whole = || {
            vec![Hint::Unparsed {
                subscription: d.subscription.clone(),
            }]
        };
        let Some(pid) = record_project(&d.subscription) else {
            return whole();
        };
        if d.truncated {
            return whole();
        }
        let Ok(v) = serde_json::from_slice::<Value>(&d.body_prefix) else {
            return whole();
        };
        let ev = v.get("eventType").and_then(Value::as_str).unwrap_or("");
        let res = v.get("resource");
        let repo = res.and_then(|r| r.get("repository"));
        let repo_id = repo
            .and_then(|r| r.get("id"))
            .and_then(Value::as_str)
            .and_then(wire::guid);
        let payload_project = repo
            .and_then(|r| r.get("project"))
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .or_else(|| {
                v.get("resourceContainers")
                    .and_then(|c| c.get("project"))
                    .and_then(|p| p.get("id"))
                    .and_then(Value::as_str)
            })
            .and_then(wire::guid);
        if let Some(pp) = &payload_project
            && pp != &pid
        {
            self.cross_project_events.fetch_add(1, Ordering::Relaxed);
            return Vec::new();
        }
        let Some(repo) = repo_id.and_then(|r| HostRepoId::new(r).ok()) else {
            return whole();
        };
        match ev {
            "git.push"
            | "git.pullrequest.created"
            | "git.pullrequest.updated"
            | "git.pullrequest.merged" => vec![Hint::Refs { repo }],
            e if e.starts_with("git.repo.") => vec![Hint::RepoLifecycle { repo }],
            _ => whole(),
        }
    }

    /// Events dropped because they named another project.
    pub fn cross_project_events(&self) -> u64 {
        self.cross_project_events.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_ids_round_trip() {
        let p = "00000000-0000-0000-0001-00000000000A";
        assert_eq!(
            record_project(&record_id(&p.to_ascii_lowercase())).as_deref(),
            Some("00000000-0000-0000-0001-00000000000a")
        );
        assert_eq!(record_project("ado-project-../x"), None);
        assert_eq!(record_project("other"), None);
    }

    #[test]
    fn basic_user_from_token() {
        assert_eq!(
            basic_user("https://lf.example.test/hooks/ado-prod/AbCdEfGh1234").as_deref(),
            Some("lf-AbCdEfGh")
        );
        assert_eq!(basic_user("https://lf.example.test/x/short"), None);
        assert_eq!(basic_user("https://lf.example.test/x/ab%2Fcdefgh"), None);
    }

    #[test]
    fn tracker_gap_rule() {
        let mut t = HookTracker::default();
        let r = "ado-project-x";
        // Daemon start: rescan once.
        assert_eq!(t.observe(r, &SubHealth::Healthy), HookAction::Rescan);
        assert_eq!(t.observe(r, &SubHealth::Healthy), HookAction::None);
        // Probation: events dropped, rescan once on entry.
        let p = SubHealth::Degraded("probation".into());
        assert_eq!(t.observe(r, &p), HookAction::Rescan);
        assert_eq!(t.observe(r, &p), HookAction::None);
        // Disabled by the system: re-create and rescan.
        assert_eq!(
            t.observe(r, &SubHealth::Disabled { by_host: true }),
            HookAction::RecreateAndRescan
        );
        // Back to healthy after re-creation: rescan the gap.
        assert_eq!(t.observe(r, &SubHealth::Healthy), HookAction::Rescan);
        assert_eq!(
            t.observe(r, &SubHealth::Missing),
            HookAction::RecreateAndRescan
        );
        assert_eq!(t.observe(r, &SubHealth::Unmanaged), HookAction::PollOnly);
    }
}

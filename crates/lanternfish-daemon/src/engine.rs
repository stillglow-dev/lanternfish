//! Inventory and the permission engine of API hosts (design `e2e.md`
//! §4.6; SCM slice 9, scoped to Gitea/Forgejo and Gerrit).
//!
//! One round per host loop, on the host's own thread and store connection:
//!
//! - **Inventory.** A complete paged listing through the adapter. Every
//!   listed repo is upserted (a new one arrives `pending`, S1). A repo
//!   that two consecutive listings no longer name is `gone` (one listing
//!   can miss a repo: page-number paging shifts when an earlier repo is
//!   deleted mid-listing), unless that would be more than the guard's
//!   mass-deny threshold, in which case nothing is marked and the round
//!   is logged (a shrunken listing is never trusted wholesale). A failed
//!   listing changes nothing. A `gone` repo that is listed again is
//!   revived by the caller ([`crate::sync::revive`]).
//! - **Repo sweep.** Every stored repo's snapshot is read first, then the
//!   whole sweep is assessed by the fleet guard (removed grants against the
//!   current snapshots), then committed. A sweep is finished (the host's
//!   permission freshness, D4) only when every repo answered.
//! - **User sync.** The principals' linked accounts (the config's links:
//!   all linked principals, a superset of the design's active set) get a
//!   user-centric snapshot each user round, assessed and committed the same
//!   way.
//!
//! **Gitea accounts.** The adapter names accounts by login (grants and
//! `Sudo`); logins can be renamed and reused. Links hold the immutable
//! numeric id, so every snapshot is translated: a login maps to its id
//! through the site-admin user listing, read before and again after a repo
//! sweep (only pairs both agree on count), and a user snapshot is kept only
//! if reading the account as itself afterwards still answers that id. A login
//! with no id is dropped from the snapshot, which is then incomplete
//! (an under-grant, disclosed).
//!
//! **Gerrit.** Grants come only from user probes (§4.7 amendment). Each
//! repo round feeds [`MirrorRefs`] from the store's tips (the same tips the
//! tag classes are checked against, SCMst §1.2), derives every project's
//! structure and commits it with `apply_structure`; user probes then run
//! against committed structures only.
//!
//! **GitHub**, **GitLab** and **Bitbucket Cloud** have their own rounds in
//! [`crate::github`], [`crate::gitlab`] and [`crate::bbc`].
//!
//! Host errors are logged and retried next round; store errors end the
//! loop (the daemon exits, E7).

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use anyhow::Result;
use lanternfish_scm::error::{ErrorClass, HostError};
use lanternfish_scm::fetch::mirror_dir;
use lanternfish_scm::guard::{Assessment, GuardConfig, SweepObservation, assess};
use lanternfish_scm::host::{CodeHost, UserCredHandle};
use lanternfish_scm::hosts::gerrit::{GerritHost, MirrorRefs, StructureHold, apply_structure};
use lanternfish_scm::hosts::gitea::{GiteaHost, SiteAccounts};
use lanternfish_scm::model::{
    Grant, HostAccount, LossReason, PermSnapshot, RepoKey, SnapshotScope, Subject, UnixMillis,
};
use lanternfish_scm::store::StructureHoldCause;
use lanternfish_scm::store::{RepoState, Store, StoreError};
use serde_json::Value;

use crate::config::LogLevel;
use crate::log;
use crate::sync::{Adapter, HostSync, IDENTITY};

/// Loss reason: a Gitea login the site listing has no id for.
pub const GITEA_ACCOUNT_UNMAPPED: &str = "gitea_account_unmapped";

// Bitbucket Cloud lives in [`crate::bbc`]; its public paths are kept here.
pub use crate::bbc::{
    BBC_TARGETED_MAX, BBC_USER_DENY, BBC_USER_TOKEN_REMOVED, bbc_moves, bbc_pins, bbc_record_pins,
    bbc_retract_tokenless, bbc_seed, bbc_tokenless_top_up,
};

/// Drive an adapter future to completion on this thread. The REST
/// transport is blocking, so its futures are ready on the first poll; the
/// loop only covers a future that is not.
pub fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub(crate) fn warn(hs: &HostSync, event: &str, fields: &[(&str, Value)]) {
    let mut f = vec![("host", Value::from(hs.id().as_str()))];
    f.extend(fields.iter().cloned());
    log::event(LogLevel::Warn, "sync", event, &f);
}

pub(crate) fn info(hs: &HostSync, event: &str, fields: &[(&str, Value)]) {
    let mut f = vec![("host", Value::from(hs.id().as_str()))];
    f.extend(fields.iter().cloned());
    log::event(LogLevel::Info, "sync", event, &f);
}

/// Inventory of an API host (module docs). `Ok(None)`: the listing failed
/// (logged; nothing changed). `unlisted` carries the live repos the
/// previous listing missed, across calls; only a repo missed twice in a
/// row is marked `gone`.
///
/// Unmetered: the sync loop calls [`inventory_metered`]; this form is for
/// tests and tools that hold no budget.
pub fn inventory(
    store: &mut Store,
    hs: &HostSync,
    now: UnixMillis,
    unlisted: &mut BTreeSet<RepoKey>,
) -> Result<Option<Vec<RepoKey>>> {
    inventory_with(store, hs, now, unlisted, None)
}

/// The longest an inventory listing waits for budget room in one round
/// (the listing runs on the loop's thread, before the round's reconciles).
pub const INVENTORY_WAIT_MAX: Duration = Duration::from_secs(60);

/// [`inventory`] with every Bitbucket Cloud listing call charged to the
/// loop's `budget` before it is sent (R112, audit A7), on `Tier::Meta`:
/// the workspace uuid lookup, every page and R111's page re-read, each
/// through the adapter's per-call gate (R115 (a)), so the listing never
/// spends past the bucket's limit. A call the gate did not cover would be
/// recorded after it, as a correction, so metered use equals what was
/// sent. A paused bucket, or no room within [`INVENTORY_WAIT_MAX`], defers
/// the listing (`inventory_deferred`): nothing is committed and no repo
/// counts as missed. Other hosts are not metered here (their adapters
/// meter themselves, or have no shared allowance).
///
/// Review L3: before page 1, room for as many calls as the last complete
/// listing sent is charged at once, so a nearly full bucket defers the
/// listing before it sends anything, rather than spending pages it then
/// throws away and starting again at page 1 the next round. The budget
/// is saved after every page (review M1).
pub fn inventory_metered(
    store: &mut Store,
    hs: &HostSync,
    now: UnixMillis,
    unlisted: &mut BTreeSet<RepoKey>,
    budget: &mut lanternfish_scm::cost::Budget,
    stop: &std::sync::atomic::AtomicBool,
    saved: &mut crate::sync::SavedBudget,
) -> Result<Option<Vec<RepoKey>>> {
    inventory_with(store, hs, now, unlisted, Some((budget, stop, saved)))
}

/// R132: Bitbucket Cloud's inventory is its own source of the host-wide
/// `undiscovered` flag, evaluated at each attempt. A repository created in
/// a workspace the inventory cannot list is never stored, and one with no
/// permission row gives R154 no hint, so only the inventory's own outcome
/// can disclose it:
/// - the flag's inventory source is set from the process's first attempt
///   (startup counts as unlisted), and at the end of any attempt that did
///   not list every configured workspace (a failed workspace, a whole
///   failure, a deferral, a refusal, or any error);
/// - it is cleared at the end of an attempt that listed every workspace.
///
/// So what is undisclosed is the ordinary discovery lag of one round.
/// Host-wide: the same clause for every principal; only the log names the
/// workspaces.
fn inventory_with(
    store: &mut Store,
    hs: &HostSync,
    now: UnixMillis,
    unlisted: &mut BTreeSet<RepoKey>,
    meter: Option<(
        &mut lanternfish_scm::cost::Budget,
        &std::sync::atomic::AtomicBool,
        &mut crate::sync::SavedBudget,
    )>,
) -> Result<Option<Vec<RepoKey>>> {
    let Adapter::Bbc(s) = &hs.adapter else {
        return inventory_attempt(store, hs, now, unlisted, meter);
    };
    // No workspace counts as listed until this attempt ends in a listing,
    // whatever path it leaves by.
    if s.inventory_began() {
        inventory_source(store, hs, &s.inventory_unlisted())?;
    }
    let r = inventory_attempt(store, hs, now, unlisted, meter);
    let set = inventory_source(store, hs, &s.inventory_unlisted());
    match (r, set) {
        (Err(e), Err(f)) => {
            warn(
                hs,
                "inventory_undiscovered_unrecorded",
                &[("error", Value::from(f.to_string()))],
            );
            Err(e)
        }
        (r, set) => {
            set?;
            r
        }
    }
}

/// R132: the sync role starts a host: until its first listing of every
/// workspace, every workspace counts as unlisted, so the inventory's
/// source of the flag is set now, before the credential check or any
/// throttle wait (a repository created while the daemon was down is not
/// stored yet). A no-op for other hosts. [`inventory_with`] sets it again
/// as the first attempt begins (a backstop for callers that skip this).
pub fn bbc_inventory_startup(store: &mut Store, hs: &HostSync) -> Result<()> {
    match &hs.adapter {
        Adapter::Bbc(s) => inventory_source(store, hs, &s.inventory_unlisted()),
        _ => Ok(()),
    }
}

/// R132: record the inventory's source of the `undiscovered` flag from the
/// workspaces the latest attempt left unlisted (log at warn when it sets,
/// at info when it clears; the log may name them, answers never do).
fn inventory_source(store: &mut Store, hs: &HostSync, unlisted: &BTreeSet<String>) -> Result<()> {
    let on = !unlisted.is_empty();
    if store.set_undiscovered_inventory(hs.id(), on, UnixMillis::now())? {
        if on {
            let ws: Vec<Value> = unlisted.iter().map(|w| Value::from(w.as_str())).collect();
            warn(
                hs,
                "inventory_undiscovered",
                &[
                    ("workspaces", Value::from(ws)),
                    (
                        "action",
                        Value::from(
                            "the inventory has not listed every workspace: answers say \
                             repositories may be missing until it does; see \
                             inventory_workspace_failed, inventory_failed and inventory_deferred",
                        ),
                    ),
                ],
            );
        } else {
            info(hs, "inventory_undiscovered_cleared", &[]);
        }
    }
    Ok(())
}

fn inventory_attempt(
    store: &mut Store,
    hs: &HostSync,
    now: UnixMillis,
    unlisted: &mut BTreeSet<RepoKey>,
    meter: Option<(
        &mut lanternfish_scm::cost::Budget,
        &std::sync::atomic::AtomicBool,
        &mut crate::sync::SavedBudget,
    )>,
) -> Result<Option<Vec<RepoKey>>> {
    let host = hs.host();
    if !bbc_pins(store, hs, now)? {
        return Ok(None);
    }
    let mut meter = match (&hs.adapter, meter) {
        (Adapter::Bbc(s), Some((budget, stop, saved))) => Some((
            &**s,
            budget,
            crate::gate::BudgetGate::new(stop, INVENTORY_WAIT_MAX),
            s.cost(&lanternfish_scm::host::Op::ListRepos),
            saved,
        )),
        _ => None,
    };
    // R83 §3.1: a listing confirms what it saw as of its start, with each
    // repo's last poll as the store held it then.
    let confirm = if crate::sync::confirms_by_listing(&hs.adapter) {
        let polls = store
            .schedule_rows_for_host(hs.id())?
            .into_iter()
            .map(|r| (r.repo, r.last_poll_at))
            .collect();
        // Review L-4: and the URL each poll was taken at, from the same
        // function the completion and the reconciler use.
        let urls = store
            .repos_for_host(hs.id())?
            .into_iter()
            .filter_map(|rec| {
                let r = host
                    .git_remote(&lanternfish_scm::reconcile::meta_of(&rec), &hs.identity)
                    .ok()?;
                Some((rec.key, r.url))
            })
            .collect();
        Some(hs.confirmations.start(polls, urls))
    } else {
        None
    };
    let mut metas = Vec::new();
    let mut page = None;
    // R110 (audit A3): workspaces whose listing failed on their own; the
    // others are still listed. Their stored repos are left as they are.
    let mut failed_ws: Vec<String> = Vec::new();
    // Calls charged and not yet sent (review L3), and calls sent.
    let (mut credit, mut sent_total) = (0u64, 0u64);
    let mut first_page = true;
    loop {
        let got = match meter.as_mut() {
            Some((s, budget, gate, cost, saved)) => {
                let bucket = cost.0[0].0.clone();
                let before = s.calls_sent(&bucket);
                // Before page 1: the last complete listing's calls, at once.
                let last = s.listing_calls.load(std::sync::atomic::Ordering::Relaxed);
                let mut want = if first_page && last > 1 { last } else { 1 };
                first_page = false;
                let mut refused: Option<crate::gate::GateStop> = None;
                let mut gated = 0u64;
                // R115 (a), R112 review L5: every call the page sends (the
                // workspace lookup, the page, R111's re-read) is charged
                // before it goes out, from the credit first.
                let got = {
                    let host = &s.host;
                    let budget = &mut **budget;
                    let mut charge = || {
                        if credit == 0 {
                            let c = lanternfish_scm::cost::Cost(
                                cost.0
                                    .iter()
                                    .map(|(b, a)| (b.clone(), a * want as f64))
                                    .collect(),
                            );
                            match gate.charge(
                                budget,
                                lanternfish_scm::cost::Tier::Meta,
                                &c,
                                &mut |b| crate::gate::absorb_bbc(host, b),
                            ) {
                                Ok(()) => {
                                    // The gate clamps a charge to the
                                    // bucket's limit: the credit is the
                                    // calls actually charged (R112 re-read
                                    // N1).
                                    let (b, a) = &cost.0[0];
                                    credit = match budget.limit(b) {
                                        Some(l) if *a > 0.0 => want.min((l / a).floor() as u64),
                                        _ => want,
                                    }
                                    .max(1);
                                    want = 1;
                                }
                                Err(why) => {
                                    refused = Some(why);
                                    return Err(HostError::Throttled {
                                        retry_after: None,
                                        bucket: lanternfish_scm::cost::BucketId("budget".into()),
                                    });
                                }
                            }
                        }
                        credit -= 1;
                        gated += 1;
                        Ok(())
                    };
                    block_on(host.list_repos_gated(&hs.identity, page.clone(), &mut charge))
                };
                let sent = s.calls_sent(&bucket).saturating_sub(before);
                sent_total += sent;
                // A correction only: every call this page sent was charged
                // by the gate above, so nothing is recorded here unless the
                // adapter sent one it did not gate.
                crate::gate::BudgetGate::true_up(
                    budget,
                    lanternfish_scm::cost::Tier::Meta,
                    cost,
                    gated,
                    sent,
                );
                crate::gate::absorb_bbc(&s.host, budget);
                crate::sync::save_budget(store, hs.id(), budget, saved, UnixMillis::now())?;
                if let Some(why) = refused {
                    // Deferred, not failed: what was sent is charged, and
                    // nothing is committed, so no repo is missed.
                    bbc_record_pins(store, hs, now, None)?;
                    let mut fields = vec![
                        ("reason", Value::from(why.as_str())),
                        ("listed_so_far", Value::from(metas.len())),
                    ];
                    if let crate::gate::GateStop::Refused(e) = &why {
                        fields.push(("error", Value::from(e.as_str())));
                    }
                    warn(hs, "inventory_deferred", &fields);
                    return Ok(None);
                }
                got
            }
            None => block_on(host.list_repos(&hs.identity, page.clone())),
        };
        match got {
            Ok(p) => {
                metas.extend(p.items);
                match p.next {
                    Some(n) => page = Some(n),
                    None => break,
                }
            }
            Err(e) => {
                if let Adapter::Bbc(s) = &hs.adapter
                    && let Some(skip) = s.take_listing_skip()
                {
                    warn(
                        hs,
                        "inventory_workspace_failed",
                        &[
                            ("workspace", Value::from(skip.workspace.as_str())),
                            ("error", Value::from(e.to_string())),
                        ],
                    );
                    // Rows its earlier pages gave are dropped too: only a
                    // workspace whose listing completed is upserted, so the
                    // store keeps a failed one as it was. The adapter has
                    // read those pages and keeps what they showed; a move
                    // seen there only queues a retarget (R110 review LOW-1).
                    let prefix =
                        format!("{}/{}/", hs.id().as_str(), skip.workspace).to_ascii_lowercase();
                    metas.retain(|m: &lanternfish_scm::model::RepoMeta| {
                        !m.repo_id.to_ascii_lowercase().starts_with(&prefix)
                    });
                    failed_ws.push(skip.workspace);
                    match skip.next {
                        Some(n) => {
                            page = Some(n);
                            continue;
                        }
                        None => break,
                    }
                }
                bbc_record_pins(store, hs, now, None)?;
                let mut fields = vec![("error", Value::from(e.to_string()))];
                if let Some(role) = crate::bbc::inventory_failed(hs, &e) {
                    // R78 (S1): name the refused token.
                    fields.push(("identity_role", Value::from(role)));
                }
                warn(hs, "inventory_failed", &fields);
                return Ok(None);
            }
        }
    }
    let partial = !failed_ws.is_empty();
    if let Adapter::Bbc(s) = &hs.adapter
        && partial
        && failed_ws.len() >= s.workspace_count()
    {
        // No workspace was listed: the listing failed as a whole.
        bbc_record_pins(store, hs, now, None)?;
        warn(
            hs,
            "inventory_failed",
            &[("error", Value::from("every workspace's listing failed"))],
        );
        return Ok(None);
    }
    if let Some((s, ..)) = &meter
        && !partial
    {
        // Complete: the next listing reserves this many calls up front.
        s.listing_calls
            .store(sent_total, std::sync::atomic::Ordering::Relaxed);
    }
    if !crate::bbc::record_pins(store, hs, now, Some(&metas), &failed_ws)? {
        return Ok(None);
    }
    let mut keys = Vec::with_capacity(metas.len());
    for mut m in metas {
        if m.key.host != *hs.id() {
            warn(hs, "inventory_foreign_repo", &[]);
            continue;
        }
        if m.default_branch.is_none()
            && let Some(rec) = store.repo(&m.key)?
        {
            m.default_branch = rec.default_branch;
        }
        if matches!(hs.adapter, Adapter::Bbc(_)) {
            // R110 (audit A1): a workspace move resets with the location.
            let host = hs.id().clone();
            store.upsert_repo_resetting(&m, now, &|a, b| {
                crate::bbc::bbc_workspace_moved(&host, a, b)
            })?;
        } else {
            store.upsert_repo(&m, now)?;
        }
        keys.push(m.key);
    }
    if let Adapter::Bbc(s) = &hs.adapter {
        // R132: this attempt listed every workspace but these
        // ([`inventory_with`] sets the flag's inventory source from them).
        s.inventory_listed(&failed_ws);
    }
    if partial {
        // R110 (audit A3): not every workspace was listed, so nothing is
        // missed this time (`unlisted` is kept for the next complete
        // listing), and no location is confirmed.
        return Ok(Some(keys));
    }
    // R74 Track A F7: every workspace answered the inventory token.
    crate::bbc::inventory_worked(hs);
    let listed: BTreeSet<&RepoKey> = keys.iter().collect();
    let stored = store.repos_for_host(hs.id())?;
    let live: Vec<_> = stored
        .iter()
        .filter(|r| r.state != RepoState::Gone)
        .collect();
    let missing: Vec<_> = live.iter().filter(|r| !listed.contains(&r.key)).collect();
    let confirmed = confirm_missing(unlisted, missing.iter().map(|r| r.key.clone()));
    let missing: Vec<_> = missing
        .into_iter()
        .filter(|r| confirmed.contains(&r.key))
        .collect();
    if !missing.is_empty() {
        let a = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: live.len() as u64,
                deny_transitions: missing.len() as u64,
                ..Default::default()
            },
        );
        if a.is_suspect() {
            warn(
                hs,
                "inventory_suspect",
                &[("missing", Value::from(missing.len()))],
            );
        } else {
            let mut gone = BTreeSet::new();
            for r in missing {
                store.set_repo_state(&r.key, RepoState::Gone, "not in the host listing", now)?;
                unlisted.remove(&r.key);
                gone.insert(r.key.repo.as_str().to_string());
            }
            if let Adapter::Bbc(s) = &hs.adapter {
                // R142 final pass A: the next permission round forgets
                // these repos in the adapter (`bbc::round`), so the rows
                // that still name them are discovery hints; seeded as
                // already hinted (fixes LOW-1), the first finished pass
                // naming one discloses it.
                crate::bbc::seed_gone_hints(store, s, hs, gone)?;
            }
        }
    }
    if let Some(start) = confirm {
        // Complete and successful: replace the confirmations whole. The
        // URL is the one the reconciler will use (`git_remote` of the
        // stored record), so a confirmation is only for that URL.
        let mut listed = Vec::with_capacity(keys.len());
        for k in &keys {
            let Some(rec) = store.repo(k)? else { continue };
            if let Ok(r) = host.git_remote(&lanternfish_scm::reconcile::meta_of(&rec), &hs.identity)
            {
                listed.push((k.clone(), r.url));
            }
        }
        hs.confirmations.complete(start, listed);
    }
    Ok(Some(keys))
}

/// Of the repos one listing missed (`now`), those the previous listing
/// missed too; `unlisted` becomes `now`.
pub fn confirm_missing(
    unlisted: &mut BTreeSet<RepoKey>,
    now: impl IntoIterator<Item = RepoKey>,
) -> BTreeSet<RepoKey> {
    let before = std::mem::take(unlisted);
    unlisted.extend(now);
    unlisted.intersection(&before).cloned().collect()
}

/// One permission round of an API host. `budget` is the sync loop's (the
/// reconciler's): a round that meters its REST calls charges it. `stop` is
/// the daemon's shutdown flag; the ADO round (the one that can wait
/// minutes on throttling), the GitHub rotation, the GitLab round and the
/// Bitbucket Cloud round look at it.
pub fn perm_round(
    store: &mut Store,
    hs: &HostSync,
    repo_due: bool,
    user_due: bool,
    budget: &mut lanternfish_scm::cost::Budget,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    perm_round_saving(
        store,
        hs,
        repo_due,
        user_due,
        budget,
        stop,
        &mut Default::default(),
    )
}

/// [`perm_round`] for the sync loop: the Bitbucket Cloud round saves
/// `budget` into the store as it charges (R112 review M1), with `saved`
/// the loop's record of what it last wrote.
pub fn perm_round_saving(
    store: &mut Store,
    hs: &HostSync,
    repo_due: bool,
    user_due: bool,
    budget: &mut lanternfish_scm::cost::Budget,
    stop: &std::sync::atomic::AtomicBool,
    saved: &mut crate::sync::SavedBudget,
) -> Result<()> {
    match &hs.adapter {
        Adapter::Plain(_) => Ok(()),
        Adapter::Gitea(h) => gitea_round(store, hs, h, repo_due, user_due),
        Adapter::Gerrit { host, refs } => gerrit_round(store, hs, host, refs, repo_due, user_due),
        Adapter::Ado(h) => crate::ado::round(store, hs, h, repo_due, budget, stop),
        Adapter::Bbc(s) => crate::bbc::round(store, hs, s, repo_due, user_due, budget, stop, saved),
        Adapter::GitHub(g) => crate::github::round(store, hs, g, repo_due, user_due, budget, stop),
        Adapter::GitLab(s) => crate::gitlab::round(store, hs, s, repo_due, user_due, budget, stop),
    }
}

/// Grants of the current snapshot of `s.scope` that `s` drops. A repo
/// scope's pending deny keys are left out (R115, M3): a suspect batch
/// already reported them, and counting them again would trip the guard at
/// every read of a genuine revocation, so it could never be confirmed.
fn removed(store: &Store, s: &PermSnapshot) -> Result<u64> {
    let Some(cur) = store.current_snapshot(&s.scope)? else {
        return Ok(0);
    };
    let pending = match &s.scope {
        lanternfish_scm::model::SnapshotScope::Repo { repo } => store.deny_pending(repo)?,
        _ => BTreeSet::new(),
    };
    let new: BTreeSet<(&Subject, &lanternfish_scm::model::AclUnit)> =
        s.grants.iter().map(|g| (&g.subject, &g.unit)).collect();
    Ok(cur
        .grants
        .iter()
        .filter(|g| !new.contains(&(&g.subject, &g.unit)))
        .filter(|g| {
            !pending.contains(&(
                g.unit.unit_id(),
                g.subject.kind_str().to_string(),
                g.subject.id_str().to_string(),
            ))
        })
        .count() as u64)
}

/// The guard's verdict on a set of snapshots read in one round.
pub(crate) fn assess_round(store: &Store, snaps: &[PermSnapshot]) -> Result<Assessment> {
    let mut deny = 0u64;
    let mut covered = 0u64;
    for s in snaps {
        let r = removed(store, s)?;
        deny += r;
        covered += s.grants.len() as u64 + r;
    }
    Ok(assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered,
            deny_transitions: deny,
            ..Default::default()
        },
    ))
}

/// What a repo sweep knows about its own coverage (R52 part 2).
///
/// A repo whose own permission read failed does **not** keep its host's
/// sweep from finishing: it commits no snapshot, so its grants keep
/// their evidence and D4 retires them on their own clock, and the
/// reported `perm_as_of` folds that older evidence in (D80: a repo's
/// figure is never newer than the host's last complete sweep, never
/// older-looking than its own evidence). The sweep does not finish when
/// its coverage is **unknown**: the credential failed, the host
/// throttled or the round stopped before every repo was attempted, or
/// the listing was incomplete. Then nobody can say which repos were read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Coverage {
    /// Every repo was attempted, and the per-repo failures are known.
    pub known: bool,
    /// Repos whose own read failed (logged; not a block when `known`).
    pub failed: usize,
}

impl Coverage {
    /// All-or-nothing, for adapters that do not tell a repo's own failure
    /// from unknown coverage (GitHub's rotation, Bitbucket Cloud's
    /// workspace sweep): finished only when nothing failed.
    pub(crate) fn complete(complete: bool) -> Self {
        Self {
            known: complete,
            failed: 0,
        }
    }

    /// Whether a sweep that committed `covered` repos may finish: its
    /// coverage is known **and** at least one repo was read when any
    /// failed (review M2). A sweep where every repo failed is a host
    /// that is down, not a set of per-repo faults: it must not advance
    /// the host's freshness or satisfy the restore gate.
    pub(crate) fn finishes(&self, covered: usize) -> bool {
        self.known && !(covered == 0 && self.failed > 0)
    }
}

/// Whether a per-repo error leaves the sweep's coverage unknown: the
/// credential stopped working, or the host is throttling (later repos
/// may have been skipped or answered from a degraded state).
pub(crate) fn coverage_unknown(e: &HostError) -> bool {
    matches!(
        e.class(),
        ErrorClass::CredentialFailure | ErrorClass::Throttled
    )
}

/// Commit a repo sweep's snapshots; finish the sweep when its coverage
/// is known ([`Coverage`]).
pub(crate) fn commit_repo_sweep(
    store: &mut Store,
    hs: &HostSync,
    snaps: &[PermSnapshot],
    started: UnixMillis,
    cov: Coverage,
) -> Result<()> {
    let a = assess_round(store, snaps)?;
    let now = UnixMillis::now();
    let sweep = store.begin_sweep(hs.id(), IDENTITY, "repo", started)?;
    for s in snaps {
        store.commit_perm_snapshot(s, &a, Some(sweep), now)?;
    }
    let finish = cov.finishes(snaps.len());
    if finish {
        store.finish_sweep(sweep, snaps.len() as u64, now)?;
    }
    info(
        hs,
        "perm_sweep",
        &[
            ("covered", Value::from(snaps.len())),
            ("complete", Value::from(finish)),
            ("failed", Value::from(cov.failed)),
            ("suspect", Value::from(a.is_suspect())),
        ],
    );
    Ok(())
}

/// Commit one user round's snapshots. The round is recorded as a `user`
/// sweep (started before its snapshots were read), so a restored store
/// can tell when every host has had a user round since the reset
/// (security-gaps §6).
pub(crate) fn commit_user_snaps(
    store: &mut Store,
    hs: &HostSync,
    snaps: &[PermSnapshot],
    started: UnixMillis,
) -> Result<()> {
    let a = assess_round(store, snaps)?;
    let now = UnixMillis::now();
    let sweep = store.begin_sweep(hs.id(), IDENTITY, "user", started)?;
    for s in snaps {
        store.commit_perm_snapshot(s, &a, None, now)?;
    }
    store.finish_sweep(sweep, snaps.len() as u64, now)?;
    info(
        hs,
        "user_sync",
        &[
            ("users", Value::from(snaps.len())),
            ("suspect", Value::from(a.is_suspect())),
        ],
    );
    Ok(())
}

// ---- Gitea -------------------------------------------------------------

/// Translate account subjects from logins to stable ids (module docs). A
/// login with no id is dropped and the snapshot marked incomplete.
pub fn gitea_ids(mut s: PermSnapshot, ids: &BTreeMap<String, i64>) -> PermSnapshot {
    let mut lost = false;
    s.grants = s
        .grants
        .into_iter()
        .filter_map(|g| match &g.subject {
            Subject::Account(login) => match ids.get(login) {
                Some(id) => Some(Grant {
                    subject: Subject::Account(id.to_string()),
                    ..g
                }),
                None => {
                    lost = true;
                    None
                }
            },
            _ => Some(g),
        })
        .collect();
    if lost {
        s.complete = false;
        let r = LossReason::Other(GITEA_ACCOUNT_UNMAPPED.into());
        if !s.lossy.contains(&r) {
            s.lossy.push(r);
        }
    }
    s
}

fn gitea_round(
    store: &mut Store,
    hs: &HostSync,
    h: &GiteaHost,
    repo_due: bool,
    user_due: bool,
) -> Result<()> {
    // A fresh admin listing per round (review L-a): the cached one would
    // date this round's snapshots by an earlier round's read.
    h.expire_site_accounts();
    let site = match block_on(h.site_accounts(&hs.identity.id)) {
        Ok(s) => s,
        Err(e) => {
            warn(
                hs,
                "site_accounts_failed",
                &[("error", Value::from(e.to_string()))],
            );
            return Ok(());
        }
    };
    if repo_due {
        gitea_repo_sweep(store, hs, h, &site)?;
    }
    if user_due {
        gitea_user_sync(store, hs, h, &site)?;
    }
    Ok(())
}

fn gitea_repo_sweep(
    store: &mut Store,
    hs: &HostSync,
    h: &GiteaHost,
    site: &SiteAccounts,
) -> Result<()> {
    let started = UnixMillis::now();
    let repos: Vec<_> = store
        .repos_for_host(hs.id())?
        .into_iter()
        .filter(|r| r.state != RepoState::Gone)
        .collect();
    let mut raw = Vec::with_capacity(repos.len());
    let mut failed = 0usize;
    let mut unknown = false;
    for r in &repos {
        match block_on(h.sync_perms_repo(&hs.identity, &r.key.repo)) {
            Ok(s) => raw.push(s),
            Err(e) => {
                failed += 1;
                unknown |= coverage_unknown(&e);
                warn(
                    hs,
                    "perm_repo_failed",
                    &[
                        ("repo", Value::from(r.repo_id.as_str())),
                        ("error", Value::from(e.to_string())),
                    ],
                );
            }
        }
    }
    // The login → id map read again after the snapshots: only logins
    // whose id held across the whole sweep are translated, so a login
    // renamed and reused meanwhile cannot carry a grant to the linked id.
    h.expire_site_accounts();
    let after = match block_on(h.site_accounts(&hs.identity.id)) {
        Ok(a) => a,
        Err(e) => {
            warn(
                hs,
                "site_accounts_failed",
                &[("error", Value::from(e.to_string()))],
            );
            return Ok(());
        }
    };
    let ids = stable_ids(&site.ids, &after.ids);
    let snaps: Vec<_> = raw.into_iter().map(|s| gitea_ids(s, &ids)).collect();
    commit_repo_sweep(
        store,
        hs,
        &snaps,
        started,
        Coverage {
            known: !unknown,
            failed,
        },
    )
}

/// The login → id pairs two listings agree on.
pub fn stable_ids(
    before: &BTreeMap<String, i64>,
    after: &BTreeMap<String, i64>,
) -> BTreeMap<String, i64> {
    before
        .iter()
        .filter(|(l, i)| after.get(*l) == Some(i))
        .map(|(l, i)| (l.clone(), *i))
        .collect()
}

fn gitea_user_sync(
    store: &mut Store,
    hs: &HostSync,
    h: &GiteaHost,
    site: &SiteAccounts,
) -> Result<()> {
    let started = UnixMillis::now();
    let iid = &hs.identity.id;
    let login_of: BTreeMap<String, &String> =
        site.ids.iter().map(|(l, i)| (i.to_string(), l)).collect();
    let mut snaps = Vec::new();
    for acct in &round_accounts(store, hs, started)? {
        let Some(login) = login_of.get(acct) else {
            warn(
                hs,
                "linked_account_unknown",
                &[("account", Value::from(acct.as_str()))],
            );
            continue;
        };
        let handle = UserCredHandle {
            identity: iid.clone(),
            account: HostAccount {
                host: hs.id().clone(),
                account: (*login).clone(),
            },
        };
        let snap = match block_on(h.sync_perms_user(&handle)) {
            Ok(s) => s,
            Err(e) => {
                user_failed(hs, acct, &e);
                continue;
            }
        };
        // The login must still name the linked account after the listing.
        match block_on(h.account_id_as(iid, login)) {
            Ok(n) if n.to_string() == *acct => {}
            Ok(_) => {
                warn(
                    hs,
                    "linked_account_renamed",
                    &[("account", Value::from(acct.as_str()))],
                );
                continue;
            }
            Err(e) => {
                user_failed(hs, acct, &e);
                continue;
            }
        }
        snaps.push(gitea_user_ids(snap, hs, acct, login));
    }
    commit_user_snaps(store, hs, &snaps, started)
}

/// A Gitea user snapshot re-keyed from `login` to the linked id `acct`;
/// a grant to any other subject is dropped (it cannot be this user's).
fn gitea_user_ids(mut s: PermSnapshot, hs: &HostSync, acct: &str, login: &str) -> PermSnapshot {
    s.scope = SnapshotScope::User {
        account: HostAccount {
            host: hs.id().clone(),
            account: acct.to_string(),
        },
    };
    s.grants = s
        .grants
        .into_iter()
        .filter(|g| matches!(&g.subject, Subject::Account(a) if a == login))
        .map(|g| Grant {
            subject: Subject::Account(acct.to_string()),
            ..g
        })
        .collect();
    s
}

/// Every account a user round covers on `hs`'s host, read from the store
/// at each round (R124 B1): the config's links, and the store's links of
/// the host ([`Store::linked_accounts`]: operator rows, which `principal add`
/// writes (the active enrolled links) and reconcile keeps, and unexpired IdP links,
/// GL§7.8). `HostSync::links` alone is the config at start, so a member
/// enrolled with `principal add` would never be probed. A config link that
/// supersedes an enrolled one is the same account; a revoked or expired
/// enrolled link is not in the store's set (and its row is gone after the
/// next reconcile), so it is not probed and its old user snapshot reaches
/// no principal.
pub fn round_accounts(store: &Store, hs: &HostSync, now: UnixMillis) -> Result<BTreeSet<String>> {
    let mut accounts: BTreeSet<String> = hs.links.iter().cloned().collect();
    accounts.extend(store.linked_accounts(hs.id(), now)?);
    Ok(accounts)
}

pub(crate) fn user_failed(hs: &HostSync, acct: &str, e: &HostError) {
    warn(
        hs,
        "user_sync_failed",
        &[
            ("account", Value::from(acct)),
            ("error", Value::from(e.to_string())),
        ],
    );
}

/// Re-date, past each incomplete user snapshot, the suspensions its scope
/// owns on repos it does not name, so committing it lifts none of them.
/// `reason` is the suspension reason the caller's deny evidence uses
/// (Bitbucket Cloud: [`BBC_USER_DENY`]; GitLab: `GITLAB_USER_DENY`;
/// GitHub: [`crate::github::USER_DENY`]).
pub(crate) fn keep_suspensions<'a>(
    store: &mut Store,
    snaps: impl Iterator<Item = &'a PermSnapshot>,
    reason: &str,
) -> Result<()> {
    let now = UnixMillis::now();
    for s in snaps {
        if s.complete {
            // A complete listing is evidence either way: deny evidence
            // re-suspends what it still contradicts.
            continue;
        }
        let named: BTreeSet<&lanternfish_scm::model::AclUnit> =
            s.grants.iter().map(|g| &g.unit).collect();
        let since = UnixMillis(s.as_of.0.saturating_add(1));
        for (unit, subject) in store.suspensions_owned_by(&s.scope)? {
            let lanternfish_scm::model::AclUnit::Repo { repo } = &unit else {
                continue;
            };
            if named.contains(&unit) {
                continue;
            }
            store.suspend_grant(&s.scope, repo, &subject, reason, since, now)?;
        }
    }
    Ok(())
}

// ---- Gerrit ------------------------------------------------------------

/// Publish detected chain changes even when a previous store write failed.
fn retire_obsolete_gerrit_layouts(
    store: &mut Store,
    host: &GerritHost,
) -> Result<Option<UnixMillis>> {
    let obsolete = host.invalidated_layouts();
    if obsolete.is_empty() {
        return Ok(None);
    }
    let repos: Vec<_> = obsolete
        .iter()
        .map(|repo| RepoKey::new(host.id().clone(), repo.clone()))
        .collect();
    let reset_at = UnixMillis::now();
    store.invalidate_gerrit_layouts(&repos, reset_at)?;
    for repo in &obsolete {
        host.ack_layout_invalidation(repo);
    }
    Ok(Some(reset_at))
}

/// The host stops as soon as it observes a changed chain. Commit the reset
/// before asking again, so the retry cannot prolong obsolete permissions.
fn checked_gerrit_read(
    store: &mut Store,
    host: &GerritHost,
    mut read: impl FnMut() -> Result<PermSnapshot, HostError>,
) -> Result<Result<PermSnapshot, HostError>> {
    use lanternfish_scm::hosts::gerrit::after_layout_reset;
    if let Some(reset) = retire_obsolete_gerrit_layouts(store, host)?
        && let Err(error) = after_layout_reset(reset)
    {
        return Ok(Err(error));
    }
    let first = read();
    let Some(reset) = retire_obsolete_gerrit_layouts(store, host)? else {
        return Ok(first);
    };
    if let Err(error) = after_layout_reset(reset) {
        return Ok(Err(error));
    }
    let retry = read();
    if retire_obsolete_gerrit_layouts(store, host)?.is_some() {
        // A stopped user scan contains only a prefix. Committing it would
        // replace independent grants that the scan never visited.
        return Ok(Err(HostError::Transient {
            detail: "Gerrit ACL changed during permission verification".into(),
        }));
    }
    Ok(retry)
}

fn gerrit_round(
    store: &mut Store,
    hs: &HostSync,
    host: &GerritHost,
    refs: &MirrorRefs,
    repo_due: bool,
    user_due: bool,
) -> Result<()> {
    if repo_due {
        gerrit_structures(store, hs, host, refs, None)?;
    }
    if user_due {
        let started = UnixMillis::now();
        let mut snaps = Vec::new();
        for acct in &round_accounts(store, hs, started)? {
            let handle = UserCredHandle {
                identity: hs.identity.id.clone(),
                account: HostAccount {
                    host: hs.id().clone(),
                    account: acct.clone(),
                },
            };
            let result =
                checked_gerrit_read(store, host, || block_on(host.sync_perms_user(&handle)))?;
            match result {
                Ok(s) => snaps.push(s),
                Err(e) => user_failed(hs, acct, &e),
            }
        }
        commit_user_snaps(store, hs, &snaps, started)?;
    }
    Ok(())
}

/// Re-derive the structures of the Gerrit repos in `repos` (those a tick
/// created, moved or deleted a branch or tag on, [`moved_refs`]): a new
/// branch or tag has no ref class, and any move cleared the repo's tag
/// classes, until its project's structure is derived again; until then
/// they are invisible to every reader. Not a sweep: the host's permission freshness (D4) is
/// not advanced. A no-op on other hosts.
pub fn gerrit_new_refs(store: &mut Store, hs: &HostSync, repos: &BTreeSet<RepoKey>) -> Result<()> {
    match &hs.adapter {
        Adapter::Gerrit { host, refs } if !repos.is_empty() => {
            gerrit_structures(store, hs, host, refs, Some(repos))
        }
        _ => Ok(()),
    }
}

/// The repos `changes` created, moved or deleted a branch or tag on
/// (OD-20, ported from `lane/web-ui-followup`). Creation alone is not
/// enough: the store clears every `t:` tag class of a repo on any move of
/// it (`clear_classes_on_move`), so a plain branch push would otherwise
/// leave its tags unclassed, and invisible to every reader with no
/// disclosure, until the next repo sweep (900 s by default).
pub fn moved_refs(changes: &[lanternfish_scm::model::RefChange]) -> BTreeSet<RepoKey> {
    changes
        .iter()
        .filter(|c| {
            c.old != c.new
                && (c.r#ref.starts_with("refs/heads/") || c.r#ref.starts_with("refs/tags/"))
        })
        .map(|c| c.repo.clone())
        .collect()
}

/// Derive and commit every project's structure (or only `only`'s, which
/// is not a sweep) against the store's tips.
fn gerrit_structures(
    store: &mut Store,
    hs: &HostSync,
    host: &GerritHost,
    refs: &MirrorRefs,
    only: Option<&BTreeSet<RepoKey>>,
) -> Result<()> {
    // The last good structures saved by an earlier process, loaded once
    // and unverified (R52): a restart during an attack on a project's
    // `max_probe_refs` keeps its readers, and a structure grants nothing
    // until fresh probes and a fresh chain read verify it.
    let load = lanternfish_scm::hosts::gerrit::load_structures(store, host)?;
    if load.loaded > 0 || !load.dropped.is_empty() {
        info(
            hs,
            "structures_loaded",
            &[
                ("loaded", Value::from(load.loaded)),
                ("dropped", Value::from(load.dropped.len())),
            ],
        );
    }
    for (k, why) in &load.dropped {
        warn(
            hs,
            "structure_dropped",
            &[
                ("repo", Value::from(k.repo.as_str())),
                ("reason", Value::from(*why)),
            ],
        );
    }
    let started = UnixMillis::now();
    let mut keys = Vec::new();
    for r in store.repos_for_host(hs.id())? {
        if r.state == RepoState::Gone || r.disabled {
            continue;
        }
        if only.is_some_and(|o| !o.contains(&r.key)) {
            continue;
        }
        let tips: Vec<_> = store
            .ref_tips(&r.key)?
            .into_values()
            .filter(|t| t.name.starts_with("refs/heads/") || t.name.starts_with("refs/tags/"))
            .collect();
        if tips.is_empty() {
            // Not mirrored yet: no structure, the repo stays pending
            // (invisible to everyone).
            continue;
        }
        let mirror = r
            .mirror_path
            .clone()
            .unwrap_or_else(|| mirror_dir(&hs.mirrors_root, &r.key));
        refs.set(r.key.clone(), mirror, tips);
        keys.push((r.key, r.repo_id));
    }
    host.begin_sweep();
    let mut snaps = Vec::with_capacity(keys.len());
    let mut failed = 0usize;
    let mut held = 0usize;
    let mut unknown = false;
    for (k, name) in &keys {
        let result = checked_gerrit_read(store, host, || {
            block_on(host.sync_perms_repo(&hs.identity, &k.repo))
        })?;
        match result.map_err(|e| (e, host.structure_hold(&k.repo))) {
            Ok(s) => snaps.push(s),
            // Only the hold's own error (review M1): `held` is reset at
            // the start of each derivation, and any other error class
            // (throttled, credential) is counted as what it is.
            Err((HostError::PermsUnreadable { .. }, Some(hold))) => {
                // A structure limit holds the project while the host sweep continues.
                // The last good structure (if any) keeps serving its
                // readers, verified by their probes; the new refs wait,
                // visible to nobody. Recorded for operators.
                held += 1;
                let (cause, fields) =
                    structure_hold_fields(name, host.structure(&k.repo).is_some(), hold);
                store.hold_structure_for(k, UnixMillis::now(), cause)?;
                warn(hs, "structure_held", &fields);
            }
            Err((e, _)) => {
                failed += 1;
                unknown |= coverage_unknown(&e);
                warn(
                    hs,
                    "perm_repo_failed",
                    &[
                        ("repo", Value::from(name.as_str())),
                        ("error", Value::from(e.to_string())),
                    ],
                );
            }
        }
    }
    // Structure snapshots carry no grants: nothing for the guard to count.
    let a = assess_round(store, &snaps)?;
    // A targeted pass is not recorded as a sweep (it must not advance the
    // host's freshness).
    let sweep = match only {
        None => Some(store.begin_sweep(hs.id(), IDENTITY, "repo", started)?),
        Some(_) => None,
    };
    let mut apply_failed = 0usize;
    for s in &snaps {
        let reason = match apply_structure(store, host, s, &a, UnixMillis::now()) {
            Ok(lanternfish_scm::store::SnapshotCommit::Stale { .. }) => {
                "stale structure snapshot".to_owned()
            }
            Ok(_) => continue,
            Err(e) if e.downcast_ref::<StoreError>().is_some() => return Err(e),
            Err(e) => format!("{e:#}"),
        };
        failed += 1;
        apply_failed += 1;
        warn(
            hs,
            "apply_structure_failed",
            &[("error", Value::from(reason))],
        );
    }
    // R52 part 2: one project's own failure does not block the sweep
    // (its structure and its readers' grants keep their own evidence);
    // unknown coverage (credential, throttling) still does.
    // Review M2: a sweep where every project failed does not finish.
    // Second review L-a: a snapshot whose structure could not be applied
    // covered nothing, so "every apply failed" does not finish either.
    let covered = snaps.len() - apply_failed;
    let finish = Coverage {
        known: !unknown,
        failed,
    }
    .finishes(covered);
    if let Some(sweep) = sweep
        && finish
    {
        store.finish_sweep(sweep, covered as u64, UnixMillis::now())?;
    }
    info(
        hs,
        if only.is_some() {
            "structure_refresh"
        } else {
            "perm_sweep"
        },
        &[
            ("covered", Value::from(covered)),
            ("complete", Value::from(finish)),
            ("failed", Value::from(failed)),
            ("held", Value::from(held)),
            ("suspect", Value::from(a.is_suspect())),
        ],
    );
    Ok(())
}

/// Derive the persisted cause and its operator log from the same hold.
fn structure_hold_fields(
    repo: &str,
    kept: bool,
    hold: StructureHold,
) -> (StructureHoldCause, Vec<(&'static str, Value)>) {
    let mut fields = vec![("repo", Value::from(repo)), ("kept", Value::from(kept))];
    let cause = match hold {
        StructureHold::Classes => StructureHoldCause::Classes,
        StructureHold::ReachBudget { walks, work } => {
            fields.extend([("walks", walks.into()), ("work", work.into())]);
            StructureHoldCause::ReachBudget
        }
        StructureHold::ReachTimeout {
            walks,
            work,
            elapsed_ms,
        } => {
            fields.extend([
                ("walks", walks.into()),
                ("work", work.into()),
                ("elapsed_ms", elapsed_ms.into()),
            ]);
            StructureHoldCause::ReachTimeout
        }
    };
    fields.push(("cause", Value::from(cause.as_str())));
    (cause, fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_scm::model::{AclUnit, Granularity, HostId, HostRepoId, IdentityId};

    #[test]
    fn structure_hold_log_matches_the_persisted_reason() {
        use serde_json::json;
        for (hold, cause, counters) in [
            (StructureHold::Classes, "classes", json!({})),
            (
                StructureHold::ReachBudget { walks: 3, work: 12 },
                "reach_budget",
                json!({"walks":3,"work":12}),
            ),
            (
                StructureHold::ReachTimeout {
                    walks: 3,
                    work: 12,
                    elapsed_ms: 100,
                },
                "reach_timeout",
                json!({"walks":3,"work":12,"elapsed_ms":100}),
            ),
        ] {
            let (stored, fields) = structure_hold_fields("project", true, hold);
            assert_eq!(stored.as_str(), cause);
            let actual: serde_json::Map<String, Value> =
                fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
            let mut expected = counters;
            expected["repo"] = json!("project");
            expected["kept"] = json!(true);
            expected["cause"] = json!(cause);
            assert_eq!(Value::Object(actual), expected);
        }
    }

    fn snap(subjects: &[Subject]) -> PermSnapshot {
        let key = RepoKey::new(HostId::new("g").unwrap(), HostRepoId::new("1").unwrap());
        PermSnapshot {
            scope: SnapshotScope::Repo { repo: key.clone() },
            as_of: UnixMillis(1),
            granularity: Granularity::Repo,
            grants: subjects
                .iter()
                .map(|s| Grant {
                    subject: s.clone(),
                    unit: AclUnit::Repo { repo: key.clone() },
                    level: None,
                    evidence_as_of: None,
                })
                .collect(),
            visibility: None,
            complete: true,
            lossy: vec![],
            identity: IdentityId("sync".into()),
        }
    }

    fn k(n: &str) -> RepoKey {
        RepoKey::new(HostId::new("g").unwrap(), HostRepoId::new(n).unwrap())
    }

    /// One listing that misses a repo (page-number paging shifted) marks
    /// nothing; two in a row do; a repo listed in between starts over.
    #[test]
    fn a_repo_is_gone_only_after_two_missed_listings() {
        let mut u = BTreeSet::new();
        assert!(confirm_missing(&mut u, [k("a")]).is_empty());
        assert_eq!(
            confirm_missing(&mut u, [k("a"), k("b")]),
            BTreeSet::from([k("a")])
        );
        assert!(confirm_missing(&mut u, []).is_empty());
        assert!(confirm_missing(&mut u, [k("b")]).is_empty());
    }

    /// Every branch or tag move (created, moved, deleted) asks for a
    /// Gerrit structure refresh (OD-20); other namespaces do not.
    #[test]
    fn moved_refs_are_branch_and_tag_changes() {
        use lanternfish_scm::model::{ChangeCause, Oid, RefChange, RefTip};
        let tip = RefTip::new("refs/heads/x", Oid::new("a".repeat(40)).unwrap(), None).unwrap();
        let ch = |repo: &str, r: &str, old: bool, new: bool| RefChange {
            id: [0; 32],
            seq: 0,
            repo: k(repo),
            repo_id: repo.into(),
            r#ref: r.into(),
            generation: 1,
            old: old.then(|| tip.clone()),
            new: new.then(|| tip.clone()),
            cause: ChangeCause::Poll,
            reason: None,
            observed_at: UnixMillis(0),
            mirror: Default::default(),
        };
        let mut moved = ch("b", "refs/heads/main", true, true);
        moved.new =
            Some(RefTip::new("refs/heads/main", Oid::new("b".repeat(40)).unwrap(), None).unwrap());
        let got = moved_refs(&[
            ch("a", "refs/heads/feature-x", false, true),
            moved,
            ch("c", "refs/tags/v1", true, false),
            ch("d", "refs/tags/v2", false, true),
            ch("e", "refs/changes/01/1/1", false, true),
            ch("f", "refs/meta/config", true, false),
        ]);
        // Before OD-20 only `a` and `d` (creations) were selected; a plain
        // branch move (`b`) cleared `b`'s tag classes with no re-derive.
        assert_eq!(got, BTreeSet::from([k("a"), k("b"), k("c"), k("d")]));
    }

    /// Logins become ids; an unmapped login is dropped and disclosed;
    /// groups and pseudo-subjects pass through.
    #[test]
    fn gitea_logins_become_stable_ids() {
        let ids = BTreeMap::from([("dave".to_string(), 5)]);
        let s = gitea_ids(
            snap(&[
                Subject::Account("dave".into()),
                Subject::Group("team:3".into()),
                Subject::Anonymous,
            ]),
            &ids,
        );
        assert!(s.complete);
        let subj: Vec<_> = s.grants.iter().map(|g| g.subject.clone()).collect();
        assert!(subj.contains(&Subject::Account("5".into())));
        assert!(!subj.contains(&Subject::Account("dave".into())));
        assert!(subj.contains(&Subject::Group("team:3".into())));
        // A login whose id changed during the sweep is not translated.
        let moved = stable_ids(&ids, &BTreeMap::from([("dave".to_string(), 9)]));
        let s = gitea_ids(snap(&[Subject::Account("dave".into())]), &moved);
        assert!(s.grants.is_empty() && !s.complete);
        let s = gitea_ids(snap(&[Subject::Account("ghost".into())]), &ids);
        assert!(s.grants.is_empty());
        assert!(!s.complete);
        assert!(
            s.lossy
                .contains(&LossReason::Other(GITEA_ACCOUNT_UNMAPPED.into()))
        );
    }
}

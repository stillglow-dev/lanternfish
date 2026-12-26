//! `SyncedVisibility`: the server's [`Visibility`] backed by the synced
//! permission store (design `e2e.md` §4.2–§4.4).
//!
//! Per request:
//! 1. read the ACL epoch; reuse the principal's cached **facts** only if
//!    they were read at that epoch and are younger than the cache's age
//!    bound (facts and their epoch come from one read transaction);
//! 2. bind the snapshot's repos to store keys through their mirror paths
//!    (E3), once per generation;
//! 3. apply the five rules and D4 at the request's clock ([`evaluate`]);
//!    nothing that depends on time is cached;
//! 4. decide each ref: `Repo` units cover a whole repo; on `ref_read_acl`
//!    hosts a `Classes`-mode ref needs its class's unit, and a tag also
//!    needs the served commit to equal the store's current tip, read now;
//! 5. report `perm_as_of`, the request-time staleness and one host-level
//!    `perm_stale` disclosure that names no repo.
//!
//! Fail closed everywhere: an unbound repo, an unknown host, a pending or
//! unsynced repo, an unlinked principal on a non-public unit, an unknown
//! layout and an unassigned ref are all invisible.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::fetch::{marker_repo_key, mirror_dir};
use lanternfish_scm::model::DropReason;
use lanternfish_scm::model::{AclMode, AclUnit, HostId, PrincipalId, RepoKey, Subject, UnixMillis};
use lanternfish_scm::store::{
    HostOff, LinkSource, PermFacts, PermState, RepoRefState, RepoState, StoredHoldCause,
    SyncHoldCause,
};
use lanternfish_server::clock::Clock;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::IndexSnapshot;
use lanternfish_server::visibility::{
    HeldWhy, NotIndexed, PendingRef, PendingView, PermSource, PermStale, RepoHeld, RepoStale,
    StaleWhy, Unavailable, Visibility, VisibleView,
};
use roaring::RoaringBitmap;

use crate::perms::{OpenSyncError, PermFactsSource};

/// Settings of the synced view.
#[derive(Debug, Clone)]
pub struct SyncedConfig {
    /// D4 bound for hosts without an override.
    pub max_staleness: Duration,
    /// Per-host D4 overrides.
    pub host_max_staleness: BTreeMap<HostId, Duration>,
    /// `Anonymous` grants apply to every principal (else to linked ones).
    pub public_visible_to_all: bool,
    /// Age bound of cached facts (backstop to the epoch key).
    pub cache_ttl: Duration,
    /// Where mirrors live (`mirror_dir(root, key)`).
    pub mirrors_root: PathBuf,
}

impl SyncedConfig {
    fn max_staleness(&self, h: &HostId) -> Duration {
        self.host_max_staleness
            .get(h)
            .copied()
            .unwrap_or(self.max_staleness)
    }
}

/// Decides, per request, whether a committed IdP link still counts: the
/// principal's current token must assert exactly that account (design
/// `deploy.md` §2.6). Implemented by the OIDC layer's asserted-links table.
pub trait IdpLinkGate: Send + Sync + std::fmt::Debug {
    fn agrees(&self, p: &PrincipalId, host: &HostId, account: &str, now: UnixMillis) -> bool;

    /// The principal's current token asserts an account on `host` that the
    /// link writer has had no time to commit yet (the first answer after a
    /// first sign-in). Changes only the words of the host's condition
    /// ([`LINKING`] instead of "not linked"), never what is visible.
    fn linking(&self, _p: &PrincipalId, _host: &HostId, _now: UnixMillis) -> bool {
        false
    }
}

/// The facts with every IdP link that does not count right now removed:
/// expired, or not asserted by the principal's current token (no gate:
/// none counts). A host with such a link is treated as **not linked** for
/// this request: all of the principal's links on it and the groups read
/// through them go, because groups are not attributed to one account.
/// `None` when nothing changes. Applied per request, after the epoch
/// cache, since assertions change without an epoch bump.
///
/// Two clocks (review M-B): the stored link's `expires_at` is judged at
/// `judged_at` (the wall clock raised to the clock high-water mark, like
/// all stored evidence); the token's own validity at `wall`, the real
/// clock `claims::check` used, so a mark slightly ahead cannot mask a
/// token that was just accepted.
pub fn mask_idp_links(
    f: &PermFacts,
    p: &PrincipalId,
    gate: Option<&dyn IdpLinkGate>,
    judged_at: UnixMillis,
    wall: UnixMillis,
) -> Option<PermFacts> {
    let masked: BTreeSet<HostId> = f
        .links
        .iter()
        .filter(|l| {
            l.source == LinkSource::Idp
                && (l.expires_at.is_none_or(|e| e <= judged_at)
                    || !gate.is_some_and(|g| g.agrees(p, &l.host, &l.account, wall)))
        })
        .map(|l| l.host.clone())
        .collect();
    if masked.is_empty() {
        return None;
    }
    let mut g = f.clone();
    g.links.retain(|l| !masked.contains(&l.host));
    g.groups.retain(|(h, _)| !masked.contains(h));
    Some(g)
}

/// One evaluated unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitGrant {
    /// The newest `as_of` of the paths that grant it (explicit = now).
    pub as_of: UnixMillis,
    /// Granted through `Anonymous`. Informational only: since F1
    /// (perm-freshness) a public unit is held to `max_staleness` like any
    /// other, because its `as_of` is the repo snapshot that read the
    /// visibility, and only a fresh read would have seen a flip to private.
    pub public: bool,
}

/// The rules applied to a principal's facts at one instant.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Evaluated {
    pub units: BTreeMap<AclUnit, UnitGrant>,
    /// Repos with a current whole-repo grant or a current grant on an assigned class.
    readable_repos: BTreeSet<RepoKey>,
    /// Hosts where a unit of the principal was dropped by D4.
    pub stale_hosts: BTreeSet<HostId>,
    /// Hosts where a grant path of the principal names a repo whose
    /// permissions are pending, unsynced or suspended, or whose ref layout
    /// is not derived yet.
    pub pending_hosts: BTreeSet<HostId>,
}

/// How far ahead of the serving clock evidence may be stamped and still
/// count (clock skew between the sync and serve roles). Evidence further
/// ahead means a clock stepped backwards: its age is unknown, so the unit
/// is treated as stale (fail closed) until the clock passes it.
pub const FUTURE_SKEW: Duration = Duration::from_secs(300);

/// `then` is stamped more than [`FUTURE_SKEW`] after `now`.
fn from_the_future(now: UnixMillis, then: UnixMillis) -> bool {
    then.0.saturating_sub(now.0) > FUTURE_SKEW.as_millis() as i64
}

fn millis_since(now: UnixMillis, then: UnixMillis) -> Duration {
    Duration::from_millis(now.0.saturating_sub(then.0).max(0) as u64)
}

/// Apply the five rules of design §4.1 and D4 (§4.4) to `f` at `now`.
pub fn evaluate(f: &PermFacts, now: UnixMillis, cfg: &SyncedConfig) -> Evaluated {
    // Never judge staleness earlier than any daemon process on this store
    // has seen the clock (review L1): a clock stepped back cannot make
    // evidence look younger.
    let now = now.max(f.clock_high_water.unwrap_or(now));
    let linked = |h: &HostId| f.links.iter().any(|l| &l.host == h);
    let mut out = Evaluated::default();
    let merge = |out: &mut Evaluated, unit: &AclUnit, as_of: UnixMillis, public: bool| {
        let key = unit.repo();
        // A gone repo is purged from the index: its leftover grants reach
        // nothing, so they neither grant nor make the host pending (that
        // disclosure would otherwise stay set for good).
        if f.repos.get(key).is_some_and(|r| r.state == RepoState::Gone) {
            return;
        }
        let ok = f.repos.get(key).is_some_and(|r| {
            matches!(r.perm_state, PermState::Ok | PermState::Suspect)
                && matches!(r.state, RepoState::Active | RepoState::Quarantined)
        });
        if !ok {
            out.pending_hosts.insert(key.host.clone());
            return;
        }
        let e = out
            .units
            .entry(unit.clone())
            .or_insert(UnitGrant { as_of, public });
        e.as_of = e.as_of.max(as_of);
        e.public |= public;
    };
    for g in &f.grants {
        // Rule 1: the subject is the principal (re-checked here, so a
        // source that over-selects cannot widen a view).
        let host = &g.unit.repo().host;
        let (applies, public) = match &g.subject {
            Subject::Account(a) => (
                f.links.iter().any(|l| &l.host == host && &l.account == a),
                false,
            ),
            Subject::Group(x) => (f.groups.contains(&(host.clone(), x.clone())), false),
            Subject::AllAuthenticated => (linked(host), false),
            // The restricted/external attribute of a linked account is not
            // known: fail closed (an under-grant the user-centric sync
            // covers with account grants).
            Subject::NonExternalAuthenticated | Subject::NonRestricted => (false, false),
            Subject::Anonymous => (cfg.public_visible_to_all || linked(host), true),
        };
        // Rule 4: a suspension on (unit, this grant's subject).
        if !applies || g.suspended {
            continue;
        }
        // Rules 2 and 3 in `merge`.
        merge(&mut out, &g.unit, g.as_of, public);
    }
    for e in &f.explicit {
        if e.expires_at.is_some_and(|x| x <= now) {
            continue;
        }
        merge(&mut out, &e.unit, now, false);
    }
    // Rule 5 (D4): past max_staleness, a unit goes, public ones included
    // (F1, perm-freshness): an `Anonymous` grant's `as_of` is the repo
    // snapshot that read the public visibility, and a flip to private
    // after it is only seen by a later read. With sync failing, keeping it
    // would serve a now-private repo to every caller indefinitely.
    out.units.retain(|u, g| {
        let host = &u.repo().host;
        let stale =
            millis_since(now, g.as_of) > cfg.max_staleness(host) || from_the_future(now, g.as_of);
        if stale {
            out.stale_hosts.insert(host.clone());
            return false;
        }
        true
    });
    for unit in out.units.keys() {
        let repo = unit.repo();
        let eligible = match (acl_mode_of(f, repo), unit) {
            (Some(AclMode::Repo), AclUnit::Repo { .. }) => true,
            (Some(AclMode::Classes), AclUnit::RepoRefClass { class, .. }) => f
                .repos
                .get(repo)
                .is_some_and(|r| r.assigned_classes.contains(class)),
            _ => false,
        };
        if eligible {
            out.readable_repos.insert(repo.clone());
        }
    }
    out
}

/// How `key`'s refs are decided under these facts; `None` when none of
/// them can be visible (unknown host, or a `ref_read_acl` host whose
/// layout for the repo is not derived yet).
fn acl_mode_of(f: &PermFacts, key: &RepoKey) -> Option<AclMode> {
    let host = f.hosts.get(&key.host)?;
    if host.ref_read_acl {
        f.repos.get(key).and_then(|r| r.acl_mode)
    } else {
        Some(AclMode::Repo)
    }
}

/// **The** visibility predicate (security-gaps §5.2): may the principal
/// whose facts evaluated to `ev` see ref `name` of `key`? It decides both
/// the served view and the pending view (TM-G10), so a ref that is hidden
/// stays hidden whether or not it is indexed yet. `Repo` units cover the
/// whole repo; in `Classes` mode the ref needs its class's unit, and an
/// unclassed ref is invisible. The served path adds one check on top:
/// a tag's served commit must equal the store's tip.
pub fn visible(f: &PermFacts, ev: &Evaluated, key: &RepoKey, name: &str) -> bool {
    match acl_mode_of(f, key) {
        None => false,
        Some(AclMode::Repo) => ev.units.contains_key(&AclUnit::Repo { repo: key.clone() }),
        Some(AclMode::Classes) => f
            .repos
            .get(key)
            .and_then(|r| r.ref_classes.get(name))
            .is_some_and(|class| {
                ev.units.contains_key(&AclUnit::RepoRefClass {
                    repo: key.clone(),
                    class: class.clone(),
                })
            }),
    }
}

/// The whole repo is granted (`Repo` mode): what makes an open sync error
/// of a repo with no visible ref disclosable.
fn repo_granted(f: &PermFacts, ev: &Evaluated, key: &RepoKey) -> bool {
    acl_mode_of(f, key) == Some(AclMode::Repo)
        && ev.units.contains_key(&AclUnit::Repo { repo: key.clone() })
}

/// Whether a hold freezes the repo's served content (D37). A ref-cap hold
/// keeps its stored refs updating (R49); a cause this version does not know
/// (R68 review L1) is treated the same, so it never suppresses another
/// disclosure on the strength of a cause that may derive from hidden refs.
fn freezes(w: &HeldWhy) -> bool {
    match w {
        HeldWhy::Cap
        | HeldWhy::NoDefault
        | HeldWhy::DefaultNotIndexed { .. }
        | HeldWhy::Excluded
        | HeldWhy::HostMaintenance
        | HeldWhy::IndexLimit => true,
        HeldWhy::RefCap | HeldWhy::Unknown => false,
    }
}

/// Logged once per process (R68 review L1).
static UNKNOWN_HOLD_LOGGED: AtomicBool = AtomicBool::new(false);

/// The operator line for a sync-hold cause this version does not know:
/// once per process (`seen`), with a fixed event name and no repo or cause
/// text. Returns whether it logged.
fn note_unknown_hold(seen: &AtomicBool) -> bool {
    if seen.swap(true, Ordering::Relaxed) {
        return false;
    }
    crate::log::event(
        crate::config::LogLevel::Warn,
        "serve",
        "sync_hold_cause_unknown",
        &[(
            "note",
            serde_json::Value::from(
                "a repo is held for a cause a newer version recorded; readers of the repo are \
                 told it is held, with no cause. A rollback over a newer store: see the \
                 operator guide section 8",
            ),
        )],
    );
    true
}

/// D37: may the principal learn that lanternfish holds `key` (cause
/// any cause)? Only a reader of the whole repo (`Repo` mode). In `Classes`
/// mode every hold derives from refs or activity a class reader may not
/// see, "no default branch" included: Gerrit's default is the advertised
/// HEAD symref, absent exactly when HEAD's target branch does not exist,
/// so the hold tracks a branch that may be in a hidden class (second
/// leak review; status doc §D37).
fn held_disclosed(f: &PermFacts, ev: &Evaluated, key: &RepoKey) -> bool {
    repo_granted(f, ev, key)
}

/// What a reader is told of a visible ref dropped for `reason`: the one
/// constructor of [`NotIndexed::Dropped`], so every surface (search,
/// `read_file`, `list_refs`, explain, the text tools, the web UI) reads
/// the same value.
///
/// R49: in `Classes` mode a `repo_cap` drop is "not indexed yet", a
/// shortfall with no cause: the cap is over a repo whose refs this reader
/// may not all read, so its cause must not reach it. `repo_cap` rows come
/// only from a quarantine, whose refs are never stored and so normally
/// have no class; this is defence in depth for a class map derived before
/// such a ref was deleted and recreated. The operator pages keep the true
/// reason.
fn not_indexed_for(f: &PermFacts, key: &RepoKey, reason: DropReason) -> NotIndexed {
    match (acl_mode_of(f, key), reason) {
        (Some(AclMode::Classes), DropReason::RepoCap) => NotIndexed::Indexing,
        _ => NotIndexed::Dropped(reason.as_str()),
    }
}

/// May the principal learn of `key`'s open sync error (TM-G8)? `Repo`
/// mode: the repo is granted. `Classes` mode: one of the refs whose fetch
/// failed passes [`visible`]. A failure confined to classes the principal
/// cannot read is hidden like those refs are (hidden and absent stay
/// indistinguishable, and the principal's own refs are not short), and so
/// is one naming no ref or only unclassed refs. Unknown layout: no.
fn sync_error_visible(f: &PermFacts, ev: &Evaluated, key: &RepoKey, e: &OpenSyncError) -> bool {
    match acl_mode_of(f, key) {
        None => false,
        Some(AclMode::Repo) => repo_granted(f, ev, key),
        Some(AclMode::Classes) => e.refs.iter().any(|n| visible(f, ev, key, n)),
    }
}

/// One repo of a [`PendingIndex`] with something the snapshot does not
/// serve as the store has it.
#[derive(Debug)]
struct PendRepo {
    /// Served refs (snapshot ref id, name) whose store tip differs, with
    /// when the store's tip left the served commit (D37; `None`: not
    /// recorded, so stale past any bound) and the current tip's
    /// `fetched_at` (`None`: the store holds no tip of it, a deletion).
    lagging: Vec<(u32, String, Option<UnixMillis>, Option<UnixMillis>)>,
    /// Stored tips with no served ref of that name.
    unserved: Vec<(String, UnixMillis)>,
    /// Dropped refs with no served ref of that name.
    dropped: Vec<(String, DropReason)>,
}

/// D79, calibrated in docs/status/behind-signal.md.
pub const BEHIND_DEADLINE: Duration = Duration::from_secs(9 * 3600);

/// What the pending index knows of one store repo.
#[derive(Debug)]
struct RepoFacts {
    /// The id the server sees it under (the snapshot's when bound, else
    /// the store's).
    id: String,
    /// Its bound snapshot index.
    at: Option<u32>,
    /// The store's default branch.
    default: Option<String>,
    discovered_at: UnixMillis,
    last_poll_at: Option<UnixMillis>,
    /// R83 §3.5: the last advertisement taken while the location was
    /// confirmed (`None`: a row from before the column, read as
    /// `last_poll_at`). Read by `confirmed`, `overdue`, `behind_at` and
    /// `checked`: a poll that only repeated a listing's confirmation does
    /// not move them.
    confirmed_at: Option<UnixMillis>,
    /// When its earliest sync hold or Gerrit structure hold began (the
    /// store keeps both starts while the hold lasts), if either is set.
    hold_since: Option<UnixMillis>,
    /// One of those holds keeps polling: a ref-cap hold (R49), a held
    /// Gerrit structure, or a cause this build does not know (it may).
    /// Only a maintenance skip records no poll.
    polls_while_held: bool,
}

/// A recorded time this clock can vouch for (none ahead of it, none
/// before the epoch).
fn vouched(t: UnixMillis, now: UnixMillis) -> Option<UnixMillis> {
    (t.0 >= 0 && t <= now).then_some(t)
}

impl RepoFacts {
    /// The last advertisement taken while the location was confirmed
    /// (R83 §3.5); a row from before the column falls back to the poll.
    fn confirmed_or_poll(&self) -> Option<UnixMillis> {
        self.confirmed_at.or(self.last_poll_at)
    }

    fn confirmed(&self, now: UnixMillis) -> Option<UnixMillis> {
        self.confirmed_or_poll().and_then(|t| vouched(t, now))
    }

    /// D79/D87: the time whose UTC day a behind entry carries, the same in
    /// both ACL modes. A ref-cap hold (R49) and a held Gerrit structure
    /// keep polling, and the poll cadence follows every ref's changes,
    /// hidden ones included, so during such a hold the last poll would
    /// date hidden activity (R64 review, MEDIUM). Held:
    /// - by a hold that keeps polling, the time is the hold's start, which
    ///   no later poll moves, once any success is recorded (none: no time,
    ///   as unheld). Not the earlier of it and the last poll: the poll that
    ///   set a ref-cap hold started just before it, so that minimum would
    ///   still change at the next poll. A structure held while content
    ///   polls were already failing shows a day later than the last
    ///   success (TODO(behind-day): only exact when the hold's first poll
    ///   succeeds; a hold-time snapshot of the last poll would fix it);
    /// - by a maintenance skip only, the earlier of the last poll and the
    ///   start: neither moves while it lasts;
    /// - by a lifecycle state with no recorded start (quarantined,
    ///   suspended, unsynced), the last poll: none is recorded while it
    ///   lasts.
    ///
    /// A start this clock cannot vouch for gives no time (fail closed).
    fn behind_at(&self, held: bool, now: UnixMillis) -> Option<UnixMillis> {
        let last = self.confirmed(now);
        match self.hold_since {
            Some(since) if held && self.polls_while_held => last.and(vouched(since, now)),
            Some(since) if held => last.min(vouched(since, now)),
            _ => last,
        }
    }

    /// The confirmed time an answer names as `checked_at` (R83 §3.5).
    fn checked(&self) -> Option<UnixMillis> {
        self.confirmed_or_poll()
    }

    fn overdue(&self, now: UnixMillis) -> bool {
        self.confirmed_or_poll().is_some_and(|last| {
            self.confirmed(now).is_none() || millis_since(now, last) > BEHIND_DEADLINE
        })
    }
}

/// The store's ref state crossed with one snapshot (TM-G10,
/// security-gaps §5.4): principal-independent, rebuilt when the store or
/// the snapshot changes; the request path only filters it through
/// [`visible`] / [`repo_granted`]. Nothing time-dependent is decided here
/// (the fixed deadline is evaluated at the request clock).
#[derive(Debug)]
struct PendingIndex {
    /// Every store repo.
    meta: HashMap<RepoKey, RepoFacts>,
    /// Repos with a served ref behind the store, an unserved stored ref or
    /// a dropped ref, by key.
    repos: HashMap<RepoKey, PendRepo>,
    /// A1: repos never fetched (no stored ref, no successful reconcile),
    /// not gone, not bound.
    unfetched: HashSet<RepoKey>,
    /// A1: repos fetched with no branch or tag, not gone, not bound.
    empty: HashSet<RepoKey>,
    /// Repos lanternfish holds (D37 `repo_held`): quarantined (over a
    /// cap, bound or not), held for their default branch (the indexer's
    /// own predicate, [`crate::indexer::default_hold`]), or fetched with
    /// every branch and tag dropped by the policy or a cap (nothing
    /// stored, drops recorded, none an object-check failure). Not lag:
    /// nothing changes until the operator or the host does.
    held: HashMap<RepoKey, HeldWhy>,
    /// Repos the code host has made unavailable (D37), any state but
    /// gone: never served, never "held", "pending" or "behind".
    off: HashMap<RepoKey, HostOff>,
    /// A4: bound repos whose store default (full name) is not the served
    /// default.
    default_moved: HashMap<RepoKey, String>,
    /// D79: non-active lifecycle, a sync hold, or a held Gerrit structure.
    sync_behind: HashSet<RepoKey>,
    /// Bound active repos the store never checked and holds no tip of
    /// (follow-up LOW 1): their served content is not confirmed.
    never_checked: HashSet<RepoKey>,
    /// R117: live repos whose last advertisement named branches or tags
    /// lanternfish cannot store, with how many. Counted from the whole
    /// advertisement, so told only to a reader of the whole repo.
    unnameable: HashMap<RepoKey, u32>,
}

fn is_default(default: Option<&str>, name: &str) -> bool {
    default.is_some_and(|d| d == name || name.strip_prefix("refs/heads/") == Some(d))
}

/// The full ref name of a stored default branch (bare names are branches).
fn default_full(d: &str) -> String {
    if d.starts_with("refs/") {
        d.to_string()
    } else {
        format!("refs/heads/{d}")
    }
}

impl PendingIndex {
    fn build(
        state: &BTreeMap<RepoKey, RepoRefState>,
        snap: &dyn IndexSnapshot,
        bind: &Binding,
        over_limit: &BTreeSet<RepoKey>,
    ) -> Self {
        let bound: HashMap<&RepoKey, u32> = bind
            .iter()
            .enumerate()
            .filter_map(|(i, k)| Some((k.as_ref()?, i as u32)))
            .collect();
        let all_refs = snap.refs();
        // Served refs by repo (a served ref the store no longer holds is
        // lag too: third leak review, LOW 2).
        let mut served_of: HashMap<u32, Vec<u32>> = HashMap::new();
        for (r, info) in all_refs.iter().enumerate() {
            served_of.entry(info.repo).or_default().push(r as u32);
        }
        let mut meta = HashMap::new();
        let mut repos = HashMap::new();
        let mut unfetched = HashSet::new();
        let mut empty = HashSet::new();
        let mut held = HashMap::new();
        let mut off = HashMap::new();
        let mut default_moved = HashMap::new();
        let mut unnameable = HashMap::new();
        let mut sync_behind = HashSet::new();
        let mut never_checked = HashSet::new();
        for (key, rs) in state {
            let at = bound.get(key).copied();
            let id = match at {
                Some(i) => snap.repos()[i as usize].id.clone(),
                None => rs.repo_id.clone(),
            };
            // D37: the host's own refusal comes first; nothing else of
            // the repo is classified.
            if let Some(o) = rs.host_off
                && rs.state != RepoState::Gone
            {
                off.insert(key.clone(), o);
                meta.insert(
                    key.clone(),
                    RepoFacts {
                        id,
                        at,
                        default: rs.default_branch.clone(),
                        discovered_at: rs.discovered_at,
                        last_poll_at: rs.poll.and_then(|p| p.last_poll_at),
                        confirmed_at: rs.poll.and_then(|p| p.confirmed_at),
                        hold_since: None,
                        polls_while_held: false,
                    },
                );
                continue;
            }
            if rs.state != RepoState::Active
                || rs.sync_hold.is_some()
                || rs.structure_held_since.is_some()
            {
                sync_behind.insert(key.clone());
            }
            let hold_since = rs
                .sync_hold
                .map(|(_, t)| t)
                .into_iter()
                .chain(rs.structure_held_since)
                .min();
            let polls_while_held = rs.structure_held_since.is_some()
                || rs.sync_hold.is_some_and(|(c, _)| {
                    c != StoredHoldCause::Known(SyncHoldCause::HostMaintenance)
                });
            let served = |name: &str| at.and_then(|i| snap.ref_by_name(i, name));
            let mut pr = PendRepo {
                lagging: Vec::new(),
                unserved: Vec::new(),
                dropped: Vec::new(),
            };
            for (name, tip) in &rs.tips {
                match served(name) {
                    None => pr.unserved.push((name.clone(), tip.fetched_at)),
                    Some(r) if all_refs[r as usize].commit != tip.commit => {
                        pr.lagging
                            .push((r, name.clone(), None, Some(tip.fetched_at)));
                    }
                    Some(_) => {}
                }
            }
            // A served ref the store no longer holds (deleted on the code
            // host, or dropped since the index ran) trails the store like
            // a moved one: its "tip left the served commit" row (V12) is
            // the deletion time; without one, past any bound, and no lag
            // figure: the last successful check would be one, but every
            // poll resets it, hidden-driven ones included, so it would
            // time refs a reader cannot see (R64 review residual 1). Only
            // once the store has fetched the repo: a store with no tip and
            // no successful check has observed no deletion.
            let checked = rs.poll.and_then(|p| p.confirmed_at.or(p.last_poll_at));
            if let Some(i) = at
                && (checked.is_some() || !rs.tips.is_empty())
            {
                for &r in served_of.get(&i).map_or(&[][..], Vec::as_slice) {
                    let name = &all_refs[r as usize].name;
                    if !rs.tips.contains_key(name) {
                        pr.lagging.push((r, name.clone(), None, None));
                    }
                }
            }
            for (name, reason) in &rs.dropped {
                if served(name).is_none() {
                    pr.dropped.push((name.clone(), *reason));
                }
            }
            // What the index does not have of it is over a limit.
            let over_limit =
                over_limit.contains(key) && !(pr.lagging.is_empty() && pr.unserved.is_empty());
            if !(pr.lagging.is_empty() && pr.unserved.is_empty() && pr.dropped.is_empty()) {
                repos.insert(key.clone(), pr);
            }
            let live = matches!(rs.state, RepoState::Active | RepoState::Quarantined);
            if live && rs.unnameable > 0 {
                unnameable.insert(key.clone(), rs.unnameable);
            }
            // D37: what lanternfish holds, first (a quarantine from the
            // first fetch is never "not fetched yet": the schedule parks
            // it, so `last_poll_at` stays unset).
            // R68 review L1: every stored cause, matched exhaustively; one a
            // newer version wrote is held with no cause.
            let hold = rs.sync_hold.as_ref().map(|(c, _)| match c {
                StoredHoldCause::Known(SyncHoldCause::HostMaintenance) => HeldWhy::HostMaintenance,
                StoredHoldCause::Known(SyncHoldCause::RefCap) => HeldWhy::RefCap,
                StoredHoldCause::Unknown => {
                    note_unknown_hold(&UNKNOWN_HOLD_LOGGED);
                    HeldWhy::Unknown
                }
            });
            let why = if !live {
                None
            } else if rs.state == RepoState::Quarantined {
                Some(HeldWhy::Cap)
            } else if let Some(w) = hold.clone().filter(freezes) {
                // D37 (third leak review): the sync role skips it for a
                // host state; content frozen while the host may move on.
                Some(w)
            } else if let Some(c) = crate::indexer::default_hold(
                rs.default_branch.as_deref(),
                rs.tips
                    .keys()
                    .map(String::as_str)
                    .filter(|n| n.starts_with("refs/heads/") || n.starts_with("refs/tags/")),
            ) {
                Some(match c {
                    crate::indexer::HoldCause::UnknownDefaultBranch => HeldWhy::NoDefault,
                    // The stored name as the indexer compares it (full
                    // names; a bare one is held too, as the indexer does).
                    _ => {
                        let name = rs.default_branch.clone().unwrap_or_default();
                        let dropped = rs
                            .dropped
                            .get(&name)
                            .or_else(|| rs.dropped.get(&default_full(&name)))
                            .map(|r| r.as_str());
                        HeldWhy::DefaultNotIndexed { name, dropped }
                    }
                })
            } else if at.is_none()
                && rs.tips.is_empty()
                && !rs.dropped.is_empty()
                && rs.dropped.values().all(|r| *r != DropReason::ObjectCheck)
            {
                // Every advertised ref was dropped by policy or a cap: not
                // empty on the host, and nothing to fetch later. (A
                // refused fetch is a sync error, disclosed as such.)
                Some(HeldWhy::Excluded)
            } else if over_limit {
                Some(HeldWhy::IndexLimit)
            } else if hold.is_some() {
                // R49: its advertisement is over a cap. Stored refs keep
                // updating; new ones are dropped (unrecorded) until a run
                // under the caps. Disclosed in `Repo` mode only
                // ([`held_disclosed`]); a `Classes` reader learns nothing
                // of it (the advertisement spans refs it may not read).
                // R68 review L1: a cause this version does not know is
                // placed here too (it freezes nothing) and told with no
                // cause.
                hold
            } else {
                None
            };
            let is_held = why.is_some();
            // R49: a ref-cap hold freezes nothing (stored refs, the
            // default included, keep updating), so the served-repo checks
            // below still apply. Suppressing them would let a hidden-driven
            // state remove a disclosure from a `Classes` reader (A4).
            // So is a limit of the index, which counts refs such a reader
            // may not see.
            let frozen = why
                .as_ref()
                .is_some_and(|w| freezes(w) && *w != HeldWhy::IndexLimit);
            if let Some(w) = why {
                held.insert(key.clone(), w);
            }
            // A1: nothing stored (the indexer serves branches and tags
            // only, and the store holds nothing else: item C).
            if live && !is_held && at.is_none() && rs.tips.is_empty() {
                {
                    match rs.poll.map(|p| p.last_poll_at) {
                        Some(None) => {
                            unfetched.insert(key.clone());
                        }
                        Some(Some(_)) => {
                            empty.insert(key.clone());
                        }
                        None => {}
                    }
                }
            }
            if let Some(i) = at
                && (!frozen || sync_behind.contains(key))
            {
                // A4: the served generation's default against the store's
                // (a held repo keeps its served default: the hold is the
                // disclosure).
                if let Some(d) = rs.default_branch.as_deref() {
                    let full = default_full(d);
                    let served_default = snap.repos()[i as usize]
                        .default_ref
                        .map(|r| all_refs[r as usize].name.as_str());
                    if served_default != Some(full.as_str()) {
                        default_moved.insert(key.clone(), full);
                    }
                }
                // Follow-up LOW 1: served, but the store never checked the
                // repo and holds none of its refs (a store recreated over
                // an existing index, first fetches failing). Without this,
                // no other rule applies: the deleted-ref walk needs a
                // fetch, `unfetched` needs nothing served and overdue
                // needs a last successful check.
                // `poll: None` is a source that does not track the
                // schedule: no repo-level claim.
                if rs.state == RepoState::Active
                    && rs.tips.is_empty()
                    && rs.poll.is_some_and(|p| p.last_poll_at.is_none())
                {
                    never_checked.insert(key.clone());
                }
            }
            meta.insert(
                key.clone(),
                RepoFacts {
                    id,
                    at,
                    default: rs.default_branch.clone(),
                    discovered_at: rs.discovered_at,
                    last_poll_at: rs.poll.and_then(|p| p.last_poll_at),
                    confirmed_at: rs.poll.and_then(|p| p.confirmed_at),
                    hold_since,
                    polls_while_held,
                },
            );
        }
        PendingIndex {
            meta,
            repos,
            unfetched,
            empty,
            held,
            off,
            default_moved,
            sync_behind,
            never_checked,
            unnameable,
        }
    }

    /// A served repository missing its original store has an older index.
    fn stale_repos(
        &self,
        f: &PermFacts,
        ev: &Evaluated,
        now: UnixMillis,
        work: &mut u64,
    ) -> Vec<(u32, RepoStale)> {
        // Walk the principal's own grants (review item 7): the work is
        // bounded by what it can read, never by hidden repos.
        granted_keys(ev)
            .into_iter()
            .filter_map(|k| {
                *work += 1;
                if !self.never_checked.contains(k)
                    || self.sync_behind.contains(k)
                    || self.off.contains_key(k)
                {
                    return None;
                }
                let why = StaleWhy::NeverChecked;
                if !repo_granted(f, ev, k) {
                    return None;
                }
                let m = self.meta.get(k)?;
                if m.overdue(now) {
                    return None;
                }
                Some((
                    m.at?,
                    RepoStale {
                        repo: m.id.clone(),
                        why,
                        checked_at: m.checked().map(to_system),
                    },
                ))
            })
            .collect()
    }
}

/// The repos the principal holds any unit of (whole repo or a ref class),
/// in key order: every repo whose state may be disclosed to it is one of
/// them ([`visible`], [`repo_granted`] and [`sync_error_visible`] all need
/// a unit of the repo).
fn granted_keys(ev: &Evaluated) -> BTreeSet<&RepoKey> {
    ev.units.keys().map(AclUnit::repo).collect()
}

/// (binding key, store version, index).
type PendingCacheEntry = ([u8; 32], (i64, OverLimitStamp), Arc<PendingIndex>);

/// Which [`crate::indexer::OVER_LIMIT_FILE`] was read: the index role
/// replaces the file, so another one has another inode or time. `None`:
/// there is none.
type OverLimitStamp = Option<(u64, SystemTime, u64)>;

fn over_limit_stamp(index: Option<&Path>) -> OverLimitStamp {
    let m = std::fs::metadata(index?.join(crate::indexer::OVER_LIMIT_FILE)).ok()?;
    let inode = std::os::unix::fs::MetadataExt::ino(&m);
    Some((inode, m.modified().ok()?, m.len()))
}

/// Snapshot repo index → bound store key.
type Binding = Vec<Option<RepoKey>>;

fn binding_key(snap: &dyn IndexSnapshot) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-daemon binding v1");
    h.update(&snap.internal_generation().to_le_bytes());
    for r in snap.repos() {
        let m = r.mirror.as_os_str().as_encoded_bytes();
        h.update(&(m.len() as u64).to_le_bytes());
        h.update(m);
    }
    *h.finalize().as_bytes()
}

/// Bounded number of generations whose binding is kept (leases may pin a
/// few old ones).
const BINDINGS_KEPT: usize = 8;
/// Bound on cached principals.
const CACHE_MAX: usize = 10_000;

#[derive(Debug)]
struct Cached {
    facts: Arc<PermFacts>,
    loaded: SystemTime,
}

/// The `perm_stale` condition of a linked account with no user snapshot
/// yet: only the host's next user round clears it. Shared with the
/// `principal add` note, so the two cannot drift (R133).
pub const NOT_PROBED: &str = "permissions not yet probed for this principal";

/// The condition of a host with no link that counts while the caller's
/// token asserts an account the link writer has not committed yet. It
/// depends only on the caller's own token and the clock, never on whether
/// the writer will accept the link, and clears with time alone.
pub const LINKING: &str = "linking to an account on this host";

/// R154: the host's permission account lists repositories its inventory
/// cannot, so they are never indexed. Host-wide (E5): names no repository.
pub const UNDISCOVERED: &str = "repositories the permission account lists are not indexed";

/// The synced [`Visibility`].
#[derive(Debug)]
pub struct SyncedVisibility {
    src: Arc<dyn PermFactsSource>,
    clock: Arc<dyn Clock>,
    cfg: SyncedConfig,
    started: SystemTime,
    cache: Mutex<HashMap<String, Cached>>,
    gate: Option<Arc<dyn IdpLinkGate>>,
    bindings: Mutex<VecDeque<([u8; 32], Arc<Binding>)>>,
    /// Pending indexes by (binding key, store version) (TM-G10).
    pending: Mutex<VecDeque<PendingCacheEntry>>,
    hits: AtomicU64,
    misses: AtomicU64,
    unbound: AtomicU64,
    /// Repo entries the per-request lag disclosure has looked at, summed
    /// over requests (review item 7: bounded by the principal's grants).
    disclosure_work: AtomicU64,
    /// D37: `[serve] index_lag_bound_s`.
    lag_bound: Duration,
    /// R175: `[quickstart]`: the one principal told how many directories
    /// the setup skipped, and the count.
    setup_skipped: Option<(String, u64)>,
    /// Where the index role says which repositories are over a limit.
    index_dir: Option<PathBuf>,
}

impl SyncedVisibility {
    pub fn new(src: Arc<dyn PermFactsSource>, clock: Arc<dyn Clock>, cfg: SyncedConfig) -> Self {
        SyncedVisibility {
            started: clock.now(),
            src,
            clock,
            cfg,
            cache: Mutex::new(HashMap::new()),
            gate: None,
            bindings: Mutex::new(VecDeque::new()),
            pending: Mutex::new(VecDeque::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            unbound: AtomicU64::new(0),
            disclosure_work: AtomicU64::new(0),
            lag_bound: Duration::from_secs(30),
            setup_skipped: None,
            index_dir: None,
        }
    }

    /// Tell readers of a whole repository that it is over a limit of the
    /// index, as the index role recorded in `index_dir`
    /// ([`crate::indexer::OVER_LIMIT_FILE`]).
    pub fn with_index_dir(mut self, index_dir: PathBuf) -> Self {
        self.index_dir = Some(index_dir);
        self
    }

    /// R175: `principal`'s views (and no other's) disclose that the setup
    /// skipped `n` directories ([`VisibleView::with_setup_skipped`]).
    pub fn with_setup_skipped(mut self, principal: String, n: u64) -> Self {
        self.setup_skipped = Some((principal, n));
        self
    }

    /// D37: how long a served ref may trail the store before an answer
    /// over it is incomplete (`ref_stale`). Default 30 s.
    pub fn with_index_lag_bound(mut self, bound: Duration) -> Self {
        self.lag_bound = bound;
        self
    }

    /// D37: fill each lagging ref's `since` from the store's durable
    /// record of when its tip left the served commit (`ref_tip_left`):
    /// the first moment the caller was entitled to content the index does
    /// not have. Independent of later pushes, of when requests arrive and
    /// of restarts. Not recorded: stays `None` (stale past any bound).
    fn fill_since(&self, idx: &mut PendingIndex, snap: &dyn IndexSnapshot) -> Result<()> {
        let all_refs = snap.refs();
        let mut q = Vec::new();
        for (key, pr) in &idx.repos {
            for (r, name, _, _) in &pr.lagging {
                q.push((
                    key.clone(),
                    name.clone(),
                    all_refs[*r as usize].commit.clone(),
                ));
            }
        }
        if q.is_empty() {
            return Ok(());
        }
        let mut at = self.src.tip_left_at(&q)?.into_iter();
        for pr in idx.repos.values_mut() {
            for (_, _, since, _) in pr.lagging.iter_mut() {
                *since = at.next().flatten();
            }
        }
        Ok(())
    }

    /// Honour IdP links through `gate` (OIDC mode). Without a gate no IdP
    /// link counts.
    pub fn with_idp_gate(mut self, gate: Arc<dyn IdpLinkGate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Repo entries the lag disclosure has examined so far, over every
    /// request: each request walks only the repos its principal holds a
    /// unit of, never the store's other repos (review item 7).
    pub fn disclosure_work(&self) -> u64 {
        self.disclosure_work.load(Ordering::Relaxed)
    }

    /// `(cache hits, cache misses, repos left unbound)` so far.
    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            self.unbound.load(Ordering::Relaxed),
        )
    }

    fn facts(&self, p: &PrincipalId, now: SystemTime) -> Result<Arc<PermFacts>> {
        let epoch = self.src.acl_epoch()?;
        {
            let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(x) = c.get(&p.0)
                && x.facts.epoch == epoch
                && now
                    .duration_since(x.loaded)
                    .is_ok_and(|age| age < self.cfg.cache_ttl)
            {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(x.facts.clone());
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        // Facts carry the epoch of their own read transaction: caching them
        // under it can never pair old grants with a newer epoch.
        let facts = Arc::new(self.src.facts(p)?);
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.len() >= CACHE_MAX {
            c.clear();
        }
        c.insert(
            p.0.clone(),
            Cached {
                facts: facts.clone(),
                loaded: now,
            },
        );
        Ok(facts)
    }

    fn binding(&self, snap: &dyn IndexSnapshot) -> Result<Arc<Binding>> {
        let k = binding_key(snap);
        {
            let b = self.bindings.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, v)) = b.iter().find(|(x, _)| *x == k) {
                return Ok(v.clone());
            }
        }
        let by_path: HashMap<PathBuf, RepoKey> = self
            .src
            .repo_keys()?
            .into_iter()
            .map(|key| (mirror_dir(&self.cfg.mirrors_root, &key), key))
            .collect();
        let v: Binding = snap
            .repos()
            .iter()
            .map(|r| {
                // Exact path equality (no canonicalization: a mismatch
                // fails closed), then the mirror's own marker must agree.
                let key = by_path.get(&r.mirror)?;
                (marker_repo_key(&r.mirror).as_ref() == Some(key)).then(|| key.clone())
            })
            .collect();
        let unbound = v.iter().filter(|x| x.is_none()).count() as u64;
        self.unbound.fetch_add(unbound, Ordering::Relaxed);
        let v = Arc::new(v);
        let mut b = self.bindings.lock().unwrap_or_else(|e| e.into_inner());
        if b.len() >= BINDINGS_KEPT {
            b.pop_front();
        }
        b.push_back((k, v.clone()));
        Ok(v)
    }
}

fn to_millis(t: SystemTime) -> UnixMillis {
    UnixMillis(
        t.duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64),
    )
}

fn to_system(t: UnixMillis) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(t.0.max(0) as u64)
}

/// How a failed view is named in the operator log (R67, `oplog`): the
/// [`StoreError`] variant as a fixed kind; the error's own text only for
/// the schema and restore refusals, whose text is fixed and names nothing
/// but version numbers. Every other text can carry a repo key, ref name,
/// subject id or path (`corrupt row: repo key …`, `unknown repo …`,
/// SQLite's messages), and a caller triggers the line, so it is never
/// logged.
pub fn store_failure_cause(e: &anyhow::Error) -> lanternfish_server::oplog::Cause {
    use lanternfish_scm::store::StoreError as S;
    use lanternfish_server::oplog::Cause;
    let Some(se) = e
        .downcast_ref::<S>()
        .or_else(|| e.chain().find_map(|c| c.downcast_ref::<S>()))
    else {
        return Cause::kind("other");
    };
    let with_text = |kind: &'static str| Cause {
        kind,
        text: Some(se.to_string()),
    };
    match se {
        S::NewerSchema { .. }
        | S::OlderSchema { .. }
        | S::OlderBackupSource { .. }
        | S::NewerBackupSource { .. } => with_text("store_schema"),
        S::RestorePending => with_text("store_restore_pending"),
        S::Corrupt(_) => Cause::kind("store_corrupt_row"),
        S::Sql(_) => Cause::kind("store_sqlite"),
        S::Json(_) => Cause::kind("store_json"),
        S::NotWal(_) | S::ForeignWal(_) => Cause::kind("store_journal"),
        _ => Cause::kind("store_other"),
    }
}

impl Visibility for SyncedVisibility {
    fn failure_cause(&self, e: &anyhow::Error) -> lanternfish_server::oplog::Cause {
        store_failure_cause(e)
    }

    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> Result<VisibleView> {
        let now_sys = self.clock.now();
        let wall = to_millis(now_sys);
        let pid = PrincipalId(p.id.as_str().to_string());
        let f = self.facts(&pid, now_sys)?;
        // Stored evidence is judged at the clock high-water mark (review
        // L1), here too so the disclosed staleness agrees with what
        // `evaluate` withholds; a token at the real clock (review M-B).
        let now = wall.max(f.clock_high_water.unwrap_or(wall));
        let f = match mask_idp_links(&f, &pid, self.gate.as_deref(), now, wall) {
            Some(m) => Arc::new(m),
            None => f,
        };
        let bind = self.binding(snap)?;
        let ev = evaluate(&f, now, &self.cfg);
        let idx = self.pending_index(snap, &bind)?;

        let mut refs = RoaringBitmap::new();
        let mut tag_lag: BTreeSet<HostId> = BTreeSet::new();
        let mut pending = ev.pending_hosts.clone();
        let all_refs = snap.refs();
        for (i, repo) in snap.repos().iter().enumerate() {
            let Some(key) = bind.get(i).and_then(|k| k.as_ref()) else {
                continue;
            };
            if !f.hosts.contains_key(&key.host) {
                continue;
            }
            let Some(mode) = acl_mode_of(&f, key) else {
                // A grant path exists but the layout is unknown.
                if f.repos.contains_key(key) {
                    pending.insert(key.host.clone());
                }
                continue;
            };
            // D37: nothing of a repo its code host made unavailable is
            // served (the host serves none of it either, and its
            // permissions may no longer be what the host enforces). After
            // the layout check: that hint is a non-reader's, and a state
            // only readers may learn must not remove it (second leak
            // review, HIGH).
            if idx.off.contains_key(key) {
                continue;
            }
            for &r in &repo.refs {
                let info = &all_refs[r as usize];
                if !visible(&f, &ev, key, &info.name) {
                    continue;
                }
                if mode == AclMode::Classes && info.name.starts_with("refs/tags/") {
                    // A tag's class holds at the store's tip only; read
                    // now, never cached by epoch. Served refs only: a
                    // pending tag is at the store's tip by definition.
                    match self.src.tag_tip(key, &info.name)? {
                        Some(c) if c == info.commit => {}
                        _ => {
                            tag_lag.insert(key.host.clone());
                            continue;
                        }
                    }
                }
                refs.insert(r);
            }
        }

        // perm_as_of: the principal's own units and links, host-wide sweeps.
        let mut as_of: Option<UnixMillis> = ev.units.values().map(|g| g.as_of).min();
        let mut fold = |t: UnixMillis| as_of = Some(as_of.map_or(t, |a| a.min(t)));
        for l in &f.links {
            // R115 (§3.6, design decision 2026-12-13): a host that sweeps in
            // passes (Bitbucket Cloud) folds no host-wide sweep time. The
            // last pass's start ages to about 2D, and a host-wide floor
            // over every repo's `as_of` would show a hidden repo's read
            // time. The principal's own units are their floor (E5).
            if let Some(t) = f
                .hosts
                .get(&l.host)
                .filter(|h| !sweeps_in_passes(h.kind))
                .and_then(|h| h.last_repo_sweep)
            {
                fold(t);
            }
            if let Some((t, _)) = l.user_snapshot {
                fold(t);
            }
        }
        let perm_as_of = as_of.map_or(self.started, to_system);
        let staleness = to_system(now)
            .duration_since(perm_as_of)
            .map_or(0, |d| d.as_secs());

        // Host-level disclosure (E4, E5): host-wide facts and own state only.
        let mut hint = Vec::new();
        // Every host's conditions clear with time alone: "not yet probed"
        // (operator UX P12) or "linking" (a link the writer is committing).
        let mut wait_only = true;
        for (h, hf) in &f.hosts {
            let max = self.cfg.max_staleness(h);
            let own: Vec<_> = f.links.iter().filter(|l| &l.host == h).collect();
            let mut c: Vec<String> = Vec::new();
            match hf.last_repo_sweep {
                None => c.push("never synced".into()),
                Some(t) => {
                    // R115 (§3.6, review HIGH-1): on a pass host the
                    // host-wide trigger is when the last pass finished (the
                    // next begins then): a one-bit sync-health signal that
                    // names no repo, and that no opened pass row refreshes.
                    // A pass longer than the bound (re-read N1, fail
                    // closed) finished with the repos it read first past
                    // it: its own start stands until a shorter pass ends.
                    // Both times are the same finished row's, so this is
                    // the same host-wide pass-length bit.
                    let t = match (hf.pass_started, hf.pass_finished) {
                        (Some(ps), Some(pf)) if sweeps_in_passes(hf.kind) => {
                            if millis_since(pf, ps) > max {
                                ps.min(t)
                            } else {
                                pf.max(t)
                            }
                        }
                        _ => t,
                    };
                    let old = millis_since(now, t) > max
                        || own.iter().any(|l| {
                            l.user_snapshot
                                .is_some_and(|(t, _)| millis_since(now, t) > max)
                        })
                        || ev.stale_hosts.contains(h);
                    if old {
                        c.push(format!("permissions older than {}s", max.as_secs()));
                    }
                }
            }
            if own.is_empty() && hf.kind != HostKind::PlainGit {
                if self
                    .gate
                    .as_deref()
                    .is_some_and(|g| g.linking(&pid, h, wall))
                {
                    c.push(LINKING.into());
                } else {
                    c.push("not linked to an account on this host".into());
                }
            }
            if hf.lossy
                || own
                    .iter()
                    .any(|l| l.user_snapshot.is_some_and(|(_, ok)| !ok))
            {
                c.push("permission sync incomplete (lossy expansion)".into());
            }
            // R154 (R142 audit MEDIUM-1): repositories this host's
            // permission account lists that its inventory cannot are never
            // indexed. A host-wide bit (E5, the class of `lossy`): every
            // principal gets the same words, whatever they can read.
            if hf.undiscovered {
                c.push(UNDISCOVERED.into());
            }
            if pending.contains(h) {
                c.push("repos pending a permission sync".into());
            }
            // Any API host: a linked account with no user snapshot yet
            // misses what only user-centric sync grants (Gerrit probes,
            // Gitea team reads). Plain git has no user sync.
            if hf.kind != HostKind::PlainGit && own.iter().any(|l| l.user_snapshot.is_none()) {
                c.push(NOT_PROBED.into());
            }
            if tag_lag.contains(h) {
                c.push("tags hidden until the index catches up".into());
            }
            if !c.is_empty() {
                wait_only &= c.iter().all(|x| x == NOT_PROBED || x == LINKING);
                hint.push(format!("host {h}: {}", c.join(", ")));
            }
        }
        let stale = (!hint.is_empty()).then(|| PermStale {
            hosts: hint.len() as u64,
            hint: hint.join("; "),
            wait_only,
        });
        // TM-G8: open sync errors, read now (never from cached facts: a
        // reconcile records and clears them without an epoch bump). Only
        // bound repos whose error this principal may learn of qualify
        // ([`sync_error_visible`]: on a `Classes` repo, a failed ref it can
        // see); `with_sync_errors` further keeps those with a served
        // visible ref, so a hidden repo or ref is never named.
        let errs = self.src.sync_errors()?;
        let sync_errors: Vec<(u32, SystemTime)> = if errs.is_empty() {
            Vec::new()
        } else {
            bind.iter()
                .enumerate()
                .filter_map(|(i, k)| {
                    let k = k.as_ref()?;
                    let e = errs.get(k)?;
                    if idx.off.contains_key(k) {
                        return None;
                    }
                    sync_error_visible(&f, &ev, k, e).then(|| (i as u32, to_system(e.since)))
                })
                .collect()
        };
        let mut work = 0u64;
        let stale_repos = idx.stale_repos(&f, &ev, now, &mut work);
        let pv = self.pending_view(&idx, &f, &ev, snap, &refs, &errs, now, &mut work);
        self.disclosure_work.fetch_add(work, Ordering::Relaxed);
        // R175: only the principal the configuration names learns of it.
        let setup_skipped = match &self.setup_skipped {
            Some((who, n)) if *who == pid.0 => *n,
            _ => 0,
        };
        Ok(VisibleView::new(refs, perm_as_of, PermSource::Synced)
            .with_freshness(staleness, stale)
            .with_sync_errors(snap, sync_errors)
            .with_stale_repos(snap, stale_repos)
            .with_pending(snap, pv)
            .with_setup_skipped(setup_skipped))
    }

    /// Ranking design §5.3: the length compare and the whole-view shortfall
    /// test. Every condition this view withholds or discloses is in the
    /// view: a host never synced, permissions past `max_staleness_s`, a
    /// repo pending a permission sync or a tag hidden until the index
    /// catches up set `perm_stale`; a suspended grant and a repo its host
    /// made unavailable leave refs out of the view, so the length compare
    /// fails.
    fn full_view(&self, view: &VisibleView, snap: &dyn IndexSnapshot) -> Option<bool> {
        Some(lanternfish_server::visibility::sees_every_live_ref(
            view, snap,
        ))
    }
}

/// Whole seconds from `then` to `now`, rounded **up**: any lag at all is
/// at least 1 (`0` means caught up).
fn lag_secs(now: UnixMillis, then: UnixMillis) -> u64 {
    let ms = now.0.saturating_sub(then.0).max(0) as u64;
    ms.div_ceil(1000)
}

impl SyncedVisibility {
    /// The principal-independent pending index of `snap`, cached per
    /// generation binding and store version (rebuilt inline when the
    /// store moved, so a committed ref is never missed for a cache
    /// interval).
    fn pending_index(&self, snap: &dyn IndexSnapshot, bind: &Binding) -> Result<Arc<PendingIndex>> {
        let k = binding_key(snap);
        // The version first: a commit between the two reads only costs a
        // rebuild on the next request.
        let stamp = over_limit_stamp(self.index_dir.as_deref());
        let version = self.src.ref_state_version()?.map(|v| (v, stamp));
        if let Some(v) = version {
            let c = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, _, idx)) = c.iter().find(|(x, ver, _)| *x == k && *ver == v) {
                return Ok(idx.clone());
            }
        }
        let state = self.src.ref_state()?;
        // Unreadable: the repositories are not indexed yet, as far as a
        // caller is told, which is no less of a shortfall.
        let over = self
            .index_dir
            .as_deref()
            .map(crate::indexer::read_over_limit);
        let over = over.and_then(Result::ok).unwrap_or_default();
        let mut idx = PendingIndex::build(&state, snap, bind, &over);
        self.fill_since(&mut idx, snap)?;
        let idx = Arc::new(idx);
        if let Some(v) = version {
            let mut c = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            c.retain(|(x, _, _)| *x != k);
            if c.len() >= BINDINGS_KEPT {
                c.pop_front();
            }
            c.push_back((k, v, idx.clone()));
        }
        Ok(idx)
    }

    /// The pending view of one request (TM-G10, security-gaps §5.2–§5.3):
    /// the pending index filtered through [`visible`] with this request's
    /// facts, and the lag of each repo the principal can see. Nothing
    /// hidden enters it, so nothing hidden moves `index_lag_s`.
    #[allow(clippy::too_many_arguments)]
    fn pending_view(
        &self,
        idx: &PendingIndex,
        f: &PermFacts,
        ev: &Evaluated,
        snap: &dyn IndexSnapshot,
        served: &RoaringBitmap,
        errs: &BTreeMap<RepoKey, OpenSyncError>,
        now: UnixMillis,
        work: &mut u64,
    ) -> PendingView {
        let mut out = PendingView {
            lag_bound_s: self.lag_bound.as_secs(),
            ..PendingView::default()
        };
        // Review item 7: only the principal's own repos are walked; the
        // index is keyed, so each is a lookup.
        let keys = granted_keys(ev);
        for &key in &keys {
            *work += 1;
            if !idx.repos.contains_key(key) && !errs.contains_key(key) {
                continue;
            }
            if idx.off.contains_key(key) {
                continue;
            }
            let Some(RepoFacts {
                id, at, default, ..
            }) = idx.meta.get(key)
            else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            let served_visible = at.is_some_and(|i| {
                snap.repos()[i as usize]
                    .refs
                    .iter()
                    .any(|&r| served.contains(r))
            });
            let mut lag = 0u64;
            let mut entries: BTreeMap<String, PendingRef> = BTreeMap::new();
            let mut pend = |name: &str, why: NotIndexed| {
                entries.insert(
                    name.to_string(),
                    PendingRef {
                        why,
                        default: is_default(default.as_deref(), name),
                    },
                );
            };
            // A held repo indexes nothing new: its unserved refs are not
            // "being indexed" (the hold is the disclosure). Only where the
            // hold is disclosed to this principal: an undisclosed hold must
            // not remove what it already sees (second leak review).
            // R49: a ref-cap hold still updates its stored refs, so those
            // are being indexed like any repo's.
            let is_held = idx
                .held
                .get(key)
                .is_some_and(|w| freezes(w) && held_disclosed(f, ev, key));
            if let Some(pr) = idx.repos.get(key) {
                for (r, name, since, fetched) in &pr.lagging {
                    // An unrecorded deletion has no time of its own: it is
                    // past any bound below and adds no lag.
                    let t = since.or(*fetched);
                    let age = t.map_or(0, |t| lag_secs(now, t));
                    if served.contains(*r) {
                        lag = lag.max(age);
                        // D37: past the bound, an answer over it is short.
                        // Unrecorded, or stamped ahead of this clock at all
                        // (its age unknown): past any bound (`u64::MAX`).
                        // No `FUTURE_SKEW` allowance here (follow-up LOW
                        // 2): permission evidence gets one because a stale
                        // verdict denies access, but here the cost is only
                        // `complete: false`, and roles on one host share a
                        // clock. With the allowance, a ref could be past
                        // the bound for about 330 s while complete. A bound
                        // of 0 makes any trailing ref short.
                        let bound = self.lag_bound.as_secs();
                        let stale_age = match since {
                            None => Some(u64::MAX),
                            Some(s) if s.0 > now.0 => Some(u64::MAX),
                            Some(_) if bound == 0 || age > bound => Some(age),
                            Some(_) => None,
                        };
                        if let Some(a) = stale_age {
                            out.ref_stale
                                .entry(id.clone())
                                .or_default()
                                .insert(name.clone(), a);
                        }
                        // A5: a negative over this ref is not definite.
                        out.stale_refs
                            .entry(id.clone())
                            .or_default()
                            .insert(name.clone());
                    } else if !is_held && visible(f, ev, key, name) {
                        // Served at an older commit but hidden from this
                        // view (a tag whose class holds at the new tip).
                        pend(name, NotIndexed::Indexing);
                        lag = lag.max(age);
                    }
                }
                for (name, t) in &pr.unserved {
                    if !is_held && visible(f, ev, key, name) {
                        pend(name, NotIndexed::Indexing);
                        lag = lag.max(lag_secs(now, *t));
                    }
                }
                for (name, reason) in &pr.dropped {
                    if visible(f, ev, key, name) {
                        pend(name, not_indexed_for(f, key, *reason));
                    }
                }
            }
            let indexing = entries.values().any(|p| p.why == NotIndexed::Indexing);
            let mut errored = false;
            // Only an error this principal may learn of (never because some
            // other ref of the repo is visible: that says nothing about
            // which refs failed).
            if let Some(e) = errs.get(key)
                && sync_error_visible(f, ev, key, e)
            {
                errored = true;
                lag = lag.max(lag_secs(now, e.since));
            }
            if !served_visible && (indexing || errored) {
                out.unindexed_repos.insert(id.clone());
            }
            // Two store repos can share a display id (a rename race the
            // indexer holds): merge, never overwrite.
            if lag > 0 {
                let l = out.lag_s.entry(id.clone()).or_default();
                *l = (*l).max(lag);
            }
            if !entries.is_empty() {
                out.refs.entry(id.clone()).or_default().extend(entries);
            }
        }
        // The successful-commit clock advances even on a no-change reconcile.
        // Check it at request time so an idle store crosses the deadline.
        for &key in &keys {
            *work += 1;
            let Some(m) = idx.meta.get(key) else { continue };
            if m.id.is_empty() || idx.off.contains_key(key) {
                continue;
            }
            let held = idx.sync_behind.contains(key);
            if (held || m.overdue(now)) && ev.readable_repos.contains(key) {
                let day = m
                    .behind_at(held, now)
                    .map(|t| to_system(UnixMillis(t.0 / 86_400_000 * 86_400_000)));
                out.behind_repos
                    .entry(m.id.clone())
                    .and_modify(|old| *old = (*old).min(day))
                    .or_insert(day);
            }
        }
        // A1: repos the principal is granted whole that were never fetched
        // (no tips, no successful reconcile) or fetched empty. `Repo` mode
        // only: a `Classes` reader cannot be told of a repo-level state.
        for &key in keys.iter().filter(|k| {
            *work += 1;
            idx.unfetched.contains(**k)
        }) {
            let Some(m) = idx.meta.get(key) else { continue };
            if m.id.is_empty() || !repo_granted(f, ev, key) {
                continue;
            }
            out.unindexed_repos.insert(m.id.clone());
            out.unfetched_repos.insert(m.id.clone());
            let l = out.lag_s.entry(m.id.clone()).or_default();
            *l = (*l).max(lag_secs(now, m.discovered_at));
        }
        // D37: repos lanternfish holds, to a reader of the whole repo
        // (`Repo` mode) only ([`held_disclosed`]).
        // `served` is set by `with_pending`.
        for (key, why) in keys.iter().filter_map(|&k| {
            *work += 1;
            Some((k, idx.held.get(k)?))
        }) {
            let Some(m) = idx.meta.get(key) else { continue };
            if !m.id.is_empty() && held_disclosed(f, ev, key) {
                out.held_repos.insert(
                    m.id.clone(),
                    RepoHeld {
                        why: why.clone(),
                        served: false,
                        checked_at: m.checked().map(to_system),
                    },
                );
            }
        }
        // R117: unnameable branches and tags, counted, to a reader of the
        // whole repo (`Repo` mode) only: the count spans the whole
        // advertisement, so a `Classes` reader learns nothing of it.
        for (key, n) in keys.iter().filter_map(|&k| {
            *work += 1;
            Some((k, idx.unnameable.get(k)?))
        }) {
            let Some(m) = idx.meta.get(key) else { continue };
            if !m.id.is_empty() && repo_granted(f, ev, key) {
                out.unnameable_refs.insert(m.id.clone(), *n);
            }
        }
        for &key in keys.iter().filter(|k| {
            *work += 1;
            idx.empty.contains(**k)
        }) {
            let Some(m) = idx.meta.get(key) else { continue };
            if !m.id.is_empty() && repo_granted(f, ev, key) {
                out.empty_repos.insert(m.id.clone());
            }
        }
        // D37: repos the code host made unavailable, to a principal holding
        // any unit of them (in `Classes` mode a class one of its refs is
        // in: the state is the host's, derived from no ref).
        for (key, o) in keys.iter().filter_map(|&k| {
            *work += 1;
            Some((k, idx.off.get(k)?))
        }) {
            let Some(m) = idx.meta.get(key) else { continue };
            if !m.id.is_empty() && ev.readable_repos.contains(key) {
                out.unavailable_repos.insert(
                    m.id.clone(),
                    match o {
                        HostOff::Disabled => Unavailable::Disabled,
                        HostOff::NoCloneUrl => Unavailable::NoCloneUrl,
                    },
                );
            }
        }
        // A4: a moved default the principal can see (its new name passes
        // the one predicate), for repos served to it.
        for (key, full) in keys.iter().filter_map(|&k| {
            *work += 1;
            Some((k, idx.default_moved.get(k)?))
        }) {
            let Some(m) = idx.meta.get(key) else { continue };
            if !m.id.is_empty()
                && !idx
                    .held
                    .get(key)
                    .is_some_and(|w| freezes(w) && held_disclosed(f, ev, key))
                && visible(f, ev, key, full)
            {
                out.default_moved.insert(m.id.clone(), full.clone());
            }
        }
        out
    }
}

/// R115 (§3.6): hosts whose repo sweep is a pass over many rounds, so its
/// start is not a floor of the evidence it committed.
fn sweeps_in_passes(kind: HostKind) -> bool {
    kind == HostKind::Bbc
}

#[cfg(test)]
mod unknown_hold_tests {
    use super::*;

    fn facts(last: Option<UnixMillis>, confirmed: Option<UnixMillis>) -> RepoFacts {
        RepoFacts {
            id: "r".into(),
            at: None,
            default: None,
            discovered_at: UnixMillis(0),
            last_poll_at: last,
            confirmed_at: confirmed,
            hold_since: None,
            polls_while_held: false,
        }
    }

    /// R83 test 13: a repo whose `confirmed_at` is older than
    /// `BEHIND_DEADLINE` is behind, and its checked time is
    /// `confirmed_at`, though `last_poll_at` is recent. A row with no
    /// `confirmed_at` falls back to `last_poll_at`.
    #[test]
    fn behind_and_checked_at_follow_confirmed_at() {
        let now = UnixMillis(100 * 3_600_000);
        let recent = UnixMillis(now.0 - 60_000);
        let old = UnixMillis(now.0 - BEHIND_DEADLINE.as_millis() as i64 - 60_000);
        let f = facts(Some(recent), Some(old));
        assert!(f.overdue(now), "behind by its confirmed time");
        assert_eq!(f.behind_at(false, now), Some(old));
        assert_eq!(f.confirmed(now), Some(old));
        assert_eq!(f.checked(), Some(old));

        let f = facts(Some(recent), None);
        assert!(!f.overdue(now));
        assert_eq!(f.behind_at(false, now), Some(recent));
        assert_eq!(f.checked(), Some(recent));
    }

    /// R68 review L1: the operator line for an unknown hold cause is
    /// written once per process, however many repos or rebuilds meet one.
    #[test]
    fn an_unknown_hold_cause_is_logged_once() {
        let seen = AtomicBool::new(false);
        assert!(note_unknown_hold(&seen));
        assert!(!note_unknown_hold(&seen));
        assert!(!note_unknown_hold(&seen));
    }

    /// Every cause the store reads is matched; an unknown one never
    /// freezes (so it suppresses no other disclosure).
    #[test]
    fn an_unknown_hold_freezes_nothing() {
        assert!(!freezes(&HeldWhy::Unknown));
        assert!(!freezes(&HeldWhy::RefCap));
        assert!(freezes(&HeldWhy::HostMaintenance));
    }
}

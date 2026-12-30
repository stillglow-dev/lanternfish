//! Leak suite over `SyncedVisibility` (design `e2e.md` §8, "Leak suite
//! extension"), on the synthetic fixture index with every repo bound to a
//! store key through its mirror path (E3).
//!
//! Hosts: `ga` (Gitea: `alpha`, `vendorer`), `ge` (Gerrit, `Classes` mode:
//! `alpha-fork`), `pg` (plain git, explicit grants: `edge`). The target is
//! linked on `ga` and `ge`; `alpha` is private to other principals.
//!
//! 1. **Oracle.** The target's whole response sequence under the synced
//!    view equals the sequence under `RefSetVisibility` allowing exactly
//!    the expected `(repo, ref)` pairs (perm source normalized), so the
//!    view computes exactly the right set end to end.
//! 2. **Differential.** Changes the target has no path to (a grant of the
//!    private repo to someone else, a suspension, a Gerrit class change on
//!    another class, the private repo pending or absent from the store,
//!    another principal linked and unlinked) leave every byte of the
//!    target's responses unchanged (snapshot tokens normalized).
//! 3. **Revocation.** Granting the target the private repo shows its
//!    content; unlinking applies to the next call on the same core.

// The server crate's web UI test client (router on 127.0.0.1:0, static
// sign-in, CSRF masking), shared rather than copied.
#[path = "../../lanternfish-server/tests/support/web.rs"]
mod web;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use lanternfish_core::{Engine, Manifest, fixtures};
use lanternfish_daemon::perms::MemPermStore;
use lanternfish_daemon::visibility::{SyncedConfig, SyncedVisibility};
use lanternfish_index::SpikeEngine;
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::fetch::{MARKER, mirror_dir};
use lanternfish_scm::model::DropReason;
use lanternfish_scm::model::{
    AclMode, AclUnit, HostId, HostRepoId, RepoKey, Subject, UnixMillis, Visibility as RepoVis,
};
use lanternfish_scm::store::{
    HostOff, PermState, PollFacts, RepoState, SYNC_HOLD_MAINTENANCE, SYNC_HOLD_REF_CAP,
};
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::ManualClock;
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::on_incomplete::OnIncompletePolicy;
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{ProfileSetting, RankConfig};
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::{RefSetVisibility, Visibility};
use lanternfish_server::zoekt_api::{ApiSearchPolicy, PartialMode};
use serde_json::{Value, json};

const T0: u64 = 1_767_225_600;
const TARGET: &str = "target";

struct Fx {
    _dir: tempfile::TempDir,
    root: PathBuf,
    manifest: Manifest,
    snap: Arc<dyn IndexSnapshot>,
    keys: BTreeMap<String, RepoKey>,
}

fn key_of(repo_id: &str) -> RepoKey {
    let (h, n) = match repo_id {
        "fixtures/alpha" => ("ga", "alpha"),
        "fixtures/vendorer" => ("ga", "vendorer"),
        "fixtures/alpha-fork" => ("ge", "alpha-fork"),
        "fixtures/edge" => ("pg", "file:///srv/git/edge.git"),
        other => panic!("unexpected fixture repo {other}"),
    };
    RepoKey::new(HostId::new(h).unwrap(), HostRepoId::new(n).unwrap())
}

fn fixture() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = web::dirs::static_tempdir();
        let mut m = fixtures::build(&dir.path().join("fixtures")).unwrap();
        let root = dir.path().join("mirrors");
        let mut keys = BTreeMap::new();
        for r in &mut m.repos {
            let k = key_of(&r.repo_id);
            let dest = mirror_dir(&root, &k);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::rename(&r.mirror_path, &dest).unwrap();
            std::fs::write(
                dest.join(MARKER),
                json!({ "repo_key": k.encode() }).to_string(),
            )
            .unwrap();
            r.mirror_path = dest;
            keys.insert(r.repo_id.clone(), k);
        }
        m.validate().unwrap();
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        // Built and served with nav (in-process backend: deterministic
        // records, nav design §9.4), so every case also covers lf_nav_*.
        let nb = lanternfish_index::nav::NavBuild::in_process();
        let scheme = nb.scheme();
        SpikeEngine::legacy_d2()
            .with_nav(nb)
            .index(&m, &idx)
            .unwrap();
        let s = SpikeSnapshot::open(&m, &idx, 1)
            .unwrap()
            .with_nav(scheme)
            .unwrap();
        assert!(s.nav_available());
        let snap: Arc<dyn IndexSnapshot> = Arc::new(s);
        Fx {
            _dir: dir,
            root,
            manifest: m,
            snap,
            keys,
        }
    })
}

fn hid(h: &str) -> HostId {
    HostId::new(h).unwrap()
}
fn acct(a: &str) -> Subject {
    Subject::Account(a.into())
}
fn unit(k: &RepoKey) -> AclUnit {
    AclUnit::Repo { repo: k.clone() }
}
fn class(k: &RepoKey, c: &str) -> AclUnit {
    AclUnit::RepoRefClass {
        repo: k.clone(),
        class: c.into(),
    }
}
fn t0() -> UnixMillis {
    UnixMillis(T0 as i64 * 1000)
}
/// `secs` before the suite's clock.
fn ago(secs: i64) -> UnixMillis {
    UnixMillis(t0().0 - secs * 1000)
}
/// A repo the store knows that no generation holds yet.
fn zeta_key() -> RepoKey {
    RepoKey::new(hid("ga"), HostRepoId::new("zeta").unwrap())
}

/// A store-only repo whose id has three segments, so the battery's
/// `fixtures/omega` reaches it only by shorthand (review item 9).
const OMEGA_ID: &str = "ga/fixtures/omega";

fn omega_key() -> RepoKey {
    RepoKey::new(hid("ga"), HostRepoId::new("omega").unwrap())
}

/// The refs of a fixture repo, sorted by name.
fn refs_of(f: &Fx, repo: &str) -> Vec<(String, String)> {
    let r = f.manifest.repos.iter().find(|r| r.repo_id == repo).unwrap();
    let mut v: Vec<_> = r
        .refs
        .iter()
        .map(|x| (x.name.clone(), x.commit.clone()))
        .collect();
    v.sort();
    v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Variant {
    Base,
    OtherGrant,
    OtherClass,
    PrivatePending,
    PrivateAbsent,
    OtherLinkToggled,
    /// The private repo has an open sync error (TM-G8): hidden, so it must
    /// change nothing.
    PrivateSyncError,
    /// The Gerrit repo has an open sync error whose failed refs are all in
    /// a class the target lacks or unclassed (review finding: the error
    /// was disclosed to anyone seeing any class of the repo). Hidden: it
    /// must change nothing, `complete` and `index_lag_s` included.
    HiddenClassSyncError,
    /// TM-G10: refs the target cannot see are synced but not indexed (a
    /// new and a dropped ref in the private repo, a new and a moved ref in
    /// a Gerrit class the target lacks, an unclassed new ref) and a
    /// store-only repo the target has no grant on is being indexed. All
    /// hidden: they must change nothing, `index_lag_s` included.
    HiddenPending,
    /// Index-lag port A1: a store-only repo granted to bob, never fetched
    /// (its first fetches keep failing).
    HiddenUnfetched,
    /// A1: a store-only repo granted to bob, fetched with no branch or tag.
    HiddenEmpty,
    /// A store-only repo granted to bob, quarantined on its first fetch
    /// (its refs recorded as `repo_cap` drops, no tip, never a successful
    /// poll).
    HiddenQuarantinedFirst,
    /// Review item 9: bob's alpha disabled by the host (a skipped
    /// reconcile parks it at the ceiling interval; its last check is old).
    HiddenDisabled,
    /// Review item 9: bob's store-only zeta disabled before its first
    /// fetch (never polled, no failures).
    HiddenDisabledUnfetched,
    /// D37: bob's alpha has no clone URL on its host (Azure DevOps).
    HiddenNoCloneUrl,
    /// Third leak review: bob's alpha is skipped while its host (Azure
    /// DevOps) reports it in maintenance: held, its content frozen.
    HiddenMaintenance,
    /// D37: bob's alpha's served branches trail the store past the bound.
    HiddenStalePastBound,
    /// Third leak review, LOW 2: a served branch of bob's alpha was
    /// deleted on its host past the bound.
    HiddenDeletedPastBound,
    /// Follow-up LOW 1: bob's alpha is served while the store, recreated,
    /// never checked it and holds none of its tips.
    HiddenNeverChecked,
    /// Review item 9: bob's alpha has no store default.
    HiddenDefaultAbsent,
    /// Review item 9: bob's alpha's store default is not among its refs
    /// (the indexer holds such a repo: `DefaultBranchNotAmongRefs`).
    HiddenDefaultHeld,
    /// Review item 9: an unfetched store-only repo granted to the target
    /// by a repo snapshot older than `max_staleness`.
    UnfetchedStaleGrant,
    /// Review item 9: the same, the target's grant suspended.
    UnfetchedSuspendedGrant,
    /// Review item 9: the same, the repo's permissions Pending.
    UnfetchedPendingGrant,
    /// Positive control for the three above: the grant fresh.
    TargetUnfetched,
    /// Baselines for the three grant-state variants: the same grant, the
    /// repo with no poll facts (so no index-lag state). The grant's own
    /// state (`perm_stale` for the stale one) is the target's to see; only
    /// the repo's lag state must add nothing.
    StaleGrantQuiet,
    SuspendedGrantQuiet,
    PendingGrantQuiet,
    /// The Gerrit repo in `Repo` mode, granted whole to carol: the
    /// baseline for [`Variant::ForkRepoModeStale`].
    ForkRepoMode,
    /// The same D79 state in whole-repository mode.
    ForkRepoModeStale,
    /// A store-only repo granted to bob whose every branch and tag the
    /// policy drops (fetched, nothing stored).
    HiddenExcluded,
    /// A3: the private repo's last check of its host is long overdue.
    HiddenOverdue,
    /// A3: the private repo is quarantined.
    HiddenQuarantined,
    /// A4: the private repo's default moved (to a served and to a pending
    /// branch is the same to the target), and the Gerrit repo's default
    /// moved to a ref in a class the target lacks.
    HiddenDefaultMoved,
    /// A5: the private repo's served default trails the store, within
    /// the bound (its tip left the served commit 25 s ago, recorded).
    HiddenStale,
    /// The same with no record of when the tip left the served commit (a
    /// store from before V12): past any bound.
    HiddenStaleUnrecorded,
    /// A class reader's repository is quarantined and overdue.
    ClassRepoStale,
    /// The target is granted the private repo (not a differential case).
    TargetGranted,
    /// Second leak review: the Gerrit repo (the target reads its c1) has
    /// no default branch (HEAD's target branch does not exist). No hold
    /// reaches a `Classes` reader.
    ClassNoDefault,
    /// Baseline for [`Variant::UnknownLayoutDisabled`]: the Gerrit repo's
    /// layout not known yet (the target holds a grant fact on it and reads
    /// none of it: "repos pending a permission sync").
    UnknownLayout,
    /// Second leak review, HIGH: the same, disabled by its host.
    UnknownLayoutDisabled,
    /// R117: bob's alpha (hidden from the target) advertises three refs
    /// whose names cannot be stored.
    HiddenUnnameable,
    /// R117: the Gerrit repo (the target reads its c1, `Classes` mode)
    /// advertises two: the count spans every class, so a class reader is
    /// told nothing.
    ClassUnnameable,
    /// R115 (e) review LOW-2: a Bitbucket Cloud host (a pass host, whose
    /// `perm_as_of` folds no host-wide sweep time) holds a store-only repo
    /// granted to bob whose evidence is older than the target's own.
    HiddenBbcOlder,
    /// The same repo's evidence aged out (past `max_staleness`).
    HiddenBbcAgedOut,
    /// R115 step 3 (review NIT-2): the Bitbucket Cloud host's last pass
    /// took longer than `max_staleness` (90 000 s against 86 400 s), so the
    /// N1 branch keeps its host hint lit: the baseline for the two below.
    BbcLongPass,
    /// [`Variant::HiddenBbcOlder`] after that long pass.
    HiddenBbcOlderLongPass,
    /// [`Variant::HiddenBbcAgedOut`] after that long pass.
    HiddenBbcAgedOutLongPass,
}

fn polled(at: UnixMillis, failures: u32) -> Option<PollFacts> {
    Some(PollFacts {
        last_poll_at: Some(at),
        interval_s: Some(60.0),
        consecutive_failures: failures,
        confirmed_at: None,
    })
}

fn never_polled(failures: u32) -> Option<PollFacts> {
    Some(PollFacts {
        last_poll_at: None,
        interval_s: None,
        consecutive_failures: failures,
        confirmed_at: None,
    })
}

/// `zeta` as a first fetch over a cap leaves it: quarantined, its refs
/// `repo_cap` drops, no tip, no successful poll.
fn quarantine_first(m: &MemPermStore, zeta: &RepoKey) {
    m.set_repo_state(zeta, RepoState::Quarantined);
    m.drop_ref(zeta, "refs/heads/main", DropReason::RepoCap);
    m.drop_ref(zeta, "refs/tags/v1", DropReason::RepoCap);
    m.poll(zeta, ago(600), never_polled(0));
}

/// The store holds `key`'s served tips, as after the indexer caught up
/// (`world` does this for every repo at the end; a variant that moves a
/// served tip seeds it first, so the move records when the tip left the
/// served commit).
fn seed_served(f: &Fx, m: &MemPermStore, key: &RepoKey) {
    let id = f
        .keys
        .iter()
        .find(|(_, k)| *k == key)
        .map(|(id, _)| id.clone())
        .unwrap();
    for (n, c) in refs_of(f, &id) {
        m.tip_if_absent(key, &n, &c);
    }
}

/// `key` served while the store never checked it and holds none of its
/// tips (a store recreated over an existing index, its first fetches
/// failing). Call after `world`'s seeding.
fn never_checked(f: &Fx, m: &MemPermStore, key: &RepoKey) {
    let id = f
        .keys
        .iter()
        .find(|(_, k)| *k == key)
        .map(|(id, _)| id.clone())
        .unwrap();
    for (n, _) in refs_of(f, &id) {
        m.tip_observed(key, &n, None, ago(600));
    }
    m.poll(key, ago(600), never_polled(3));
}

/// `key` skipped by the sync role while its host reports maintenance: the
/// hold row, and the schedule as a skip leaves it (the pre-skip interval,
/// the last success recent).
fn maintenance(m: &MemPermStore, key: &RepoKey) {
    m.sync_hold(key, Some((SYNC_HOLD_MAINTENANCE, ago(100))));
    m.poll(key, ago(600), polled(ago(120), 0));
}

/// `zeta` fetched with every advertised ref dropped by the policy.
fn exclude_all(m: &MemPermStore, zeta: &RepoKey) {
    m.drop_ref(zeta, "refs/heads/main", DropReason::NotIncluded);
    m.drop_ref(zeta, "refs/tags/v1", DropReason::PolicyExcluded);
    m.poll(zeta, ago(600), polled(ago(5), 0));
}

fn world(f: &Fx, v: Variant) -> Arc<MemPermStore> {
    let m = Arc::new(MemPermStore::new());
    for (h, k) in [
        ("ga", HostKind::Gitea),
        ("ge", HostKind::Gerrit),
        ("pg", HostKind::PlainGit),
    ] {
        m.host(&hid(h), k);
        m.sweep(&hid(h), t0());
    }
    let alpha = &f.keys["fixtures/alpha"];
    let vendorer = &f.keys["fixtures/vendorer"];
    let fork = &f.keys["fixtures/alpha-fork"];
    let edge = &f.keys["fixtures/edge"];
    m.link(TARGET, &hid("ga"), "100");
    m.link(TARGET, &hid("ge"), "200");
    m.link("bob", &hid("ga"), "101");
    // Gitea user sync has run for both (no grants beyond the repo
    // sweep's): an unprobed linked account is disclosed.
    m.user_snapshot(&hid("ga"), "100", t0(), true, &[]);
    m.user_snapshot(&hid("ga"), "101", t0(), true, &[]);
    // R115: a Bitbucket Cloud host, which sweeps in passes. The target and
    // bob are linked; the target's own evidence there is a user snapshot.
    m.host(&hid("bb"), HostKind::Bbc);
    let long = matches!(
        v,
        Variant::BbcLongPass | Variant::HiddenBbcOlderLongPass | Variant::HiddenBbcAgedOutLongPass
    );
    if long {
        m.finish_pass(&hid("bb"), ago(90_000), t0());
    } else {
        m.finish_pass(&hid("bb"), t0(), t0());
    }
    m.link(TARGET, &hid("bb"), "300");
    m.link("bob", &hid("bb"), "301");
    m.user_snapshot(&hid("bb"), "300", t0(), true, &[]);
    if matches!(
        v,
        Variant::HiddenBbcOlder
            | Variant::HiddenBbcAgedOut
            | Variant::HiddenBbcOlderLongPass
            | Variant::HiddenBbcAgedOutLongPass
    ) {
        let k = RepoKey::new(hid("bb"), HostRepoId::new("bbh").unwrap());
        let at = if matches!(v, Variant::HiddenBbcOlder | Variant::HiddenBbcOlderLongPass) {
            ago(600)
        } else {
            ago(90_000)
        };
        m.repo(&k, RepoVis::Private);
        m.repo_meta(&k, "fixtures/bbh", Some("refs/heads/main"));
        m.repo_snapshot(&k, at, &[(acct("301"), unit(&k))]);
    }

    m.repo(vendorer, RepoVis::Private);
    m.repo_snapshot(
        vendorer,
        t0(),
        &[(acct("100"), unit(vendorer)), (acct("101"), unit(vendorer))],
    );

    m.repo(edge, RepoVis::Private);
    m.repo_snapshot(edge, t0(), &[]);
    m.explicit(TARGET, &unit(edge), None);

    if v != Variant::PrivateAbsent {
        m.repo(alpha, RepoVis::Private);
        let mut g = vec![(acct("101"), unit(alpha))];
        if v == Variant::OtherGrant {
            g.push((acct("102"), unit(alpha)));
        }
        if v == Variant::TargetGranted {
            g.push((acct("100"), unit(alpha)));
        }
        m.repo_snapshot(alpha, t0(), &g);
        if v == Variant::OtherGrant {
            m.suspend(&unit(alpha), &acct("101"));
        }
        if v == Variant::PrivatePending {
            m.set_perm_state(alpha, PermState::Pending);
        }
        if v == Variant::PrivateSyncError {
            m.sync_error(alpha, Some(t0()), &["refs/heads/main"]);
        }
        if v == Variant::HiddenUnnameable {
            m.unnameable_refs(alpha, 3);
        }
        if v == Variant::HiddenPending {
            m.repo_meta(alpha, "fixtures/alpha", Some("refs/heads/main"));
            m.tip_observed(alpha, "refs/heads/new", Some(&"a".repeat(40)), ago(30));
            m.drop_ref(alpha, "refs/heads/capped", DropReason::RefCap);
        }
        match v {
            Variant::HiddenDisabled => {
                m.host_off(alpha, Some(HostOff::Disabled));
                m.poll(
                    alpha,
                    ago(400_000),
                    Some(PollFacts {
                        last_poll_at: Some(ago(300_000)),
                        interval_s: Some(86_400.0),
                        consecutive_failures: 0,
                        confirmed_at: None,
                    }),
                )
            }
            Variant::HiddenNoCloneUrl => m.host_off(alpha, Some(HostOff::NoCloneUrl)),
            Variant::HiddenMaintenance => maintenance(&m, alpha),
            Variant::HiddenDefaultAbsent => m.repo_meta(alpha, "fixtures/alpha", None),
            Variant::HiddenDefaultHeld => {
                m.repo_meta(alpha, "fixtures/alpha", Some("refs/heads/gone"))
            }
            Variant::HiddenOverdue => m.poll(alpha, ago(90_000), polled(ago(80_000), 7)),
            Variant::HiddenQuarantined => m.set_repo_state(alpha, RepoState::Quarantined),
            Variant::HiddenDefaultMoved => {
                m.repo_meta(alpha, "fixtures/alpha", Some("refs/heads/release-1.0"))
            }
            Variant::HiddenStale => {
                // Seeded first: the move records when the tip left the
                // served commit (third leak review, LOW 3).
                seed_served(f, &m, alpha);
                m.repo_meta(alpha, "fixtures/alpha", Some("refs/heads/main"));
                m.tip_observed(alpha, "refs/heads/main", Some(&"a".repeat(40)), ago(25));
            }
            Variant::HiddenStaleUnrecorded => {
                m.repo_meta(alpha, "fixtures/alpha", Some("refs/heads/main"));
                m.tip(alpha, "refs/heads/main", &"a".repeat(40));
            }
            Variant::HiddenStalePastBound => {
                seed_served(f, &m, alpha);
                m.tip_observed(alpha, "refs/heads/main", Some(&"a".repeat(40)), ago(400));
                m.tip_observed(
                    alpha,
                    "refs/heads/feature-x",
                    Some(&"b".repeat(40)),
                    ago(90),
                );
            }
            _ => {}
        }
    }
    if matches!(v, Variant::HiddenExcluded | Variant::HiddenQuarantinedFirst) {
        // By exact name (zeta) and by shorthand only (omega).
        for (zeta, id) in [(zeta_key(), "fixtures/zeta"), (omega_key(), OMEGA_ID)] {
            m.repo(&zeta, RepoVis::Private);
            m.repo_meta(&zeta, id, Some("refs/heads/main"));
            m.repo_snapshot(&zeta, t0(), &[(acct("101"), unit(&zeta))]);
            if v == Variant::HiddenExcluded {
                exclude_all(&m, &zeta);
            } else {
                quarantine_first(&m, &zeta);
            }
        }
    }
    if matches!(
        v,
        Variant::HiddenUnfetched | Variant::HiddenEmpty | Variant::HiddenDisabledUnfetched
    ) {
        // A store-only repo granted to bob, not the target: by its exact
        // name (zeta) and reachable only by shorthand (omega, review
        // item 9).
        for (zeta, id) in [(zeta_key(), "fixtures/zeta"), (omega_key(), OMEGA_ID)] {
            m.repo(&zeta, RepoVis::Private);
            m.repo_meta(&zeta, id, None);
            m.repo_snapshot(&zeta, t0(), &[(acct("101"), unit(&zeta))]);
            let poll = match v {
                Variant::HiddenUnfetched => never_polled(4),
                Variant::HiddenDisabledUnfetched => never_polled(0),
                _ => polled(ago(10), 0),
            };
            m.poll(&zeta, ago(600), poll);
            if v == Variant::HiddenDisabledUnfetched {
                m.host_off(&zeta, Some(HostOff::Disabled));
                // ADO and GitHub: the policy's hard exclusion drops every
                // advertised ref as host-internal.
                m.drop_ref(&zeta, "refs/heads/main", DropReason::HostInternal);
            }
        }
    }
    if matches!(
        v,
        Variant::UnfetchedStaleGrant
            | Variant::UnfetchedSuspendedGrant
            | Variant::UnfetchedPendingGrant
            | Variant::TargetUnfetched
            | Variant::StaleGrantQuiet
            | Variant::SuspendedGrantQuiet
            | Variant::PendingGrantQuiet
    ) {
        let quiet = matches!(
            v,
            Variant::StaleGrantQuiet | Variant::SuspendedGrantQuiet | Variant::PendingGrantQuiet
        );
        for (zeta, id) in [(zeta_key(), "fixtures/zeta"), (omega_key(), OMEGA_ID)] {
            m.repo(&zeta, RepoVis::Private);
            m.repo_meta(&zeta, id, None);
            let stale = matches!(v, Variant::UnfetchedStaleGrant | Variant::StaleGrantQuiet);
            let as_of = if stale { ago(200_000) } else { t0() };
            m.repo_snapshot(&zeta, as_of, &[(acct("100"), unit(&zeta))]);
            if matches!(
                v,
                Variant::UnfetchedSuspendedGrant | Variant::SuspendedGrantQuiet
            ) {
                m.suspend(&unit(&zeta), &acct("100"));
            }
            if matches!(
                v,
                Variant::UnfetchedPendingGrant | Variant::PendingGrantQuiet
            ) {
                m.set_perm_state(&zeta, PermState::Pending);
            }
            if !quiet {
                m.poll(&zeta, ago(600), never_polled(4));
            }
        }
    }
    if v == Variant::HiddenPending {
        // A store-only repo granted to bob, not the target.
        let zeta = zeta_key();
        m.repo(&zeta, RepoVis::Private);
        m.repo_meta(&zeta, "fixtures/zeta", Some("refs/heads/main"));
        m.repo_snapshot(&zeta, t0(), &[(acct("101"), unit(&zeta))]);
        m.tip_observed(&zeta, "refs/heads/main", Some(&"b".repeat(40)), ago(40));
        m.sync_error(&zeta, Some(ago(50)), &["refs/heads/main"]);
    }

    // alpha-fork: the first ref in c1 (the target's), the rest in c2.
    m.repo(fork, RepoVis::Private);
    m.repo_snapshot(fork, t0(), &[]);
    let refs = refs_of(f, "fixtures/alpha-fork");
    let mut assign: Vec<(String, String)> = Vec::new();
    for (i, (name, commit)) in refs.iter().enumerate() {
        let c = match (i, v) {
            (0, _) => "c1",
            (1, Variant::OtherClass) => "c3",
            _ => "c2",
        };
        assign.push((name.clone(), c.to_string()));
        m.tip(fork, name, commit);
    }
    if v == Variant::HiddenPending {
        // New refs in c2 (not the target's) and unclassed, and a c2 ref
        // whose store tip moved past the served commit.
        assign.push(("refs/heads/new-c2".into(), "c2".into()));
        m.tip_observed(fork, "refs/heads/new-c2", Some(&"c".repeat(40)), ago(60));
        m.tip_observed(fork, "refs/heads/unclassed", Some(&"d".repeat(40)), ago(70));
        let (moved, _) = &refs[1];
        m.tip_observed(fork, moved, Some(&"e".repeat(40)), ago(80));
    }
    if matches!(v, Variant::ClassRepoStale | Variant::ForkRepoModeStale) {
        m.set_repo_state(fork, RepoState::Quarantined);
        m.poll(fork, ago(90_000), polled(ago(80_000), 3));
    }
    if v == Variant::HiddenDefaultMoved {
        // To a c2 ref (the target holds c1 only).
        m.repo_meta(fork, "fixtures/alpha-fork", Some(&refs[1].0));
    }
    if v == Variant::HiddenClassSyncError {
        // A c2 ref (the target lacks c2) and a new unclassed ref failed.
        let (c2_ref, _) = &refs[1];
        m.sync_error(fork, Some(ago(90)), &[c2_ref, "refs/heads/secret/x"]);
    }
    let pairs: Vec<(&str, &str)> = assign
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    m.classes(fork, Some(AclMode::Classes), &pairs);
    if v == Variant::ClassUnnameable {
        m.unnameable_refs(fork, 2);
    }
    if v == Variant::ClassNoDefault {
        m.repo_meta(fork, "fixtures/alpha-fork", None);
    }
    if matches!(v, Variant::UnknownLayout | Variant::UnknownLayoutDisabled) {
        m.classes(fork, None, &[]);
    }
    if v == Variant::UnknownLayoutDisabled {
        m.host_off(fork, Some(HostOff::Disabled));
    }
    if matches!(v, Variant::ForkRepoMode | Variant::ForkRepoModeStale) {
        m.classes(fork, Some(AclMode::Repo), &[]);
        m.repo_snapshot(fork, t0(), &[(acct("201"), unit(fork))]);
    }
    m.user_snapshot(&hid("ge"), "200", t0(), true, &[class(fork, "c1")]);
    m.link("carol", &hid("ge"), "201");
    let mut carol = vec![class(fork, "c1"), class(fork, "c2")];
    if v == Variant::OtherClass {
        carol.push(class(fork, "c3"));
    }
    m.user_snapshot(&hid("ge"), "201", t0(), true, &carol);

    if v == Variant::OtherLinkToggled {
        m.link("mallory", &hid("ga"), "103");
        m.unlink(&hid("ga"), "103");
    }
    // The store holds every served ref (as after the indexer caught up):
    // a test's own tips stand, the rest match the served commit. D37's
    // held-default predicate reads the stored names.
    for r in &f.manifest.repos {
        if let Some(k) = f.keys.get(&r.repo_id) {
            m.meta_if_absent(k, &r.repo_id, &r.default_branch);
            for (n, c) in refs_of(f, &r.repo_id) {
                m.tip_if_absent(k, &n, &c);
            }
        }
    }
    if v == Variant::HiddenDeletedPastBound {
        // After the seeding above, which would put it back.
        let alpha = &f.keys["fixtures/alpha"];
        m.tip_observed(alpha, "refs/heads/feature-x", None, ago(400));
    }
    if v == Variant::HiddenNeverChecked {
        never_checked(f, &m, &f.keys["fixtures/alpha"]);
    }
    m
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(
        SystemTime::UNIX_EPOCH + Duration::from_secs(T0),
    ))
}

fn synced_core(f: &Fx, store: Arc<MemPermStore>) -> Core {
    synced_core_bound(f, store, None)
}

/// [`synced_core`] with `[serve] index_lag_bound_s` (`None`: the default).
fn synced_core_bound(f: &Fx, store: Arc<MemPermStore>, bound_s: Option<u64>) -> Core {
    synced_core_clock(f, store, bound_s, clock())
}

/// [`synced_core`] with `public_visible_to_all` (perm-freshness F1).
fn synced_core_with(f: &Fx, store: Arc<MemPermStore>, public_visible_to_all: bool) -> Core {
    synced_core_full(f, store, None, clock(), public_visible_to_all)
}

/// [`synced_core_bound`] on the caller's clock.
fn synced_core_clock(
    f: &Fx,
    store: Arc<MemPermStore>,
    bound_s: Option<u64>,
    c: Arc<ManualClock>,
) -> Core {
    synced_core_full(f, store, bound_s, c, true)
}

fn synced_core_full(
    f: &Fx,
    store: Arc<MemPermStore>,
    bound_s: Option<u64>,
    c: Arc<ManualClock>,
    public_visible_to_all: bool,
) -> Core {
    let mut vis = SyncedVisibility::new(
        store,
        c.clone(),
        SyncedConfig {
            max_staleness: Duration::from_secs(86_400),
            host_max_staleness: Default::default(),
            public_visible_to_all,
            cache_ttl: Duration::from_secs(30),
            mirrors_root: f.root.clone(),
        },
    );
    if let Some(b) = bound_s {
        vis = vis.with_index_lag_bound(Duration::from_secs(b));
    }
    Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(vis),
        c,
        nav_config(),
    )
}

/// The outline called on the agents' transport (`lf_nav_outline` with
/// `ui: false`; D47 item 1), as a battery entry.
const AGENT_OUTLINE: &str = "lf_nav_outline@agent";

/// The default arm with the nav tools (nav design §9.4).
fn nav_config() -> CoreConfig {
    CoreConfig {
        toolset: lanternfish_server::toolset::Toolset::new(
            lanternfish_server::toolset::Arm::Default,
            None,
        )
        .unwrap()
        .with_nav(true)
        .unwrap(),
        // Ranked answers name their profile (D53's accepted exposure);
        // forced to strict so the ranked engine over the synced view is
        // what is compared (ranking §7.3). `synced_visibility.rs` tests
        // the resolution under `auto`.
        rank: RankConfig {
            profile: ProfileSetting::Strict,
            ..RankConfig::default()
        },
        ..CoreConfig::default()
    }
}

/// What the target may see in the base world.
fn expected_pairs(f: &Fx) -> Vec<String> {
    let mut v = Vec::new();
    for repo in ["fixtures/vendorer", "fixtures/edge"] {
        for (name, _) in refs_of(f, repo) {
            v.push(format!("{repo}@{name}"));
        }
    }
    let (first, _) = refs_of(f, "fixtures/alpha-fork").remove(0);
    v.push(format!("fixtures/alpha-fork@{first}"));
    v
}

fn oracle_core(f: &Fx) -> Core {
    let c = clock();
    let rules = expected_pairs(f);
    let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
    let vis: Arc<dyn Visibility> = Arc::new(
        RefSetVisibility::from_rules(
            [(TARGET, rules.as_slice())],
            lanternfish_server::clock::Clock::now(c.as_ref()),
        )
        .unwrap(),
    );
    Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        vis,
        c,
        nav_config(),
    )
}

fn battery(f: &Fx) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    let repos: Vec<String> = f
        .manifest
        .repos
        .iter()
        .map(|r| r.repo_id.clone())
        .chain([
            "fixtures/nope".to_string(),
            "fixtures/zeta".to_string(),
            "fixtures/omega".to_string(),
        ])
        .collect();
    let golden = fixtures::golden().unwrap();
    for g in golden.iter().filter(|g| !g.query.is_regex) {
        out.push((
            "search_code",
            json!({"query": g.query.pattern, "regex": false}),
        ));
        out.push((
            "search_code",
            json!({"query": g.query.pattern, "regex": false, "refs": ["refs/**"], "mode": "repo_counts"}),
        ));
    }
    for q in [
        "healthHandler",
        "retries",
        "HttpClient",
        "FEATURE_X",
        "func",
    ] {
        out.push(("search_code", json!({"query": q, "refs": ["refs/**"]})));
        // Ranked order (ranking §7.3), with ranked per-repo caps.
        out.push((
            "search_code",
            json!({"query": q, "refs": ["refs/**"], "order": "rank"}),
        ));
        out.push((
            "search_code",
            json!({"query": q, "refs": ["refs/**"], "order": "rank", "k": 2, "per_repo_limit": 1}),
        ));
        out.push((
            "search_code",
            json!({"query": q, "refs": ["refs/**"], "context": 4}),
        ));
        out.push((
            "search_code",
            json!({"query": q, "scope": {"repos": ["fixtures/alpha"]}, "refs": ["refs/**"]}),
        ));
        // D37: a scope inside the target's view that leaves the hidden
        // repos out, and a pattern scope.
        out.push((
            "search_code",
            json!({"query": q, "scope": {"repos": ["fixtures/vendorer", "fixtures/edge"]}}),
        ));
        out.push((
            "search_code",
            json!({"query": q, "scope": {"repos": ["fixtures/zeta", "fixtures/omega"]}}),
        ));
        out.push(("explain_query", json!({"query": q, "refs": ["refs/**"]})));
        out.push((
            "lf_nav_definitions",
            json!({"symbol": q, "refs": ["refs/**"], "response_format": "detailed"}),
        ));
        out.push((
            "lf_nav_references",
            json!({"symbol": q, "refs": ["refs/**"], "response_format": "detailed"}),
        ));
    }
    // The outline (web-ui.md §16.3) of visible and hidden files.
    for repo in &repos {
        for (rf, path) in [
            (None, "README.md"),
            (None, "src/http_client.go"),
            (Some("main"), "src/http_client.go"),
            (Some("refs/heads/feature-x"), "src/feature_x.go"),
            (None, "no/such.go"),
        ] {
            let mut a = json!({"repo": repo, "path": path});
            if let Some(r) = rf {
                a["ref"] = json!(r);
            }
            out.push((lanternfish_server::nav::OUTLINE, a.clone()));
            // The same call on the agents' transport (D47 item 1).
            out.push((AGENT_OUTLINE, a));
        }
    }
    for pattern in ["**", "**/*.go", "src/*"] {
        out.push(("glob", json!({"pattern": pattern, "refs": ["refs/**"]})));
        out.push((
            "glob",
            json!({"pattern": pattern, "scope": {"repos": ["fixtures/alpha", "fixtures/alpha-fork"]}}),
        ));
    }
    for repo in &repos {
        out.push(("list_refs", json!({"repo": repo})));
        out.push(("list_tree", json!({"repo": repo, "depth": 3})));
        out.push((
            "read_file",
            json!({"repo": repo, "path": "README.md", "limit": 5}),
        ));
        out.push((
            "read_file",
            json!({"repo": repo, "ref": "main", "path": "README.md"}),
        ));
        // Review item 9: an explicit HEAD.
        out.push((
            "read_file",
            json!({"repo": repo, "ref": "HEAD", "path": "README.md", "limit": 3}),
        ));
        out.push((
            "list_tree",
            json!({"repo": repo, "ref": "HEAD", "depth": 1}),
        ));
        out.push((
            "where_else",
            json!({"target": {"file": {"repo": repo, "path": "README.md"}}}),
        ));
    }
    out.push(("where_else", json!({"target": {"snippet": "package main"}})));
    out.push((
        "where_else",
        json!({"target": {"snippet": "package main"}, "refs": ["refs/**"],
               "scope": {"repos": ["fixtures/alpha", "fixtures/zeta", "fixtures/omega"]}}),
    ));
    for (name, _) in refs_of(f, "fixtures/alpha-fork") {
        out.push((
            "list_tree",
            json!({"repo": "fixtures/alpha-fork", "ref": name}),
        ));
    }
    // list_repos (web UI v2): the whole list, filters that hold and that
    // leave out the hidden and store-only repos, and cursors and page
    // boundaries around them.
    for a in [
        json!({}),
        json!({"match": "alpha"}),
        json!({"match": "zeta"}),
        json!({"match": "edge"}),
        json!({"match": "OMEGA"}),
        json!({"prefix": "fixtures/a"}),
        json!({"prefix": "fixtures/v"}),
        json!({"host": "fixtures"}),
        json!({"after": "fixtures/alpha"}),
        json!({"after": "fixtures/alpha-fork"}),
        json!({"after": "fixtures/omega"}),
        json!({"after": "fixtures/vendorer"}),
        json!({"after": "fixtures/zeta"}),
        json!({"limit": 1}),
        json!({"limit": 2}),
        json!({"limit": 1, "after": "fixtures/edge"}),
        json!({"limit": 2, "after": "fixtures/alpha-fork"}),
        json!({"limit": 1, "match": "a", "after": "fixtures/alpha"}),
    ] {
        out.push(("list_repos", a));
    }
    // Index-lag port: the definite-answer tools (A5), over every repo the
    // suite knows, hidden and store-only ones included.
    let claim =
        |repo: &str, q: &str| json!({"repo": repo, "kind": "contains", "subject": {"query": q}});
    let mut claims = Vec::new();
    for repo in &repos {
        claims.push(claim(repo, "func"));
        claims.push(claim(repo, "NoSuchTextAnywhere"));
    }
    claims.push(claim("fixtures/alpha@release-1.0", "NoSuchTextAnywhere"));
    claims.push(claim("fixtures/alpha@HEAD", "func"));
    // Review item 9: cite_check over every repo, hidden and store-only
    // ones included, and HEAD.
    for repo in &repos {
        for cite in [
            format!("{repo}@main:README.md"),
            format!("{repo}@HEAD:README.md#L1"),
        ] {
            let mut c = claim("fixtures/vendorer", "func");
            c["cite"] = json!(cite);
            claims.push(c);
        }
    }
    out.push(("verify_claims", json!({ "claims": claims })));
    for within in ["repo", "ref"] {
        for refs in [None, Some(json!(["refs/**"]))] {
            let mut a = json!({
                "terms": {"A": {"query": "func"}, "B": {"query": "NoSuchTextAnywhere"}},
                "expr": "A and not B", "within": within, "counts": true,
            });
            if let Some(r) = &refs {
                a["refs"] = r.clone();
            }
            out.push(("search_sets", a.clone()));
            a["expr"] = json!("B");
            out.push(("search_sets", a));
        }
    }
    // The Zoekt-shaped endpoint, status included (200 vs 422 is its
    // `complete`): default scope, all refs, one repo, a requested k.
    for q in [
        r#"{"Q": "func"}"#,
        r#"{"Q": "func r:fixtures/alpha"}"#,
        // D37: scopes that leave the hidden repos out, by name and by
        // pattern.
        r#"{"Q": "func r:fixtures/vendorer"}"#,
        r#"{"Q": "func r:edge"}"#,
        r#"{"Q": "func r:fixtures/zeta"}"#,
        r#"{"Q": "NoSuchTextAnywhere"}"#,
        r#"{"Q": "func", "Opts": {"MaxDocDisplayCount": 1}}"#,
    ] {
        out.push(("/api/search", json!({ "body": q })));
        // O4 (`docs/design/api-search-partial.md`): the same request with
        // disclosed partial results, asked in the body, by `?partial=`,
        // and as the deployment's default; and a request stricter than a
        // disclose default. Every entry is in every differential below.
        let mut v: Value = serde_json::from_str(q).unwrap();
        v["Opts"]["Lanternfish"] = json!({"Partial": "disclose"});
        out.push(("/api/search", json!({ "body": v.to_string() })));
        out.push((
            "/api/search",
            json!({ "body": q, "query": "partial=disclose" }),
        ));
        out.push(("/api/search", json!({ "body": q, "policy": "disclose" })));
        v["Opts"]["Lanternfish"] = json!({"Partial": "error"});
        out.push((
            "/api/search",
            json!({ "body": v.to_string(), "policy": "disclose" }),
        ));
    }
    out
}

/// The `/api/search` policy a battery entry runs under: the deployment's
/// `on_incomplete` from its `policy` key (default `error`).
fn api_policy(args: &Value) -> ApiSearchPolicy {
    match args["policy"].as_str() {
        Some("disclose") => ApiSearchPolicy {
            on_incomplete: PartialMode::Disclose,
            ..ApiSearchPolicy::default()
        },
        None => ApiSearchPolicy::default(),
        Some(x) => panic!("policy {x}"),
    }
}

fn call(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    // The agent tools are not in the default arm: called directly (no
    // dependency graph), as the deps arms would.
    let p = Principal::user(who);
    let direct = match tool {
        "verify_claims" => Some(lanternfish_server::claims::call(
            core,
            None,
            &p,
            args,
            CancelToken::new(),
        )),
        "search_sets" => Some(lanternfish_server::sets::call(
            core,
            None,
            &p,
            args,
            CancelToken::new(),
        )),
        "/api/search" => {
            let r = lanternfish_server::zoekt_api::api_search_with(
                core,
                &p,
                args["body"].as_str().unwrap().as_bytes(),
                args["query"].as_str(),
                &api_policy(args),
                CancelToken::new(),
            );
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            return json!({"status": r.status, "body": body});
        }
        _ => None,
    };
    if let Some(r) = direct {
        return match r {
            Ok(v) => json!({"ok": v, "text": ""}),
            Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
        };
    }
    // The outline on the web UI's transport (web-ui.md §16.3), and on the
    // agents' as [`AGENT_OUTLINE`] (D47 item 1).
    let (tool, ui) = match tool {
        AGENT_OUTLINE => (lanternfish_server::nav::OUTLINE, false),
        t => (t, t == lanternfish_server::nav::OUTLINE),
    };
    match tools::call_as(core, &p, tool, args, CancelToken::new(), ui) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

/// Run the battery and normalize snapshot tokens to first-appearance order.
fn run(core: &Core, who: &str, b: &[(&'static str, Value)]) -> Vec<Value> {
    let mut seq: Vec<Value> = b.iter().map(|(t, a)| call(core, who, t, a)).collect();
    let mut seen: Vec<String> = Vec::new();
    for v in &mut seq {
        let Some(t) = v["ok"]
            .get("snapshot")
            .and_then(Value::as_str)
            .map(String::from)
        else {
            continue;
        };
        let i = seen.iter().position(|x| *x == t).unwrap_or_else(|| {
            seen.push(t.clone());
            seen.len() - 1
        });
        let name = format!("T{i}");
        v["ok"]["snapshot"] = json!(name);
        let text = v["text"].as_str().unwrap().replace(&t, &name);
        v["text"] = json!(text);
    }
    seq
}

fn first_diff(a: &[Value], b: &[Value], bat: &[(&'static str, Value)]) -> Option<String> {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .zip(bat)
        .find(|((x, y), _)| x != y)
        .map(|((x, y), (t, args))| format!("{t} {args}\n  left:  {x}\n  right: {y}"))
}

#[test]
fn synced_view_equals_the_exact_allowlist_oracle() {
    let f = fixture();
    let b = battery(f);
    let synced = run(&synced_core(f, world(f, Variant::Base)), TARGET, &b);
    let oracle = run(&oracle_core(f), TARGET, &b);
    for v in synced.iter().filter_map(|v| v.get("ok")) {
        if v.get("index_lag_s").is_some() {
            assert_eq!(v["index_lag_s"], 0, "caught up: {v}");
        }
    }
    let norm = |seq: Vec<Value>| -> Vec<Value> {
        seq.into_iter()
            .map(|v| {
                serde_json::from_str(
                    &v.to_string()
                        .replace("\"perm_source\":\"synced\"", "\"perm_source\":\"static\"")
                        .replace("perm_source: synced", "perm_source: static")
                        // The nav tools' detailed text is pretty JSON.
                        .replace(
                            "\\\"perm_source\\\": \\\"synced\\\"",
                            "\\\"perm_source\\\": \\\"static\\\"",
                        )
                        .replace("\\\"index_lag_s\\\": 0,", "\\\"index_lag_s\\\": null,")
                        // The synced view tracks the index (TM-G10): caught
                        // up is 0 where the static view reports null.
                        .replace("\"index_lag_s\":0", "\"index_lag_s\":null"),
                )
                .map(|mut v: Value| {
                    // A disclose-mode `/api/search` 200 carries the
                    // `Lanternfish` block, with `index_lag_s` only where
                    // the view tracks the index: caught up (null above)
                    // is the static view's absent key.
                    if let Some(lf) = v["body"]["Lanternfish"].as_object_mut()
                        && lf.get("index_lag_s") == Some(&Value::Null)
                    {
                        lf.remove("index_lag_s");
                    }
                    v
                })
                .unwrap()
            })
            .collect()
    };
    let (s, o) = (norm(synced), norm(oracle));
    let oks = s.iter().filter(|v| v.get("ok").is_some()).count();
    assert!(
        oks > b.len() / 3,
        "the battery mostly answers ({oks}/{})",
        b.len()
    );
    if let Some(d) = first_diff(&s, &o, &b) {
        panic!("synced view differs from the exact allowlist:\n{d}");
    }
    // The ranked requests answer ranked, with rows (ranking §7.3).
    let ranked: Vec<&Value> = b
        .iter()
        .zip(&s)
        .filter(|((_, a), _)| a["order"] == "rank")
        .map(|(_, v)| v)
        .collect();
    assert!(
        ranked
            .iter()
            .all(|v| v["ok"]["rank"]["profile"] == "strict"),
        "{ranked:?}"
    );
    let rows: usize = ranked
        .iter()
        .map(|v| v["ok"]["results"].as_array().map_or(0, Vec::len))
        .sum();
    assert!(rows > 0, "{ranked:?}");
    // And the private repo's content never shows: alpha's README line.
    let all = serde_json::to_string(&s).unwrap();
    assert!(s.iter().any(|v| v["ok"]["perm_source"] == "static"));
    let alpha_only = refs_of(f, "fixtures/alpha");
    for (_, commit) in alpha_only {
        let shared = f
            .manifest
            .repos
            .iter()
            .filter(|r| r.repo_id != "fixtures/alpha")
            .any(|r| r.refs.iter().any(|x| x.commit == commit));
        if !shared {
            assert!(!all.contains(&commit), "a commit only alpha holds leaked");
        }
    }
}

#[test]
fn changes_the_target_cannot_see_change_nothing() {
    let f = fixture();
    let b = battery(f);
    // Third leak review, LOW 3: the stale variants record when the tip
    // left the served commit (seeded before the move); the unrecorded one
    // does not.
    let alpha = &f.keys["fixtures/alpha"];
    let left = |v| !world(f, v).tip_left(alpha).is_empty();
    assert!(left(Variant::HiddenStale) && left(Variant::HiddenStalePastBound));
    assert!(left(Variant::HiddenDeletedPastBound));
    assert!(!left(Variant::HiddenStaleUnrecorded));
    let base = run(&synced_core(f, world(f, Variant::Base)), TARGET, &b);
    for v in [
        Variant::OtherGrant,
        Variant::OtherClass,
        Variant::PrivatePending,
        Variant::PrivateAbsent,
        Variant::OtherLinkToggled,
        Variant::PrivateSyncError,
        Variant::HiddenClassSyncError,
        Variant::HiddenPending,
        Variant::HiddenUnfetched,
        Variant::HiddenEmpty,
        Variant::HiddenQuarantinedFirst,
        Variant::HiddenExcluded,
        Variant::HiddenOverdue,
        Variant::HiddenQuarantined,
        Variant::HiddenDefaultMoved,
        Variant::HiddenStale,
        Variant::HiddenStaleUnrecorded,
        Variant::HiddenDisabled,
        Variant::HiddenDisabledUnfetched,
        Variant::HiddenNoCloneUrl,
        Variant::HiddenMaintenance,
        Variant::HiddenStalePastBound,
        Variant::HiddenDeletedPastBound,
        Variant::HiddenNeverChecked,
        Variant::HiddenDefaultAbsent,
        Variant::HiddenDefaultHeld,
        Variant::ClassNoDefault,
        Variant::HiddenUnnameable,
        Variant::ClassUnnameable,
        Variant::HiddenBbcOlder,
        Variant::HiddenBbcAgedOut,
    ] {
        let got = run(&synced_core(f, world(f, v)), TARGET, &b);
        if let Some(d) = first_diff(&base, &got, &b) {
            panic!("{v:?} changed the target's responses:\n{d}");
        }
    }
    // Review NIT-2: the same hidden repos after a pass longer than the
    // bound, so the N1 branch (the long pass's start is the trigger) is
    // compared byte for byte too. The baseline carries the lit hint, so
    // the comparison is not vacuous; the zero-length base does not.
    let lit = "host bb: permissions older than 86400s";
    assert!(!serde_json::to_string(&base).unwrap().contains(lit));
    let long_base = run(&synced_core(f, world(f, Variant::BbcLongPass)), TARGET, &b);
    assert!(
        serde_json::to_string(&long_base).unwrap().contains(lit),
        "the long pass lights the bb hint"
    );
    for v in [
        Variant::HiddenBbcOlderLongPass,
        Variant::HiddenBbcAgedOutLongPass,
    ] {
        let got = run(&synced_core(f, world(f, v)), TARGET, &b);
        if let Some(d) = first_diff(&long_base, &got, &b) {
            panic!("{v:?} changed the target's responses:\n{d}");
        }
    }
    // An unfetched repo under a grant the target cannot use (stale,
    // suspended, Pending) discloses nothing beyond the grant's own state.
    for (v, quiet) in [
        (Variant::UnfetchedStaleGrant, Variant::StaleGrantQuiet),
        (
            Variant::UnfetchedSuspendedGrant,
            Variant::SuspendedGrantQuiet,
        ),
        (Variant::UnfetchedPendingGrant, Variant::PendingGrantQuiet),
    ] {
        let want = run(&synced_core(f, world(f, quiet)), TARGET, &b);
        let got = run(&synced_core(f, world(f, v)), TARGET, &b);
        if let Some(d) = first_diff(&want, &got, &b) {
            panic!("{v:?} disclosed the repo's lag state:\n{d}");
        }
    }
    // Each index-lag variant does change the responses of a principal
    // who can read what it touches (bob reads alpha and zeta; carol reads
    // the Gerrit repo's c2), so the battery can see it.
    let bob_base = run(&synced_core(f, world(f, Variant::Base)), "bob", &b);
    let carol_base = run(&synced_core(f, world(f, Variant::Base)), "carol", &b);
    for v in [
        Variant::HiddenUnfetched,
        Variant::HiddenEmpty,
        Variant::HiddenQuarantinedFirst,
        Variant::HiddenExcluded,
        Variant::HiddenOverdue,
        Variant::HiddenQuarantined,
        Variant::HiddenDefaultMoved,
        Variant::HiddenStale,
        Variant::HiddenStaleUnrecorded,
        Variant::HiddenDisabled,
        Variant::HiddenDisabledUnfetched,
        Variant::HiddenNoCloneUrl,
        Variant::HiddenMaintenance,
        Variant::HiddenStalePastBound,
        Variant::HiddenDeletedPastBound,
        Variant::HiddenNeverChecked,
        Variant::HiddenDefaultHeld,
        Variant::HiddenDefaultAbsent,
    ] {
        let got = run(&synced_core(f, world(f, v)), "bob", &b);
        assert!(
            first_diff(&bob_base, &got, &b).is_some(),
            "{v:?} is invisible to bob too: the battery cannot see it"
        );
    }
    let carol = run(
        &synced_core(f, world(f, Variant::HiddenDefaultMoved)),
        "carol",
        &b,
    );
    assert!(first_diff(&carol_base, &carol, &b).is_some());
    let class_stale = run(
        &synced_core(f, world(f, Variant::ClassRepoStale)),
        TARGET,
        &b,
    );
    assert!(
        first_diff(
            &run(&synced_core(f, world(f, Variant::Base)), TARGET, &b),
            &class_stale,
            &b
        )
        .is_some()
    );
    // The same state
    // on the same repo, read whole by carol in Repo mode.
    let carol_repo = run(
        &synced_core(f, world(f, Variant::ForkRepoMode)),
        "carol",
        &b,
    );
    let carol = run(
        &synced_core(f, world(f, Variant::ForkRepoModeStale)),
        "carol",
        &b,
    );
    assert!(
        carol_repo
            .iter()
            .any(|v| v.to_string().contains("fixtures/alpha-fork")),
        "carol reads the Gerrit repo in Repo mode"
    );
    assert!(
        first_diff(&carol_repo, &carol, &b).is_some(),
        "the Gerrit repo's repo-level state is invisible to its whole-repo reader"
    );
    // The grant-state variants' control: the same repos under a fresh
    // grant do change the target's responses.
    let fresh = run(
        &synced_core(f, world(f, Variant::TargetUnfetched)),
        TARGET,
        &b,
    );
    assert!(first_diff(&base, &fresh, &b).is_some());
    // The granted world does differ (the suite can see a change).
    let granted = run(
        &synced_core(f, world(f, Variant::TargetGranted)),
        TARGET,
        &b,
    );
    assert!(first_diff(&base, &granted, &b).is_some());
}

#[test]
fn revocation_applies_to_the_next_call() {
    let f = fixture();
    let store = world(f, Variant::TargetGranted);
    let core = synced_core(f, store.clone());
    let args = json!({"repo": "fixtures/alpha"});
    let before = call(&core, TARGET, "list_refs", &args);
    assert!(before.get("ok").is_some(), "{before}");
    store.unlink(&hid("ga"), "100");
    let after = call(&core, TARGET, "list_refs", &args);
    let nope = call(
        &core,
        TARGET,
        "list_refs",
        &json!({"repo": "fixtures/nope"}),
    );
    assert!(after.get("err").is_some(), "{after}");
    assert_eq!(
        after["err"]["code"], nope["err"]["code"],
        "a revoked repo answers like a nonexistent one"
    );
    // The envelope reports the synced source, fresh permissions and the
    // host-level disclosure that names no repo.
    let ok = call(&core, TARGET, "search_code", &json!({"query": "func"}));
    assert_eq!(ok["ok"]["perm_source"], "synced");
    assert_eq!(ok["ok"]["perm_staleness_s"], 0);
    assert_eq!(
        ok["ok"]["complete"], false,
        "a perm_stale disclosure is a shortfall"
    );
    let skipped = ok["ok"]["skipped"].as_array().unwrap();
    let d: Vec<&Value> = skipped
        .iter()
        .filter(|s| s["reason"] == "perm_stale")
        .collect();
    assert_eq!(d.len(), 1, "{skipped:?}");
    assert!(d[0].get("scope").is_none());
    assert_eq!(
        d[0]["suggested"]["hint"],
        "host ga: not linked to an account on this host"
    );
    // The Zoekt-shaped endpoint has no `complete`, so the same disclosure
    // is its 422, never a 200 with a list that may be short; with or
    // without a requested k.
    for body in [
        br#"{"Q": "func"}"#.as_slice(),
        br#"{"Q": "func", "Opts": {"MaxDocDisplayCount": 1}}"#.as_slice(),
    ] {
        let r = lanternfish_server::zoekt_api::api_search(
            &core,
            &Principal::user(TARGET),
            body,
            CancelToken::new(),
        );
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(r.status, 422, "{v}");
        assert_eq!(r.outcome.complete, Some(false));
        assert_eq!(v["Lanternfish"]["complete"], false);
        assert!(v["Error"].as_str().unwrap().contains("perm_stale"), "{v}");
        let d: Vec<&Value> = v["Lanternfish"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == "perm_stale")
            .collect();
        assert_eq!(d.len(), 1, "{v}");
    }
}

/// TM-G8 (security-gaps §3.4): an open sync error on a repo the target can
/// see is one `sync_error` entry scoped to that repo (no ref, object or
/// msg-id) and makes the response incomplete, on the MCP tools and the
/// Zoekt-shaped endpoint; one on a hidden repo is byte-identical to none
/// (the differential case above); clearing it restores the response.
#[test]
fn a_visible_repos_sync_error_is_disclosed_and_a_hidden_ones_is_not() {
    let f = fixture();
    let b = battery(f);
    let store = world(f, Variant::Base);
    let core = synced_core(f, store.clone());
    let base = run(&core, TARGET, &b);
    let vendorer = &f.keys["fixtures/vendorer"];
    let fork = &f.keys["fixtures/alpha-fork"];
    store.sync_error(vendorer, Some(t0()), &["refs/heads/main"]);
    // A Gerrit `Classes` repo counts when a failed ref is in a class the
    // target sees (refs[0] is in c1).
    let fork_refs = refs_of(f, "fixtures/alpha-fork");
    store.sync_error(fork, Some(t0()), &[&fork_refs[0].0, &fork_refs[1].0]);
    let ok = call(&core, TARGET, "search_code", &json!({"query": "func"}));
    assert_eq!(ok["ok"]["complete"], false);
    let errs: Vec<&Value> = ok["ok"]["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "sync_error")
        .collect();
    let repos: Vec<&str> = errs
        .iter()
        .map(|e| e["scope"]["repo"].as_str().unwrap())
        .collect();
    assert_eq!(
        repos,
        ["fixtures/alpha-fork", "fixtures/vendorer"],
        "{errs:?}"
    );
    for e in &errs {
        assert!(e["scope"].get("ref").is_none(), "{e}");
        let hint = e["suggested"]["hint"].as_str().unwrap();
        assert!(
            hint.starts_with("the host's latest objects failed integrity checks"),
            "{hint}"
        );
        assert!(!hint.contains("hasDotgit"), "{hint}");
    }
    let lr = call(
        &core,
        TARGET,
        "list_refs",
        &json!({"repo": "fixtures/vendorer"}),
    );
    assert_eq!(lr["ok"]["complete"], false, "{lr}");
    let r = lanternfish_server::zoekt_api::api_search(
        &core,
        &Principal::user(TARGET),
        br#"{"Q": "func"}"#,
        CancelToken::new(),
    );
    assert_eq!(r.status, 422);
    // O4, disclose mode: a 200 naming both, one skipped shard per repo;
    // bob is told of vendorer only.
    let (st, v) = api_disclose(&core, TARGET, "func");
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["Lanternfish"]["complete"], false, "{v}");
    assert_eq!(v["Result"]["ShardsSkipped"], 2, "{v}");
    let (st, v) = api_disclose(&core, "bob", "func");
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["Result"]["ShardsSkipped"], 1, "{v}");
    assert_eq!(skips(&v["Lanternfish"], "sync_error").len(), 1, "{v}");
    // Bob does not see alpha-fork's classes: his response names vendorer
    // only.
    let bob = call(&core, "bob", "search_code", &json!({"query": "func"}));
    let bob_repos: Vec<&str> = bob["ok"]["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "sync_error")
        .map(|e| e["scope"]["repo"].as_str().unwrap())
        .collect();
    assert_eq!(bob_repos, ["fixtures/vendorer"], "{bob}");
    // Only a c2 ref failed: carol (c1 and c2) is told, the target (c1
    // only) is not.
    store.sync_error(vendorer, None, &[]);
    store.sync_error(fork, Some(t0()), &[&fork_refs[1].0]);
    let named = |who: &str| -> Vec<String> {
        let r = call(&core, who, "search_code", &json!({"query": "func"}));
        r["ok"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == "sync_error")
            .map(|e| e["scope"]["repo"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(named("carol"), ["fixtures/alpha-fork"]);
    assert!(named(TARGET).is_empty());
    let (st, v) = api_disclose(&core, "carol", "func");
    assert_eq!((st, &v["Result"]["ShardsSkipped"]), (200, &json!(1)), "{v}");
    let (st, v) = api_disclose(&core, TARGET, "func");
    assert_eq!(
        (st, &v["Lanternfish"]["complete"]),
        (200, &json!(true)),
        "{v}"
    );
    assert_eq!(v["Result"]["ShardsSkipped"], 0, "{v}");
    if let Some(d) = first_diff(&base, &run(&core, TARGET, &b), &b) {
        panic!("a sync error in a hidden class reached the target:\n{d}");
    }
    // Cleared (the next good commit): byte-identical to before.
    store.sync_error(fork, None, &[]);
    let after = run(&core, TARGET, &b);
    if let Some(d) = first_diff(&base, &after, &b) {
        panic!("a cleared sync error left a trace:\n{d}");
    }
}

fn skips<'a>(v: &'a Value, reason: &str) -> Vec<&'a Value> {
    v["skipped"]
        .as_array()
        .map(|a| a.iter().filter(|s| s["reason"] == reason).collect())
        .unwrap_or_default()
}

/// TM-G10 (security-gaps §5): refs and repos the target **can** see that
/// are synced but not indexed are disclosed as `ref_not_indexed`
/// (`complete: false`, `index_lag_s` from the observation time, the error
/// code on single-ref tools, 422 on `/api/search`); a moved served ref
/// only lags; a policy drop answers for its exact name only; another
/// principal never sees them; resolving them restores the base response
/// byte for byte.
#[test]
fn a_visible_pending_ref_is_disclosed_and_a_hidden_one_is_not() {
    let f = fixture();
    let b = battery(f);
    let store = world(f, Variant::Base);
    let core = synced_core(f, store.clone());
    let base = run(&core, TARGET, &b);
    let vendorer = &f.keys["fixtures/vendorer"];
    let fork = &f.keys["fixtures/alpha-fork"];
    let (main, main_commit) = refs_of(f, "fixtures/vendorer").remove(0);
    store.repo_meta(vendorer, "fixtures/vendorer", Some(&main));
    store.tip_observed(vendorer, "refs/heads/new", Some(&"a".repeat(40)), ago(30));
    store.drop_ref(vendorer, "refs/heads/capped", DropReason::RefCap);
    // A new ref in the target's Gerrit class c1.
    let mut classes: Vec<(String, String)> = refs_of(f, "fixtures/alpha-fork")
        .into_iter()
        .enumerate()
        .map(|(i, (n, _))| (n, if i == 0 { "c1" } else { "c2" }.to_string()))
        .collect();
    classes.push(("refs/heads/new-c1".into(), "c1".into()));
    let pairs: Vec<(&str, &str)> = classes
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    store.classes(fork, Some(AclMode::Classes), &pairs);
    store.tip_observed(fork, "refs/heads/new-c1", Some(&"c".repeat(40)), ago(20));
    // A store-only repo granted to the target.
    let zeta = zeta_key();
    store.repo(&zeta, RepoVis::Private);
    store.repo_meta(&zeta, "fixtures/zeta", Some("refs/heads/main"));
    store.repo_snapshot(&zeta, t0(), &[(acct("100"), unit(&zeta))]);
    store.tip_observed(&zeta, "refs/heads/main", Some(&"b".repeat(40)), ago(45));

    let named = |who: &str, repo: &str, rf: &str| {
        call(
            &core,
            who,
            "search_code",
            &json!({"query": "func", "scope": {"repos": [repo]}, "refs": [rf]}),
        )
    };
    let v = &named(TARGET, "fixtures/vendorer", "refs/heads/new")["ok"];
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(v["index_lag_s"], 30, "{v}");
    let s = skips(v, "ref_not_indexed");
    assert_eq!(s.len(), 1, "{v}");
    assert_eq!(
        s[0]["scope"],
        json!({"repo": "fixtures/vendorer", "ref": "refs/heads/new"})
    );
    assert_eq!(
        s[0]["suggested"]["hint"],
        "synced, not yet indexed; retry after index_lag_s"
    );
    // Glob: the pending ref is listed next to what is served.
    let v = &named(TARGET, "fixtures/vendorer", "refs/heads/*")["ok"];
    assert_eq!(skips(v, "ref_not_indexed").len(), 1, "{v}");
    assert_eq!(v["complete"], false);
    // A policy drop answers for its exact name, never under a glob.
    let v = &named(TARGET, "fixtures/vendorer", "refs/heads/capped")["ok"];
    let s = skips(v, "ref_not_indexed");
    assert_eq!(
        s[0]["suggested"]["hint"], "not indexed by policy (ref_cap)",
        "{v}"
    );
    let v = &named(TARGET, "fixtures/vendorer", "refs/heads/cap*")["ok"];
    assert!(skips(v, "ref_not_indexed").is_empty(), "{v}");
    // The Gerrit class the target holds.
    let v = &named(TARGET, "fixtures/alpha-fork", "refs/heads/*")["ok"];
    let s = skips(v, "ref_not_indexed");
    assert_eq!(s.len(), 1, "{v}");
    assert_eq!(s[0]["scope"]["ref"], "refs/heads/new-c1");
    assert_eq!(v["index_lag_s"], 20, "scoped to alpha-fork: {v}");
    // Single-ref tools: the error code, with the lag in the detail.
    let e = call(
        &core,
        TARGET,
        "read_file",
        &json!({"repo": "fixtures/vendorer", "ref": "new", "path": "README.md"}),
    );
    assert_eq!(e["err"]["error"]["code"], "ref_not_indexed", "{e}");
    assert!(
        e["err"]["error"]["detail"]
            .as_str()
            .unwrap()
            .contains("about 30 s behind"),
        "{e}"
    );
    let e = call(
        &core,
        TARGET,
        "list_tree",
        &json!({"repo": "fixtures/zeta"}),
    );
    assert_eq!(e["err"]["error"]["code"], "ref_not_indexed", "{e}");
    let lr = &call(
        &core,
        TARGET,
        "list_refs",
        &json!({"repo": "fixtures/vendorer"}),
    )["ok"];
    assert_eq!(skips(lr, "ref_not_indexed").len(), 1, "{lr}");
    assert_eq!(lr["complete"], false);
    // The default scope over every visible repo names the new repo, and
    // the unscoped lag is the largest visible one.
    let all = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert!(
        skips(all, "ref_not_indexed")
            .iter()
            .any(|s| s["scope"] == json!({"repo": "fixtures/zeta"})),
        "{all}"
    );
    assert_eq!(all["index_lag_s"], 45, "{all}");
    let r = lanternfish_server::zoekt_api::api_search(
        &core,
        &Principal::user(TARGET),
        br#"{"Q": "func"}"#,
        CancelToken::new(),
    );
    let body: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(r.status, 422, "{body}");
    assert_eq!(body["Lanternfish"]["index_lag_s"], 45, "{body}");

    // An `owner/name` shorthand resolves a pending repo too (exactly as
    // it would a served one); for bob, who has no grant, it answers like
    // a name that does not exist.
    let omega = RepoKey::new(hid("ga"), HostRepoId::new("omega").unwrap());
    store.repo(&omega, RepoVis::Private);
    store.repo_meta(
        &omega,
        "ga.example.test/team/omega",
        Some("refs/heads/main"),
    );
    store.repo_snapshot(&omega, t0(), &[(acct("100"), unit(&omega))]);
    store.tip_observed(&omega, "refs/heads/main", Some(&"b".repeat(40)), ago(5));
    let e = call(&core, TARGET, "list_refs", &json!({"repo": "team/omega"}));
    assert_eq!(e["err"]["error"]["code"], "ref_not_indexed", "{e}");
    let v = &call(
        &core,
        TARGET,
        "search_code",
        &json!({"query": "func", "scope": {"repos": ["team/omega"]}}),
    )["ok"];
    assert_eq!(
        skips(v, "ref_not_indexed")[0]["scope"],
        json!({"repo": "ga.example.test/team/omega"}),
        "{v}"
    );
    assert_eq!(v["index_lag_s"], 5, "{v}");
    let bob_omega = call(&core, "bob", "list_refs", &json!({"repo": "team/omega"}));
    let bob_nope = call(&core, "bob", "list_refs", &json!({"repo": "team/nope"}));
    assert_eq!(
        bob_omega.to_string().replace("omega", "X"),
        bob_nope.to_string().replace("nope", "X")
    );
    store.set_repo_state(&omega, lanternfish_scm::store::RepoState::Gone);

    // A moved served ref lags but is not a skip.
    store.tip_observed(vendorer, "refs/heads/new", None, ago(0));
    store.drop_ref(vendorer, "refs/heads/capped", DropReason::RefCap);
    store.tip_observed(vendorer, &main, Some(&"f".repeat(40)), ago(12));
    let v = &named(TARGET, "fixtures/vendorer", &main)["ok"];
    assert_eq!(v["index_lag_s"], 12, "{v}");
    assert!(skips(v, "ref_not_indexed").is_empty(), "{v}");

    // bob sees vendorer (and zeta is not his): his responses name none of
    // the target's pending refs.
    let bob = &call(&core, "bob", "search_code", &json!({"query": "func"}))["ok"];
    assert!(skips(bob, "ref_not_indexed").is_empty(), "{bob}");

    // Resolved: byte-identical to the base world.
    store.tip_observed(vendorer, &main, Some(&main_commit), ago(0));
    store.tip_observed(vendorer, "refs/heads/capped", None, ago(0));
    store.tip_observed(fork, "refs/heads/new-c1", None, ago(0));
    store.set_repo_state(&zeta, lanternfish_scm::store::RepoState::Gone);
    let after = run(&core, TARGET, &b);
    if let Some(d) = first_diff(&base, &after, &b) {
        panic!("a resolved pending ref left a trace:\n{d}");
    }
}

fn api(core: &Core, who: &str, body: &[u8]) -> (u16, Value) {
    let r = lanternfish_server::zoekt_api::api_search(
        core,
        &Principal::user(who),
        body,
        CancelToken::new(),
    );
    (r.status, serde_json::from_slice(&r.body).unwrap())
}

/// `/api/search` for `Q` with disclosed partial results asked in the
/// body (O4).
fn api_disclose(core: &Core, who: &str, q: &str) -> (u16, Value) {
    let body = json!({"Q": q, "Opts": {"Lanternfish": {"Partial": "disclose"}}});
    api(core, who, body.to_string().as_bytes())
}

/// The raw `/api/search` reply (status and body bytes) of `body` under
/// `policy`.
fn api_raw(core: &Core, who: &str, body: &str, policy: &ApiSearchPolicy) -> (u16, Vec<u8>) {
    let r = lanternfish_server::zoekt_api::api_search_with(
        core,
        &Principal::user(who),
        body.as_bytes(),
        None,
        policy,
        CancelToken::new(),
    );
    (r.status, r.body)
}

/// O4 (`docs/design/api-search-partial.md` §4): in disclose mode a
/// principal who cannot see a broken repo or ref gets, byte for byte,
/// what it gets where the repo does not exist at all (`PrivateAbsent`)
/// and where nothing is broken (`Base`): status, `ShardsSkipped`,
/// `skipped`, `complete`, `index_lag_s`. Includes `Classes` mode (a
/// `sync_error` and pending refs on refs of a class the target lacks).
/// The positive control: a principal who can see the state gets a 200
/// with `complete: false`, the skip named and a nonzero `ShardsSkipped`
/// where error mode answers 422.
#[test]
fn disclose_mode_hidden_broken_equals_absent() {
    let f = fixture();
    let disclose = ApiSearchPolicy {
        on_incomplete: PartialMode::Disclose,
        ..ApiSearchPolicy::default()
    };
    let bodies = [
        r#"{"Q": "func"}"#,
        r#"{"Q": "func r:fixtures/alpha"}"#,
        r#"{"Q": "func r:alpha-fork"}"#,
        r#"{"Q": "func", "Opts": {"MaxDocDisplayCount": 1}}"#,
        r#"{"Q": "NoSuchTextAnywhere"}"#,
    ];
    let answers = |v: Variant, who: &str| -> Vec<(u16, Vec<u8>)> {
        let core = synced_core(f, world(f, v));
        bodies
            .iter()
            .map(|b| api_raw(&core, who, b, &disclose))
            .collect()
    };
    let absent = answers(Variant::PrivateAbsent, TARGET);
    assert_eq!(absent, answers(Variant::Base, TARGET));
    assert!(absent.iter().all(|(st, _)| *st == 200));
    let bob_base = answers(Variant::Base, "bob");
    let carol_base = answers(Variant::Base, "carol");
    for v in [
        Variant::PrivateSyncError,
        Variant::HiddenClassSyncError,
        Variant::HiddenPending,
        Variant::HiddenUnfetched,
        Variant::HiddenQuarantinedFirst,
        Variant::HiddenExcluded,
        Variant::HiddenOverdue,
        Variant::HiddenQuarantined,
        Variant::HiddenDefaultMoved,
        Variant::HiddenDefaultHeld,
        Variant::HiddenStale,
        Variant::HiddenStalePastBound,
        Variant::HiddenDeletedPastBound,
        Variant::HiddenMaintenance,
        Variant::HiddenDisabled,
        Variant::ClassNoDefault,
        Variant::HiddenUnnameable,
        Variant::ClassUnnameable,
    ] {
        let got = answers(v, TARGET);
        for ((b, x), y) in bodies.iter().zip(&absent).zip(&got) {
            assert!(
                x == y,
                "{v:?} {b}: hidden differs from absent in disclose mode\n  absent: {} {}\n  hidden: {} {}",
                x.0,
                String::from_utf8_lossy(&x.1),
                y.0,
                String::from_utf8_lossy(&y.1)
            );
        }
    }
    // Positive controls: the reader of the state is told, never shown a
    // short list as complete.
    for (v, who, base) in [
        (Variant::PrivateSyncError, "bob", &bob_base),
        (Variant::HiddenPending, "bob", &bob_base),
        (Variant::HiddenUnfetched, "bob", &bob_base),
        (Variant::HiddenOverdue, "bob", &bob_base),
        (Variant::HiddenQuarantined, "bob", &bob_base),
        (Variant::HiddenStalePastBound, "bob", &bob_base),
        (Variant::HiddenClassSyncError, "carol", &carol_base),
    ] {
        let got = answers(v, who);
        assert_ne!(&got, base, "{v:?}: invisible to {who} too");
        let (st, body) = &got[0];
        let body: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(*st, 200, "{v:?} {who}: {body}");
        assert_eq!(
            body["Lanternfish"]["complete"], false,
            "{v:?} {who}: {body}"
        );
        assert!(
            body["Result"]["ShardsSkipped"].as_u64().unwrap() >= 1,
            "{v:?} {who}: {body}"
        );
        let core = synced_core(f, world(f, v));
        let (st, _) = api_raw(&core, who, bodies[0], &ApiSearchPolicy::default());
        assert_eq!(st, 422, "{v:?} {who}: error mode");
    }
}

/// [`synced_core`] with the agent tools' `[serve.tools]` policy (R92).
fn synced_core_tools(f: &Fx, store: Arc<MemPermStore>, policy: OnIncompletePolicy) -> Core {
    let c = clock();
    let vis = SyncedVisibility::new(
        store,
        c.clone(),
        SyncedConfig {
            max_staleness: Duration::from_secs(86_400),
            host_max_staleness: Default::default(),
            public_visible_to_all: true,
            cache_ttl: Duration::from_secs(30),
            mirrors_root: f.root.clone(),
        },
    );
    Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(vis),
        c,
        CoreConfig {
            on_incomplete: policy,
            ..nav_config()
        },
    )
}

/// R92 (`docs/design/r92-on-incomplete.md` §5): `on_incomplete` adds no
/// leak. For every hidden-state variant, the target's answers (status,
/// error or envelope, text) under the default, `"disclose"` and `"error"`
/// per call, and under an `"error"` deployment default, are byte for byte
/// those of the world where the hidden repo does not exist: both with
/// nothing visible broken (complete answers, which error mode passes) and
/// with a visible repo overdue (incomplete answers, which error mode
/// refuses with the `incomplete` error naming the skips). The positive
/// control: a principal who can see the broken state is refused in error
/// mode and told in disclose mode.
#[test]
fn tools_on_incomplete_hidden_equals_absent() {
    let f = fixture();
    let calls = [
        ("search_code", json!({"query": "func"})),
        ("search_code", json!({"query": "func", "k": 1})),
        (
            "search_code",
            json!({"query": "func", "refs": ["refs/**"], "k": null}),
        ),
        ("search_code", json!({"query": "NoSuchTextAnywhere"})),
        ("glob", json!({"pattern": "**/*.go", "refs": ["refs/**"]})),
        ("list_repos", json!({})),
        ("where_else", json!({"target": {"snippet": "func"}})),
    ];
    let mut battery: Vec<(&'static str, Value)> = Vec::new();
    for (tool, a) in &calls {
        battery.push((tool, a.clone()));
        for mode in ["disclose", "error"] {
            let mut m = a.clone();
            m["on_incomplete"] = json!(mode);
            battery.push((tool, m));
        }
    }
    let policies = [
        OnIncompletePolicy::default(),
        OnIncompletePolicy {
            on_incomplete: PartialMode::Error,
            allow_partial_request: true,
        },
    ];
    // `visible_gap`: the target's own vendorer is overdue on its host
    // (`index_stale`), so every answer over it is incomplete.
    let answers = |v: Variant, who: &str, visible_gap: bool, policy: OnIncompletePolicy| {
        let m = world(f, v);
        if visible_gap {
            m.poll(
                &f.keys["fixtures/vendorer"],
                ago(90_000),
                polled(ago(80_000), 7),
            );
        }
        // Cursors are opaque per-core handles, like snapshot tokens:
        // normalized to first-appearance order.
        let mut seq = run(&synced_core_tools(f, m, policy), who, &battery);
        let mut seen: Vec<String> = Vec::new();
        for v in &mut seq {
            let Some(c) = v["ok"]
                .get("cursor")
                .and_then(Value::as_str)
                .map(String::from)
            else {
                continue;
            };
            let i = seen.iter().position(|x| *x == c).unwrap_or_else(|| {
                seen.push(c.clone());
                seen.len() - 1
            });
            let name = format!("C{i}");
            v["ok"]["cursor"] = json!(name);
            let text = v["text"].as_str().unwrap().replace(&c, &name);
            v["text"] = json!(text);
        }
        seq
    };
    let refused = |seq: &[Value]| {
        seq.iter()
            .filter(|v| v["err"]["error"]["code"] == "incomplete")
            .count()
    };
    for gap in [false, true] {
        for policy in policies {
            let absent = answers(Variant::PrivateAbsent, TARGET, gap, policy);
            if let Some(d) = first_diff(
                &absent,
                &answers(Variant::Base, TARGET, gap, policy),
                &battery,
            ) {
                panic!("base differs from absent (gap {gap}, {policy:?}):\n{d}");
            }
            // With the visible gap, error mode refuses (the check fires);
            // without it nothing is refused.
            if gap {
                assert!(refused(&absent) >= calls.len() - 2, "{absent:#?}");
                for v in absent
                    .iter()
                    .filter(|v| v["err"]["error"]["code"] == "incomplete")
                {
                    let e = &v["err"]["error"];
                    assert_eq!(e["complete"], false, "{v}");
                    assert!(
                        e["skipped"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|s| s["reason"] == "index_stale"
                                && s["scope"]["repo"] == "fixtures/vendorer"),
                        "{v}"
                    );
                    assert!(e.get("results").is_none(), "{v}");
                }
            } else {
                assert_eq!(refused(&absent), 0, "{absent:#?}");
            }
            for v in [
                Variant::PrivateSyncError,
                Variant::HiddenClassSyncError,
                Variant::HiddenPending,
                Variant::HiddenUnfetched,
                Variant::HiddenQuarantinedFirst,
                Variant::HiddenExcluded,
                Variant::HiddenOverdue,
                Variant::HiddenQuarantined,
                Variant::HiddenDefaultMoved,
                Variant::HiddenDefaultHeld,
                Variant::HiddenStale,
                Variant::HiddenStalePastBound,
                Variant::HiddenDeletedPastBound,
                Variant::HiddenMaintenance,
                Variant::HiddenDisabled,
                Variant::ClassNoDefault,
                Variant::HiddenUnnameable,
                Variant::ClassUnnameable,
            ] {
                let got = answers(v, TARGET, gap, policy);
                if let Some(d) = first_diff(&absent, &got, &battery) {
                    panic!(
                        "{v:?} (visible gap {gap}, {policy:?}): hidden differs from absent:\n{d}"
                    );
                }
            }
        }
    }
    // Positive controls: the reader of the broken state is refused in
    // error mode and told in disclose mode, where its base world is not.
    let strict = policies[1];
    for (v, who) in [
        (Variant::PrivateSyncError, "bob"),
        (Variant::HiddenPending, "bob"),
        (Variant::HiddenOverdue, "bob"),
        (Variant::HiddenStalePastBound, "bob"),
        (Variant::HiddenClassSyncError, "carol"),
    ] {
        // The reader may have other shortfalls already (bob sees a
        // host-level `perm_stale` in every world): the refusals must name
        // a skip its base world's refusals do not.
        let named = |seq: &[Value]| -> std::collections::BTreeSet<String> {
            seq.iter()
                .filter(|x| x["err"]["error"]["code"] == "incomplete")
                .flat_map(|x| x["err"]["error"]["skipped"].as_array().unwrap().clone())
                .map(|e| format!("{} {}", e["reason"], e["scope"]))
                .collect()
        };
        let base = answers(Variant::Base, who, false, strict);
        let got = answers(v, who, false, strict);
        let new: Vec<String> = named(&got).difference(&named(&base)).cloned().collect();
        assert!(!new.is_empty(), "{v:?} {who}: not refused\n{got:#?}");
        assert!(refused(&got) > 0);
        let told = answers(v, who, false, OnIncompletePolicy::default());
        assert!(
            told.iter().any(|x| x["ok"]["complete"] == false),
            "{v:?} {who}"
        );
    }
}

fn hints<'a>(v: &'a Value, reason: &str) -> Vec<(&'a Value, &'a str)> {
    skips(v, reason)
        .into_iter()
        .map(|s| (&s["scope"], s["suggested"]["hint"].as_str().unwrap()))
        .collect()
}

/// Index-lag port A1 (security-gaps §5, TM-G10): a repo the target is
/// granted whole that was never fetched (first fetches deferred or
/// failing) is `ref_not_indexed {repo}` with `complete: false`, a lag from
/// its discovery, the error code on single-target tools and 422 on
/// `/api/search`; once fetched with no branch or tag it is named (not
/// silently absent) but is not a shortfall: `complete` and `/api/search`
/// are as without it. Bob, with no grant, sees neither.
#[test]
fn a_visible_unfetched_or_empty_repo_is_disclosed() {
    let f = fixture();
    let store = world(f, Variant::Base);
    let core = synced_core(f, store.clone());
    let base = call(&core, TARGET, "search_code", &json!({"query": "func"}));
    let (base_status, _) = api(&core, TARGET, br#"{"Q": "func"}"#);
    assert_eq!(base["ok"]["complete"], true, "{base}");
    assert_eq!(base_status, 200);
    let bob_base = call(&core, "bob", "list_refs", &json!({"repo": "fixtures/zeta"}));

    let zeta = zeta_key();
    store.repo(&zeta, RepoVis::Private);
    store.repo_meta(&zeta, "fixtures/zeta", None);
    store.repo_snapshot(&zeta, t0(), &[(acct("100"), unit(&zeta))]);
    store.poll(&zeta, ago(100), never_polled(3));

    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(v["index_lag_s"], 100, "from discovery: {v}");
    assert_eq!(
        hints(v, "ref_not_indexed"),
        [(
            &json!({"repo": "fixtures/zeta"}),
            "known on the code host, not fetched yet; retry later"
        )]
    );
    let e = call(
        &core,
        TARGET,
        "list_refs",
        &json!({"repo": "fixtures/zeta"}),
    );
    assert_eq!(e["err"]["error"]["code"], "ref_not_indexed", "{e}");
    assert_eq!(
        e["err"]["error"]["detail"],
        "repo fixtures/zeta is known on its code host but not fetched yet"
    );
    let (st, body) = api(&core, TARGET, br#"{"Q": "func"}"#);
    assert_eq!(st, 422, "{body}");
    let c = lanternfish_server::claims::call(
        &core,
        None,
        &Principal::user(TARGET),
        &json!({"claims": [{"repo": "fixtures/zeta", "kind": "contains", "subject": {"query": "x"}}]}),
        CancelToken::new(),
    )
    .unwrap();
    assert_eq!(c["results"][0]["reason_code"], "index_stale", "{c}");
    // Bob has no grant: as if it did not exist.
    assert_eq!(
        call(&core, "bob", "list_refs", &json!({"repo": "fixtures/zeta"})),
        bob_base
    );

    // Fetched, no branch or tag.
    store.poll(&zeta, ago(100), polled(ago(5), 0));
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(v["complete"], true, "nothing is missing: {v}");
    assert_eq!(v["index_lag_s"], 0, "{v}");
    assert_eq!(
        hints(v, "no_visible_default"),
        [(
            &json!({"repo": "fixtures/zeta"}),
            "the repository has no branches or tags on its code host"
        )]
    );
    let e = call(
        &core,
        TARGET,
        "list_refs",
        &json!({"repo": "fixtures/zeta"}),
    );
    assert_eq!(e["err"]["error"]["code"], "unknown_repo", "{e}");
    assert_eq!(
        e["err"]["error"]["detail"],
        "repo fixtures/zeta has no branches or tags on its code host"
    );
    // `refs/**` has nothing to search in it: the endpoint answers as before.
    let (st, body) = api(&core, TARGET, br#"{"Q": "func"}"#);
    assert_eq!(st, 200, "{body}");
    assert_eq!(
        call(&core, "bob", "list_refs", &json!({"repo": "fixtures/zeta"})),
        bob_base
    );
}

/// Review item 2, D37: a repo quarantined on its first fetch (over a cap:
/// its refs recorded as `repo_cap` drops, no tip stored, the schedule
/// parked so no poll ever succeeds) is `repo_held` with its cause, on
/// every surface: never "not fetched yet", never "retry later", no lag.
#[test]
fn a_repo_quarantined_on_its_first_fetch_is_not_told_to_retry() {
    let f = fixture();
    let store = world(f, Variant::Base);
    let core = synced_core(f, store.clone());
    let bob_base = call(&core, "bob", "list_refs", &json!({"repo": "fixtures/zeta"}));
    let zeta = zeta_key();
    store.repo(&zeta, RepoVis::Private);
    store.repo_meta(&zeta, "fixtures/zeta", Some("refs/heads/main"));
    store.repo_snapshot(&zeta, t0(), &[(acct("100"), unit(&zeta))]);
    quarantine_first(&store, &zeta);
    let held = "lanternfish holds this repository: it is over an operator limit (the size \
                cap for one repository); nothing of it is indexed; it does not clear by \
                itself: an operator must recover it with lanternfish-daemon unquarantine, \
                once it fits under the limit";
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(v["index_lag_s"], 0, "not lag: {v}");
    assert_eq!(
        hints(v, "repo_held"),
        [(&json!({"repo": "fixtures/zeta"}), held)]
    );
    assert!(skips(v, "ref_not_indexed").is_empty(), "{v}");
    for tool in ["list_refs", "list_tree"] {
        let e = call(&core, TARGET, tool, &json!({"repo": "fixtures/zeta"}));
        assert_eq!(e["err"]["error"]["code"], "ref_not_indexed", "{e}");
        let d = e["err"]["error"]["detail"].as_str().unwrap();
        assert!(d.contains("over an operator limit"), "{d}");
        assert!(!e.to_string().contains("retry"), "{e}");
        assert!(!e.to_string().contains("not fetched"), "{e}");
    }
    let (st, body) = api(&core, TARGET, br#"{"Q": "func"}"#);
    assert_eq!(st, 422, "{body}");
    assert!(
        body.to_string().contains("over an operator limit"),
        "{body}"
    );
    let page = ui_search_text(f, &store);
    assert!(page.contains("over an operator limit"), "{page}");
    assert!(!page.contains("not fetched yet"), "{page}");
    assert_eq!(
        call(&core, "bob", "list_refs", &json!({"repo": "fixtures/zeta"})),
        bob_base
    );
}

/// Review item 3, D37: a repo whose every branch and tag the policy or a
/// cap drops is not "empty on its code host": `repo_held` with its cause
/// in the default scope (a shortfall: lanternfish, not the host, leaves
/// it out) and by name.
#[test]
fn a_repo_with_every_ref_excluded_is_not_called_empty() {
    let f = fixture();
    let store = world(f, Variant::Base);
    let core = synced_core(f, store.clone());
    let bob_base = call(&core, "bob", "list_refs", &json!({"repo": "fixtures/zeta"}));
    let zeta = zeta_key();
    store.repo(&zeta, RepoVis::Private);
    store.repo_meta(&zeta, "fixtures/zeta", Some("refs/heads/main"));
    store.repo_snapshot(&zeta, t0(), &[(acct("100"), unit(&zeta))]);
    exclude_all(&store, &zeta);
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(
        hints(v, "repo_held"),
        [(
            &json!({"repo": "fixtures/zeta"}),
            "lanternfish holds this repository: every branch and tag of it is excluded from \
             the index by policy or a cap; nothing of it is indexed; the operator's index \
             policy decides which branches and tags are indexed"
        )]
    );
    assert!(skips(v, "no_visible_default").is_empty(), "{v}");
    for tool in ["list_refs", "list_tree"] {
        let e = call(&core, TARGET, tool, &json!({"repo": "fixtures/zeta"}));
        assert_eq!(e["err"]["error"]["code"], "ref_not_indexed", "{e}");
        assert_eq!(
            e["err"]["error"]["detail"],
            "repo fixtures/zeta is not indexed: every branch and tag of it is excluded from \
             the index by policy or a cap"
        );
        let t = e.to_string();
        assert!(!t.contains("no branches or tags on its code host"), "{t}");
        assert!(!t.contains("pushed"), "{t}");
    }
    let (st, _) = api(&core, TARGET, br#"{"Q": "func"}"#);
    assert_eq!(st, 422);
    let page = ui_search_text(f, &store);
    assert!(page.contains("excluded from the index"), "{page}");
    assert!(!page.contains("no branches or tags"), "{page}");
    assert_eq!(
        call(&core, "bob", "list_refs", &json!({"repo": "fixtures/zeta"})),
        bob_base
    );
}

/// The target's `/search?q=func` page text (signed in through the UI).
fn ui_search_text(f: &Fx, store: &Arc<MemPermStore>) -> String {
    let who = [("tok-target-0000", TARGET, "target@example.test")];
    let srv = web::serve(
        synced_core(f, store.clone()),
        web::tokens_for(&who),
        None,
        |_| {},
    );
    let c = srv.sign_in(who[0].0);
    srv.get("/search?q=func", Some(&c), &[]).text()
}

#[test]
fn an_overdue_or_quarantined_visible_repo_is_index_stale() {
    let f = fixture();
    let store = world(f, Variant::Base);
    let core = synced_core(f, store.clone());
    let vendorer = &f.keys["fixtures/vendorer"];
    let stale = |core: &Core| -> Vec<(Value, String)> {
        let v = &call(core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
        hints(v, "index_stale")
            .into_iter()
            .map(|(s, h)| (s.clone(), h.to_string()))
            .collect()
    };
    // Equality at the fixed 9 h deadline is still current.
    store.poll(vendorer, ago(90_000), polled(ago(32_400), 5));
    assert!(stale(&core).is_empty());
    let (st, _) = api(&core, TARGET, br#"{"Q": "func"}"#);
    assert_eq!(st, 200);
    // Past it.
    store.poll(vendorer, ago(90_000), polled(ago(32_401), 5));
    let got = stale(&core);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, json!({"repo": "fixtures/vendorer"}));
    assert!(
        got[0]
            .1
            .starts_with("this repository is behind its code host"),
        "{got:?}"
    );
    assert!(got[0].1.contains("2025-12-31 UTC"), "{got:?}");
    let v = &call(
        &core,
        TARGET,
        "list_refs",
        &json!({"repo": "fixtures/vendorer"}),
    )["ok"];
    assert_eq!(v["complete"], false, "{v}");
    let (st, body) = api(&core, TARGET, br#"{"Q": "func"}"#);
    assert_eq!(st, 422, "{body}");
    assert!(
        body["Error"].as_str().unwrap().contains("index_stale"),
        "{body}"
    );
    // A negative over it is not definite.
    let c = lanternfish_server::claims::call(
        &core,
        None,
        &Principal::user(TARGET),
        &json!({"claims": [{"repo": "fixtures/vendorer", "kind": "contains", "subject": {"query": "NoSuchTextAnywhere"}}]}),
        CancelToken::new(),
    )
    .unwrap();
    assert_eq!(c["results"][0]["reason_code"], "index_stale", "{c}");
    // Quarantined: at once, whatever the schedule.
    store.poll(vendorer, ago(1000), polled(ago(1), 0));
    assert!(stale(&core).is_empty());
    store.set_repo_state(vendorer, RepoState::Quarantined);
    assert_eq!(stale(&core).len(), 1);
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(v["complete"], false, "{v}");
    let got = hints(v, "repo_held");
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, &json!({"repo": "fixtures/vendorer"}));
    assert_eq!(
        got[0].1,
        "lanternfish holds this repository: it is over an operator limit (the size cap for \
         one repository); lanternfish serves its last indexed content (its code host last \
         checked at 2025-12-31T23:59:59Z); it does not clear by itself: an operator must \
         recover it with lanternfish-daemon unquarantine, once it fits under the limit"
    );
    let (st, _) = api(&core, TARGET, br#"{"Q": "func"}"#);
    assert_eq!(st, 422);
    // A visible integrity failure keeps its own disclosure alongside D79.
    store.sync_error(vendorer, Some(t0()), &["refs/heads/trunk"]);
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(skips(v, "index_stale").len(), 1, "{v}");
    assert_eq!(skips(v, "sync_error").len(), 1, "{v}");
    assert_eq!(skips(v, "repo_held").len(), 1, "{v}");
}

/// Index-lag port A4: where the store's default branch is not the served
/// default, `HEAD` and the default scope follow the store's: to the new
/// default when it is served, else `ref_not_indexed {repo, ref}`. Before,
/// they served the old default with `complete: true`.
#[test]
fn a_moved_default_branch_is_followed_or_disclosed() {
    let f = fixture();
    let store = world(f, Variant::TargetGranted);
    let core = synced_core(f, store.clone());
    let alpha = &f.keys["fixtures/alpha"];
    let head = |core: &Core| {
        call(
            core,
            TARGET,
            "list_tree",
            &json!({"repo": "fixtures/alpha", "depth": 1}),
        )
    };
    let before = head(&core);
    assert_eq!(
        before["ok"]["results"]["ref"], "refs/heads/main",
        "{before}"
    );
    // Moved to a served branch: followed.
    store.repo_meta(alpha, "fixtures/alpha", Some("refs/heads/release-1.0"));
    let after = head(&core);
    assert_eq!(
        after["ok"]["results"]["ref"], "refs/heads/release-1.0",
        "{after}"
    );
    let v = &call(
        &core,
        TARGET,
        "search_code",
        &json!({"query": "func", "scope": {"repos": ["fixtures/alpha"]}}),
    )["ok"];
    assert_eq!(v["complete"], true, "{v}");
    let lr = &call(
        &core,
        TARGET,
        "list_refs",
        &json!({"repo": "fixtures/alpha"}),
    )["ok"];
    let defaults: Vec<&Value> = lr["results"]["refs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["is_default"] == true)
        .map(|r| &r["name"])
        .collect();
    assert_eq!(defaults, [&json!("refs/heads/release-1.0")], "{lr}");
    // Moved to a branch the index does not hold yet: disclosed.
    store.repo_meta(alpha, "fixtures/alpha", Some("refs/heads/trunk"));
    store.tip_observed(alpha, "refs/heads/trunk", Some(&"a".repeat(40)), ago(8));
    let e = head(&core);
    assert_eq!(e["err"]["error"]["code"], "ref_not_indexed", "{e}");
    let v = &call(
        &core,
        TARGET,
        "search_code",
        &json!({"query": "func", "scope": {"repos": ["fixtures/alpha"]}}),
    )["ok"];
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(
        skips(v, "ref_not_indexed")[0]["scope"],
        json!({"repo": "fixtures/alpha", "ref": "refs/heads/trunk"}),
        "{v}"
    );
    // Moved to a branch the policy drops: the indexer holds the repo at
    // its last content (`default_branch_not_among_refs`). D37 replaces O4:
    // the default scope and a scope naming the repo are `repo_held` with
    // the cause and what is served, `complete: false`, and `/api/search`
    // answers 422; a query scoped elsewhere is complete.
    store.tip_observed(alpha, "refs/heads/trunk", None, ago(0));
    store.repo_meta(alpha, "fixtures/alpha", Some("refs/heads/excluded"));
    store.drop_ref(alpha, "refs/heads/excluded", DropReason::PolicyExcluded);
    // `HEAD` is the frozen default, with the hold named.
    let e = &head(&core)["ok"];
    assert_eq!(e["results"]["ref"], "refs/heads/main", "{e}");
    assert_eq!(e["complete"], false, "{e}");
    assert_eq!(skips(e, "repo_held").len(), 1, "{e}");
    for scope in [json!({"repos": ["fixtures/alpha"]}), json!({})] {
        let v = &call(
            &core,
            TARGET,
            "search_code",
            &json!({"query": "func", "scope": scope}),
        )["ok"];
        assert!(skips(v, "ref_not_indexed").is_empty(), "{v}");
        let h = hints(v, "repo_held");
        assert_eq!(h.len(), 1, "{v}");
        assert!(
            h[0].1
                .contains("its default branch refs/heads/excluded is excluded from the index (policy_excluded)")
                && h[0].1.contains("serves its last indexed content"),
            "{v}"
        );
        assert_eq!(v["complete"], false, "{v}");
    }
    let (st, body) = api(&core, TARGET, br#"{"Q":"func"}"#);
    assert_eq!(st, 422, "{body}");
    let (st, body) = api(&core, TARGET, br#"{"Q":"func r:edge"}"#);
    assert_eq!(st, 200, "{body}");
    // A bare default name is held too (the indexer compares stored names,
    // which every adapter writes in full).
    store.repo_meta(alpha, "fixtures/alpha", Some("release-1.0"));
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(skips(v, "repo_held").len(), 1, "{v}");
}

/// Index-lag port A5: `verify_claims` and `search_sets` give no definite
/// negative over a served ref that trails the store, and a claim on a
/// visible ref or repo not indexed yet is `index_stale`, not
/// `unknown_target`. Positives stand.
#[test]
fn definite_negatives_never_rest_on_a_lagging_ref() {
    let f = fixture();
    let store = world(f, Variant::Base);
    let core = synced_core(f, store.clone());
    let vendorer = &f.keys["fixtures/vendorer"];
    let p = Principal::user(TARGET);
    let claims = |core: &Core| -> Vec<(String, String)> {
        let c = lanternfish_server::claims::call(
            core,
            None,
            &p,
            &json!({"claims": [
                {"repo": "fixtures/vendorer", "kind": "contains", "subject": {"query": "NoSuchTextAnywhere"}},
                {"repo": "fixtures/vendorer", "kind": "contains", "subject": {"query": "func"}},
                {"repo": "fixtures/vendorer@refs/heads/new", "kind": "contains", "subject": {"query": "x"}},
            ]}),
            CancelToken::new(),
        )
        .unwrap();
        c["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["verdict"].as_str().unwrap().to_string(),
                    r["reason_code"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
    assert_eq!(
        claims(&core),
        [
            pair("contradicted", "no_match_complete"),
            pair("supported", "match"),
            pair("unverifiable", "unknown_target"),
        ]
    );
    let sets = |core: &Core, within: &str| -> Value {
        lanternfish_server::sets::call(
            core,
            None,
            &p,
            &json!({"terms": {"B": {"query": "NoSuchTextAnywhere"}}, "expr": "B",
                    "within": within, "scope": {"repos": ["fixtures/vendorer"]},
                    "refs": ["refs/heads/*"], "response_format": "detailed"}),
            CancelToken::new(),
        )
        .unwrap()
    };
    let unknown = |v: &Value| v["results"]["unknown_total"].as_u64().unwrap_or(0);
    for w in ["repo", "ref"] {
        assert_eq!(unknown(&sets(&core, w)), 0, "{}", sets(&core, w));
    }
    // vendorer's trunk moves past the served commit; a new branch syncs.
    store.repo_meta(vendorer, "fixtures/vendorer", Some("refs/heads/trunk"));
    store.tip_observed(vendorer, "refs/heads/trunk", Some(&"a".repeat(40)), ago(3));
    store.tip_observed(vendorer, "refs/heads/new", Some(&"b".repeat(40)), ago(3));
    assert_eq!(
        claims(&core),
        [
            pair("unverifiable", "index_stale"),
            pair("supported", "match"),
            pair("unverifiable", "index_stale"),
        ]
    );
    for w in ["repo", "ref"] {
        let v = sets(&core, w);
        assert_eq!(unknown(&v), 1, "{v}");
        assert!(v.to_string().contains("index_stale"), "{v}");
    }
    // Only the pending branch (trunk caught up): `within: repo` still
    // cannot say "nowhere in the repo".
    let trunk = refs_of(f, "fixtures/vendorer").remove(0).1;
    store.tip_observed(vendorer, "refs/heads/trunk", Some(&trunk), ago(0));
    assert_eq!(unknown(&sets(&core, "repo")), 1);
    assert_eq!(unknown(&sets(&core, "ref")), 0);
}

/// Review item 5: `search_sets` is three-valued over lag. A term over a
/// ref that trails the store is unknown whether it read true or false,
/// and the unknown propagates through every operator (`not`, `and`, `or`,
/// nesting), for `within` ref, file and repo: no definite row rests on
/// stale content, and a row that does not touch it keeps its value.
#[test]
fn set_operators_propagate_lag_as_unknown() {
    let f = fixture();
    let store = world(f, Variant::TargetGranted);
    let core = synced_core(f, store.clone());
    let alpha = &f.keys["fixtures/alpha"];
    let p = Principal::user(TARGET);
    let exprs = [
        "A",
        "B",
        "not A",
        "not B",
        "A and B",
        "A or B",
        "A and not B",
        "not A or B",
        "not (A or B)",
        "not (A and not B)",
    ];
    // Row → "T" / "F" / "U", from the matched and unknown lists.
    // `None`: the expression is not allowed for `within` (file mode needs
    // a positive term in every alternative).
    let rows = |within: &str, expr: &str| -> Option<BTreeMap<String, &'static str>> {
        let mut terms = serde_json::Map::new();
        if expr.contains('A') {
            terms.insert("A".into(), json!({"query": "func"}));
        }
        if expr.contains('B') {
            terms.insert("B".into(), json!({"query": "NoSuchTextAnywhere"}));
        }
        let v = lanternfish_server::sets::call(
            &core,
            None,
            &p,
            &json!({"terms": terms,
                    "expr": expr, "within": within,
                    "scope": {"repos": ["fixtures/alpha"]}, "refs": ["refs/heads/*"],
                    "response_format": "detailed"}),
            CancelToken::new(),
        );
        let v = match v {
            Ok(v) => v,
            Err(e)
                if within == "file"
                    && e.code == lanternfish_server::error::ErrorCode::InvalidArgument =>
            {
                return None;
            }
            Err(e) => panic!("{within} {expr}: {e:?}"),
        };
        let key = |r: &Value| {
            format!(
                "{}@{}",
                r["repo"].as_str().unwrap(),
                r["ref"].as_str().unwrap_or("")
            )
        };
        let mut out = BTreeMap::new();
        if within == "repo" {
            out.insert("fixtures/alpha@".to_string(), "F");
        } else {
            for (name, _) in refs_of(f, "fixtures/alpha") {
                if name.starts_with("refs/heads/") {
                    out.insert(format!("fixtures/alpha@{name}"), "F");
                }
            }
        }
        for r in v["results"]["matched"].as_array().unwrap() {
            out.insert(key(r), "T");
        }
        for r in v["results"]["unknown"].as_array().unwrap() {
            out.insert(key(r), "U");
        }
        Some(out)
    };
    let base: Vec<_> = ["ref", "file", "repo"]
        .iter()
        .flat_map(|w| exprs.iter().map(move |e| (*w, *e)))
        .filter_map(|(w, e)| Some(((w, e), rows(w, e)?)))
        .collect();
    assert!(base.iter().filter(|((w, _), _)| *w == "file").count() >= 4);
    for ((w, e), r) in &base {
        assert!(!r.values().any(|x| *x == "U"), "control {w} {e}: {r:?}");
    }
    // Sanity: A holds on more than one branch, B on none.
    let heads = base
        .iter()
        .find(|((w, e), _)| *w == "ref" && *e == "A")
        .unwrap();
    assert!(
        heads.1.values().filter(|x| **x == "T").count() > 1,
        "{:?}",
        heads.1
    );
    // main moves past its served commit.
    let trunk = "refs/heads/main".to_string();
    store.repo_meta(alpha, "fixtures/alpha", Some("refs/heads/main"));
    store.tip_observed(alpha, &trunk, Some(&"a".repeat(40)), ago(3));
    let stale_row = format!("fixtures/alpha@{trunk}");
    for ((w, e), was) in &base {
        let got = rows(w, e).unwrap();
        if *w == "repo" {
            // Kleene over A (true on a current branch: T) and B (false on
            // the current branches, unknown on trunk: U).
            let a = "T";
            let b = "U";
            let not = |x: &'static str| match x {
                "T" => "F",
                "F" => "T",
                _ => "U",
            };
            let and = |x: &'static str, y: &'static str| match (x, y) {
                ("F", _) | (_, "F") => "F",
                ("T", "T") => "T",
                _ => "U",
            };
            let or = |x: &'static str, y: &'static str| not(and(not(x), not(y)));
            let want = match *e {
                "A" => a,
                "B" => b,
                "not A" => not(a),
                "not B" => not(b),
                "A and B" => and(a, b),
                "A or B" => or(a, b),
                "A and not B" => and(a, not(b)),
                "not A or B" => or(not(a), b),
                "not (A or B)" => not(or(a, b)),
                "not (A and not B)" => not(and(a, not(b))),
                _ => unreachable!(),
            };
            assert_eq!(got["fixtures/alpha@"], want, "repo {e}: {got:?}");
            continue;
        }
        for (row, v) in &got {
            if *row == stale_row {
                assert_eq!(*v, "U", "{w} {e}: the stale row must be unknown: {got:?}");
            } else {
                assert_eq!(v, &was[row], "{w} {e} {row}: a current row keeps its value");
            }
        }
    }
}

/// Review item 6: a cite into a visible ref or repo the index has not
/// caught up with is `cite_check: index_stale`, never `not_found` (it may
/// hold the evidence on the host); a `supported` verdict over a lagging
/// ref keeps its witness but says so (`qualifiers.index_stale`). A cite
/// into a hidden repo stays `not_found`, like an absent one.
#[test]
fn cites_and_supported_verdicts_over_lag_say_so() {
    let f = fixture();
    let store = world(f, Variant::Base);
    let core = synced_core(f, store.clone());
    let vendorer = &f.keys["fixtures/vendorer"];
    // A ref the policy drops is never indexed: a cite into it stays
    // `not_found`, lag or not.
    store.drop_ref(vendorer, "refs/heads/capped", DropReason::RefCap);
    let p = Principal::user(TARGET);
    let ask = |cite: &str, q: &str| -> Value {
        let c = lanternfish_server::claims::call(
            &core,
            None,
            &p,
            &json!({"claims": [{"repo": "fixtures/vendorer", "kind": "contains",
                                "subject": {"query": q}, "cite": cite}]}),
            CancelToken::new(),
        )
        .unwrap();
        c["results"][0].clone()
    };
    let cites = [
        "fixtures/vendorer@new:README.md",
        "fixtures/vendorer@trunk:nope.go",
        "fixtures/alpha@main:README.md",
        "fixtures/nope@main:README.md",
        "fixtures/vendorer@refs/heads/capped:README.md",
    ];
    let before: Vec<Value> = cites.iter().map(|c| ask(c, "func")).collect();
    for (c, r) in cites.iter().zip(&before) {
        assert_eq!(r["verdict"], "supported", "{r}");
        assert_eq!(r["cite_check"], "not_found", "{c}: {r}");
        assert!(r["qualifiers"].get("index_stale").is_none(), "{r}");
    }
    store.repo_meta(vendorer, "fixtures/vendorer", Some("refs/heads/trunk"));
    store.tip_observed(vendorer, "refs/heads/trunk", Some(&"a".repeat(40)), ago(3));
    store.tip_observed(vendorer, "refs/heads/new", Some(&"b".repeat(40)), ago(3));
    let after: Vec<Value> = cites.iter().map(|c| ask(c, "func")).collect();
    let checks: Vec<&str> = after
        .iter()
        .map(|r| r["cite_check"].as_str().unwrap())
        .collect();
    assert_eq!(
        checks,
        [
            "index_stale",
            "index_stale",
            "not_found",
            "not_found",
            "not_found"
        ],
        "{after:?}"
    );
    for r in &after {
        assert_eq!(r["verdict"], "supported", "{r}");
        assert_eq!(r["qualifiers"]["index_stale"], true, "{r}");
    }
}

/// Review item 7: the per-request lag disclosure walks only the repos
/// the principal holds a unit of. A store full of hidden lagging repos
/// (overdue, quarantined, unfetched, empty, excluded, held, a moved
/// default, a ref behind the store) adds no work to the target's request,
/// and the same repos granted to the target do.
#[test]
fn lag_disclosure_work_is_bounded_by_the_callers_grants() {
    let f = fixture();
    let work = |extra: usize, to_target: bool| -> u64 {
        let m = world(f, Variant::Base);
        for i in 0..extra {
            let k = RepoKey::new(hid("ga"), HostRepoId::new(format!("bulk{i}")).unwrap());
            m.repo(&k, RepoVis::Private);
            m.repo_meta(&k, &format!("fixtures/bulk{i}"), Some("refs/heads/main"));
            let who = if to_target { "100" } else { "101" };
            m.repo_snapshot(&k, t0(), &[(acct(who), unit(&k))]);
            match i % 6 {
                0 => m.poll(&k, ago(90_000), polled(ago(80_000), 7)),
                1 => m.set_repo_state(&k, RepoState::Quarantined),
                2 => m.poll(&k, ago(600), never_polled(3)),
                3 => m.poll(&k, ago(600), polled(ago(10), 0)),
                4 => exclude_all(&m, &k),
                _ => quarantine_first(&m, &k),
            }
        }
        let vis = SyncedVisibility::new(
            m,
            clock(),
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: true,
                cache_ttl: Duration::from_secs(30),
                mirrors_root: f.root.clone(),
            },
        );
        let p = Principal::user(TARGET);
        for _ in 0..3 {
            vis.view(&p, f.snap.as_ref()).unwrap();
        }
        vis.disclosure_work()
    };
    let base = work(0, false);
    assert!(base > 0);
    assert_eq!(work(600, false), base, "hidden repos must add no work");
    assert!(
        work(60, true) > base,
        "positive control: granted repos are walked"
    );
    // A public repo reaches the walk through its anonymous grant (every
    // visible repo is a unit of the principal): its lag is disclosed.
    let m = world(f, Variant::Base);
    let k = omega_key();
    m.repo(&k, RepoVis::Public);
    m.repo_meta(&k, OMEGA_ID, None);
    m.repo_snapshot(&k, t0(), &[(Subject::Anonymous, unit(&k))]);
    m.poll(&k, ago(600), never_polled(2));
    let core = synced_core(f, m);
    let r = call(&core, TARGET, "list_refs", &json!({"repo": OMEGA_ID}));
    assert_eq!(r["err"]["error"]["code"], "ref_not_indexed", "{r}");
    let r = call(&core, TARGET, "search_code", &json!({"query": "func"}));
    assert_eq!(r["ok"]["complete"], false, "{r}");
    assert!(r.to_string().contains(OMEGA_ID), "{r}");
}

/// Response headers no two requests share, masked in the transport pass
/// (review item 9): `date` (the clock), `mcp-session-id` (random per MCP
/// session). Snapshot tokens are masked in bodies (`mask_snapshots`):
/// a lease token differs per server.
const PER_REQUEST_HEADERS: &[&str] = &["date", "mcp-session-id"];

/// One request over the real HTTP router: status, every response header
/// (per-request ones masked, sorted) and the body (snapshot tokens
/// masked).
fn wire(srv: &web::Srv, path: &str, extra: &[(&str, &str)], body: &[u8]) -> Value {
    let auth = "Bearer tok-target-0000";
    let mut h: Vec<(&str, &str)> = vec![
        ("Host", &srv.host),
        ("Authorization", auth),
        ("Content-Type", "application/json"),
    ];
    h.extend_from_slice(extra);
    let method = if path == "/v1/identity" {
        "GET"
    } else {
        "POST"
    };
    let r = web::raw(&srv.addr, method, path, &h, body);
    let mut headers: Vec<(String, String)> = r
        .headers
        .iter()
        .map(|(k, v)| {
            let k = k.to_ascii_lowercase();
            let v = if PER_REQUEST_HEADERS.contains(&k.as_str()) {
                "MASKED".to_string()
            } else if k == "content-length" {
                // The masked body's length is compared instead.
                "LEN".to_string()
            } else {
                v.clone()
            };
            (k, v)
        })
        .collect();
    headers.sort();
    json!({
        "status": r.status,
        "headers": headers,
        "body": mask_snapshots(&String::from_utf8_lossy(&r.body)),
    })
}

/// The battery over `/v1/tools/{tool}`, MCP `tools/call` (plus
/// `tools/list` and `/v1/identity`) and `/api/search`, through
/// `lanternfish_server::http::router` (review item 9).
fn wire_run(f: &Fx, store: Arc<MemPermStore>, b: &[(&'static str, Value)]) -> Vec<Value> {
    let who = [("tok-target-0000", TARGET, "target@example.test")];
    let srv = web::serve(
        synced_core(f, store.clone()),
        web::tokens_for(&who),
        Some("http://127.0.0.1:7"),
        |_| {},
    );
    // `[serve.api_search] on_incomplete = "disclose"`, through the router.
    let srv_disclose = web::serve(
        synced_core(f, store),
        web::tokens_for(&who),
        Some("http://127.0.0.1:7"),
        |c| c.api_search = api_policy(&json!({"policy": "disclose"})),
    );
    let mcp = |id: usize, method: &str, params: Value| {
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        wire(
            &srv,
            "/mcp",
            &[
                ("Accept", "application/json, text/event-stream"),
                ("MCP-Protocol-Version", "2025-06-18"),
            ],
            msg.to_string().as_bytes(),
        )
    };
    let mut out = vec![
        wire(&srv, "/v1/identity", &[], b""),
        mcp(0, "tools/list", json!({})),
    ];
    for (i, (tool, args)) in b.iter().enumerate() {
        if *tool == "/api/search" {
            let body = args["body"].as_str().unwrap();
            let path = match args["query"].as_str() {
                Some(q) => format!("/api/search?{q}"),
                None => "/api/search".to_string(),
            };
            let on = if args.get("policy").is_some() {
                &srv_disclose
            } else {
                &srv
            };
            out.push(wire(on, &path, &[], body.as_bytes()));
            continue;
        }
        out.push(wire(
            &srv,
            &format!("/v1/tools/{tool}"),
            &[],
            args.to_string().as_bytes(),
        ));
        out.push(mcp(
            i + 1,
            "tools/call",
            json!({"name": tool, "arguments": args}),
        ));
    }
    out
}

/// Review item 9: the differential over the real transports, full
/// response headers included, for every index-lag hidden variant.
#[test]
fn hidden_lag_states_change_nothing_on_the_wire() {
    let f = fixture();
    let b = battery(f);
    let base = wire_run(f, world(f, Variant::Base), &b);
    // Masking is complete: the same world twice is byte-identical.
    let again = wire_run(f, world(f, Variant::Base), &b);
    assert_eq!(base.len(), again.len());
    for (x, y) in base.iter().zip(&again) {
        assert_eq!(x, y, "unmasked per-request field");
    }
    // The pass reaches the tools: most REST and MCP calls answer 200
    // with a result, and /api/search answers.
    let ok = base
        .iter()
        .filter(|v| v["status"] == 200 && v["body"].as_str().unwrap().contains("\"complete\""))
        .count();
    assert!(ok > base.len() / 3, "{ok}/{}", base.len());
    for v in [
        Variant::HiddenUnfetched,
        Variant::HiddenEmpty,
        Variant::HiddenQuarantinedFirst,
        Variant::HiddenExcluded,
        Variant::HiddenOverdue,
        Variant::HiddenQuarantined,
        Variant::HiddenDefaultMoved,
        Variant::HiddenStale,
        Variant::HiddenStaleUnrecorded,
        Variant::HiddenPending,
        Variant::HiddenDisabled,
        Variant::HiddenDisabledUnfetched,
        Variant::HiddenNoCloneUrl,
        Variant::HiddenMaintenance,
        Variant::HiddenStalePastBound,
        Variant::HiddenDeletedPastBound,
        Variant::HiddenNeverChecked,
        Variant::HiddenDefaultAbsent,
        Variant::HiddenDefaultHeld,
        Variant::PrivateSyncError,
        Variant::ClassNoDefault,
        Variant::HiddenUnnameable,
        Variant::ClassUnnameable,
    ] {
        let got = wire_run(f, world(f, v), &b);
        if let Some((x, y)) = base.iter().zip(&got).find(|(x, y)| x != y) {
            panic!("{v:?} changed a response on the wire:\n  left:  {x}\n  right: {y}");
        }
    }
    // The HIGH case: disabling an unknown-layout repo changes nothing.
    let unknown = wire_run(f, world(f, Variant::UnknownLayout), &b);
    let got = wire_run(f, world(f, Variant::UnknownLayoutDisabled), &b);
    if let Some((x, y)) = unknown.iter().zip(&got).find(|(x, y)| x != y) {
        panic!("disabled + unknown layout changed the wire:\n  left:  {x}\n  right: {y}");
    }
    // Positive controls: the target's own grant, and each D37 state on a
    // repo the target reads whole, change the wire.
    let granted = wire_run(f, world(f, Variant::TargetUnfetched), &b);
    assert!(base.iter().zip(&granted).any(|(x, y)| x != y));
    let tbase = wire_run(f, world(f, Variant::TargetGranted), &b);
    for (name, setup, _, _) in d37_states() {
        let m = world(f, Variant::TargetGranted);
        setup(f, &m);
        let got = wire_run(f, m, &b);
        assert!(
            tbase.iter().zip(&got).any(|(x, y)| x != y),
            "{name} is invisible to its reader on the wire"
        );
    }
}

/// Permission facts from the in-memory store, ref state (tips, drops,
/// defaults, repo state, schedule, sync errors, `data_version`) from a
/// real SQLite [`Store`] opened read-only, as the serve role reads it
/// (review item 9: the battery over the real store).
#[derive(Debug)]
struct SqliteRefs {
    perms: Arc<MemPermStore>,
    refs: lanternfish_daemon::perms::StorePermSource,
    _dir: tempfile::TempDir,
}

impl lanternfish_daemon::perms::PermFactsSource for SqliteRefs {
    fn acl_epoch(&self) -> anyhow::Result<u64> {
        self.perms.acl_epoch()
    }
    fn facts(
        &self,
        p: &lanternfish_scm::model::PrincipalId,
    ) -> anyhow::Result<lanternfish_scm::store::PermFacts> {
        self.perms.facts(p)
    }
    fn repo_keys(&self) -> anyhow::Result<Vec<RepoKey>> {
        self.perms.repo_keys()
    }
    fn tag_tip(&self, repo: &RepoKey, name: &str) -> anyhow::Result<Option<String>> {
        self.refs.tag_tip(repo, name)
    }
    fn sync_errors(
        &self,
    ) -> anyhow::Result<BTreeMap<RepoKey, lanternfish_daemon::perms::OpenSyncError>> {
        self.refs.sync_errors()
    }
    fn ref_state_version(&self) -> anyhow::Result<Option<i64>> {
        self.refs.ref_state_version()
    }
    fn ref_state(&self) -> anyhow::Result<BTreeMap<RepoKey, lanternfish_scm::store::RepoRefState>> {
        self.refs.ref_state()
    }
    fn tip_left_at(
        &self,
        q: &[(RepoKey, String, String)],
    ) -> anyhow::Result<Vec<Option<lanternfish_scm::model::UnixMillis>>> {
        self.refs.tip_left_at(q)
    }
}

/// Write `m`'s ref state into a new SQLite store through the store's own
/// writers, check that the store reads it back equal, and serve it.
///
/// One mapping is not exact: a repo the in-memory store has no schedule
/// facts for (`poll: None`, "not tracked") gets no schedule row, which the
/// store reads as never checked (it always has schedule facts). The
/// claims are the same for a bound repo (never overdue, `checked_at`
/// never), and for an unbound repo with stored tips; every unbound repo of
/// the battery's worlds has poll facts or tips, so none is turned into
/// "unfetched" (by construction of `world`; the cross-store equality
/// for bob in the test below would show it otherwise).
fn sqlite_refs(m: Arc<MemPermStore>) -> Arc<SqliteRefs> {
    use lanternfish_daemon::perms::PermFactsSource as _;
    use lanternfish_scm::model::{ChangeCause, Oid, RefTip, RepoMeta};
    use lanternfish_scm::store::{HostRecord, RefBatch, ScheduleRow, Store, TipUpdate};
    let dir = tempfile::tempdir().unwrap();
    let path = lanternfish_scm::store::default_path(dir.path());
    let want = m.ref_state().unwrap();
    let errs = m.sync_errors().unwrap();
    {
        let mut st = Store::open(&path).unwrap();
        for (h, k) in [
            ("ga", HostKind::Gitea),
            ("ge", HostKind::Gerrit),
            ("pg", HostKind::PlainGit),
        ] {
            st.upsert_host(
                &HostRecord {
                    id: hid(h),
                    base_url: format!("https://{h}.example.test"),
                    caps: lanternfish_scm::caps::HostCaps::defaults(k),
                    guard_mode: Default::default(),
                },
                ago(1_000_000),
            )
            .unwrap();
        }
        for (key, rs) in &want {
            st.upsert_repo(
                &RepoMeta {
                    key: key.clone(),
                    repo_id: rs.repo_id.clone(),
                    clone_url: if rs.host_off == Some(HostOff::NoCloneUrl) {
                        String::new()
                    } else {
                        format!("https://example.test/{}.git", rs.repo_id)
                    },
                    default_branch: rs.default_branch.clone(),
                    visibility: RepoVis::Private,
                    archived: false,
                    disabled: rs.host_off == Some(HostOff::Disabled),
                    fork_of: None,
                    repository_access_private: false,
                    guest_audience: Default::default(),
                    etag: None,
                    updated_at: None,
                },
                rs.discovered_at,
            )
            .unwrap();
            st.set_repo_state(key, rs.state, "", t0()).unwrap();
            // D37: replay each recorded "tip left commit c at L" through
            // the store's writer (c, then a filler commit observed at L),
            // in time order, then the current tip at its fetched_at.
            let lefts = m.tip_left(key);
            let names: std::collections::BTreeSet<&String> = rs
                .tips
                .keys()
                .chain(lefts.iter().map(|(n, _, _)| n))
                .collect();
            for name in names {
                let mut steps: Vec<(Option<String>, lanternfish_scm::model::UnixMillis)> =
                    Vec::new();
                let mut mine: Vec<_> = lefts.iter().filter(|(n, _, _)| n == name).collect();
                mine.sort_by_key(|(_, _, at)| *at);
                for (i, (_, c, at)) in mine.iter().enumerate() {
                    steps.push((Some(c.clone()), *at));
                    steps.push((Some(format!("{:040x}", 0xf111_u64 + i as u64)), *at));
                }
                steps.push((
                    rs.tips.get(name).map(|t| t.commit.clone()),
                    rs.tips.get(name).map_or(t0(), |t| t.fetched_at),
                ));
                let mut cur: Option<RefTip> = None;
                for (c, at) in steps {
                    let new =
                        c.map(|c| RefTip::new(name.as_str(), Oid::new(c).unwrap(), None).unwrap());
                    if new == cur {
                        continue;
                    }
                    st.commit_ref_changes(
                        key,
                        &RefBatch {
                            cause: ChangeCause::Poll,
                            observed_at: at,
                            mirror: PathBuf::from("/m"),
                            updates: vec![TipUpdate {
                                name: name.clone(),
                                expected_old: cur.clone(),
                                new: new.clone(),
                                reason: None,
                            }],
                        },
                    )
                    .unwrap();
                    cur = new;
                }
            }
            let dropped: Vec<_> = rs
                .dropped
                .iter()
                .map(|(n, r)| (n.clone(), None, *r))
                .collect();
            if !dropped.is_empty() {
                st.record_dropped(key, &dropped, t0()).unwrap();
            }
            if let Some(since) = rs.structure_held_since {
                st.hold_structure(key, since).unwrap();
            }
            // R117: the count is written only with a reconcile commit
            // (before the hold and the sync errors, which that commit
            // would end).
            if rs.unnameable > 0 {
                st.commit_reconcile(
                    key,
                    &RefBatch {
                        cause: ChangeCause::Poll,
                        observed_at: t0(),
                        mirror: PathBuf::from("/m"),
                        updates: vec![],
                    },
                    &BTreeMap::new(),
                    None,
                    None,
                    None,
                    rs.unnameable,
                )
                .unwrap();
            }
            match &rs.sync_hold {
                Some((lanternfish_scm::store::StoredHoldCause::Known(cause), since)) => {
                    st.set_sync_hold(key, *cause, *since).unwrap();
                }
                Some((lanternfish_scm::store::StoredHoldCause::Unknown, _)) => {
                    unreachable!("the model mirrors no unknown cause into a store")
                }
                None => {}
            }
            let Some(poll) = rs.poll else { continue };
            st.put_schedule(&ScheduleRow {
                repo: key.clone(),
                tier: lanternfish_scm::cost::Tier::WarmCold,
                next_due: t0(),
                interval_s: poll.interval_s.unwrap_or(60.0),
                lambda: 0.0,
                last_poll_at: poll.last_poll_at,
                last_change_at: None,
                hinted_at: None,
                consecutive_failures: poll.consecutive_failures,
                last_error: None,
                hook_trusted: false,
                confirmed_at: None,
            })
            .unwrap();
        }
        for (key, e) in &errs {
            let adv: BTreeMap<String, String> =
                e.refs.iter().map(|r| (r.clone(), "f".repeat(40))).collect();
            st.record_sync_error(key, "badObject", &"f".repeat(40), &adv, &[], e.since)
                .unwrap();
        }
    }
    let refs = lanternfish_daemon::perms::StorePermSource::open(&path).unwrap();
    // The store reads back what was written (up to the schedule mapping).
    let got = refs.ref_state().unwrap();
    assert_eq!(got.len(), want.len());

    for (k, w) in &want {
        let g = &got[k];
        assert_eq!(
            (
                &g.repo_id,
                &g.default_branch,
                g.state,
                g.discovered_at,
                &g.tips,
                &g.dropped,
                &g.sync_hold,
                g.structure_held_since,
                g.unnameable
            ),
            (
                &w.repo_id,
                &w.default_branch,
                w.state,
                w.discovered_at,
                &w.tips,
                &w.dropped,
                &w.sync_hold,
                w.structure_held_since,
                w.unnameable
            ),
            "{k:?}"
        );
        if let Some(p) = w.poll {
            let g = g.poll.unwrap();
            assert_eq!(
                (g.last_poll_at, g.consecutive_failures),
                (p.last_poll_at, p.consecutive_failures),
                "{k:?}"
            );
        }
    }
    // D37: the durable "tip left" facts read back equal.
    for k in want.keys() {
        let q: Vec<_> = m
            .tip_left(k)
            .into_iter()
            .map(|(n, c, at)| ((k.clone(), n, c), at))
            .collect();
        let qs: Vec<_> = q.iter().map(|(x, _)| x.clone()).collect();
        let got = refs.tip_left_at(&qs).unwrap();
        for ((x, at), g) in q.iter().zip(got) {
            assert_eq!(g, Some(*at), "{x:?}");
        }
    }
    let got_errs = refs.sync_errors().unwrap();
    assert_eq!(
        got_errs.keys().collect::<Vec<_>>(),
        errs.keys().collect::<Vec<_>>()
    );
    for (k, e) in &errs {
        assert_eq!(got_errs[k].refs, e.refs, "{k:?}");
    }
    Arc::new(SqliteRefs {
        perms: m,
        refs,
        _dir: dir,
    })
}

fn sqlite_core(f: &Fx, store: Arc<MemPermStore>) -> Core {
    sqlite_core_from_refs(f, sqlite_refs(store), nav_config())
}

fn sqlite_core_from_refs(f: &Fx, refs: Arc<SqliteRefs>, config: CoreConfig) -> Core {
    let c = clock();
    let vis = SyncedVisibility::new(
        refs,
        c.clone(),
        SyncedConfig {
            max_staleness: Duration::from_secs(86_400),
            host_max_staleness: Default::default(),
            public_visible_to_all: true,
            cache_ttl: Duration::from_secs(30),
            mirrors_root: f.root.clone(),
        },
    );
    Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(vis),
        c,
        config,
    )
}

/// Review item 9: the hidden-variant differential with the ref state read
/// from the real SQLite store, and each variant's answers equal to the
/// in-memory store's (so both stores are under the same battery).
#[test]
fn hidden_lag_states_change_nothing_over_the_sqlite_store() {
    let f = fixture();
    let b = battery(f);
    let base = run(&sqlite_core(f, world(f, Variant::Base)), TARGET, &b);
    let variants = [
        Variant::HiddenPending,
        Variant::HiddenUnfetched,
        Variant::HiddenEmpty,
        Variant::HiddenQuarantinedFirst,
        Variant::HiddenExcluded,
        Variant::HiddenOverdue,
        Variant::HiddenQuarantined,
        Variant::HiddenDefaultMoved,
        Variant::HiddenStale,
        Variant::HiddenStaleUnrecorded,
        Variant::HiddenDisabled,
        Variant::HiddenDisabledUnfetched,
        Variant::HiddenNoCloneUrl,
        Variant::HiddenMaintenance,
        Variant::HiddenStalePastBound,
        Variant::HiddenDeletedPastBound,
        Variant::HiddenNeverChecked,
        Variant::HiddenDefaultAbsent,
        Variant::HiddenDefaultHeld,
        Variant::PrivateSyncError,
        Variant::HiddenClassSyncError,
        Variant::ClassNoDefault,
        Variant::HiddenUnnameable,
        Variant::ClassUnnameable,
    ];
    for v in variants {
        let got = run(&sqlite_core(f, world(f, v)), TARGET, &b);
        if let Some(d) = first_diff(&base, &got, &b) {
            panic!("{v:?} (SQLite) changed the target's responses:\n{d}");
        }
    }
    let unknown = run(
        &sqlite_core(f, world(f, Variant::UnknownLayout)),
        TARGET,
        &b,
    );
    let got = run(
        &sqlite_core(f, world(f, Variant::UnknownLayoutDisabled)),
        TARGET,
        &b,
    );
    if let Some(d) = first_diff(&unknown, &got, &b) {
        panic!("disabled + unknown layout (SQLite) changed the target's responses:\n{d}");
    }
    // Positive controls: bob sees each index-lag variant over SQLite too,
    // with the same answers as over the in-memory store.
    let bob_base = run(&sqlite_core(f, world(f, Variant::Base)), "bob", &b);
    for v in [
        Variant::HiddenUnfetched,
        Variant::HiddenEmpty,
        Variant::HiddenQuarantinedFirst,
        Variant::HiddenExcluded,
        Variant::HiddenOverdue,
        Variant::HiddenQuarantined,
        Variant::HiddenDefaultMoved,
        Variant::HiddenStale,
        Variant::HiddenStaleUnrecorded,
        Variant::HiddenDisabled,
        Variant::HiddenDisabledUnfetched,
        Variant::HiddenNoCloneUrl,
        Variant::HiddenMaintenance,
        Variant::HiddenStalePastBound,
        Variant::HiddenDeletedPastBound,
        Variant::HiddenNeverChecked,
        Variant::HiddenDefaultHeld,
        Variant::HiddenDefaultAbsent,
    ] {
        let sql = run(&sqlite_core(f, world(f, v)), "bob", &b);
        assert!(
            first_diff(&bob_base, &sql, &b).is_some(),
            "{v:?} is invisible to bob over SQLite"
        );
        let mem = run(&synced_core(f, world(f, v)), "bob", &b);
        if let Some(d) = first_diff(&mem, &sql, &b) {
            panic!("{v:?}: the SQLite store answers bob differently:\n{d}");
        }
    }
}

/// `lfs1.<token>` → `SNAP` (lease tokens differ per server).
fn mask_snapshots(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("lfs1.") {
        out.push_str(&rest[..i]);
        out.push_str("SNAP");
        rest = &rest[i + 5..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(rest.len());
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The web UI's pages for the target: status and text (CSRF masked,
/// snapshot tokens normalized), one server per world with the same public
/// URL so every origin-derived byte is equal.
fn ui_pages(core: Core, world: &str) -> Vec<(u16, String)> {
    ui_pages_as(core, world, TARGET)
}

/// [`ui_pages`] signed in as principal `id` (display
/// `target@example.test` whoever it is).
fn ui_pages_as(core: Core, world: &str, id: &str) -> Vec<(u16, String)> {
    let who = [("tok-target-0000", id, "target@example.test")];
    let srv = web::serve(
        core,
        web::tokens_for(&who),
        Some("http://127.0.0.1:7"),
        |cfg| cfg.ui.as_mut().unwrap().clock = clock(),
    );
    let cookie = srv.sign_in(who[0].0);
    let e = web::enc;
    let mut urls = vec![
        "/search?q=func".to_string(),
        "/search?q=func&refs=refs%2F**".to_string(),
        "/search?q=func&refs=refs%2F**&ctx=5".to_string(),
        // Ranked order (ranking design §8.5; strict, as `synced_core`
        // forces): the panel's profile line and the order link.
        "/search?q=func&order=rank".to_string(),
        "/search?q=func&refs=refs%2F**&order=rank".to_string(),
        "/search?q=select%3Afile+func&refs=refs%2F**&order=rank".to_string(),
        "/explain?q=func&refs=refs%2F**&order=rank".to_string(),
        // Repo counts, each row with its commit cell (rank-ui step 2).
        "/search?q=select%3Arepo+func&refs=refs%2F**".to_string(),
        "/search?q=NoSuchTextAnywhere".to_string(),
        // v4: the finder and query help, unscoped.
        "/find?q=http_client".to_string(),
        "/find?q=**%2F*.go".to_string(),
        "/find?q=zzNoSuchFile".to_string(),
        "/explain?q=func".to_string(),
        "/explain?q=func&refs=refs%2F**".to_string(),
    ];
    // Alpha's main commit is also the parent of the visible fork's main.
    // Compare the actual changed row and its patch in each permission world.
    let parent = refs_of(fixture(), "fixtures/alpha")
        .into_iter()
        .find(|(rf, _)| rf == "refs/heads/main")
        .unwrap()
        .1;
    let fork_diff = format!("/compare?repo=fixtures%2Falpha-fork&base={parent}&head=main");
    urls.push(fork_diff.clone());
    urls.push(format!("{fork_diff}&path=src%2Fhttp_client.go"));
    for repo in [
        "fixtures/alpha",
        "fixtures/vendorer",
        "fixtures/alpha-fork",
        "fixtures/zeta",
        "fixtures/nope",
    ] {
        urls.push(format!("/file?repo={}&path=README.md", e(repo)));
        urls.push(format!("/file?repo={}&ref=main&path=README.md", e(repo)));
        urls.push(format!("/tree?repo={}", e(repo)));
        urls.push(format!("/compare?repo={}&base=main&head=main", e(repo)));
        urls.push(format!(
            "/compare?repo={}&base=main&head=feature-x&path=src%2Ffeature_x.go",
            e(repo)
        ));
        urls.push(format!("/tree?repo={}&path=src", e(repo)));
        urls.push(format!("/file?repo={}&path=src%2Fhttp_client.go", e(repo)));
        urls.push(format!("/symbol?sym=NewHttpClient&repo={}", e(repo)));
        urls.push(format!("/find?q=http_client&repo={}", e(repo)));
        urls.push(format!("/find?q=README&repo={}&ref=main", e(repo)));
        urls.push(format!("/explain?q=func+repo%3A{}", e(repo)));
        urls.push(format!(
            "/symbol?sym=healthHandler&kind=references&repo={}",
            e(repo)
        ));
    }
    for sym in [
        "NewHttpClient",
        "healthHandler",
        "FEATURE_X",
        "zzNoSuchSymbol",
    ] {
        urls.push(format!("/symbol?sym={sym}"));
        urls.push(format!("/symbol?sym={sym}&kind=references"));
    }
    for u in [
        "/repos",
        "/repos?q=alpha",
        "/repos?q=zeta",
        "/repos?after=fixtures%2Falpha",
    ] {
        urls.push(u.to_string());
    }
    urls.iter()
        .map(|u| {
            let r = srv.get(u, Some(&cookie), &[]);
            if u.starts_with("/find?") && r.status == 303 {
                let redirected_to_login = r.header("location").and_then(|v| v.split('?').next())
                    == Some("/login");
                let repos_status = srv.get("/repos", Some(&cookie), &[]).status;
                panic!(
                    "{world}: signed-in GET {u} returned 303; login redirect={redirected_to_login}, subsequent /repos status={repos_status}"
                );
            }
            let text = mask_snapshots(&web::mask_csrf(&r.text()));
            (r.status, format!("{u}\n{text}"))
        })
        .collect()
}

/// The web UI half of the index-lag leak property: for the target, every
/// page is byte-identical (status included) whether or not a repo or ref
/// it cannot read is unfetched, empty, overdue, quarantined, has a moved
/// default or a stale ref; and the target's own unfetched repo and
/// overdue repo do show on its search page.
#[test]
fn ui_pages_ignore_hidden_lag_and_show_visible_lag() {
    let f = fixture();
    let base = ui_pages(synced_core(f, world(f, Variant::Base)), "Base");
    assert!(base.iter().any(|(status, text)| *status == 200
        && text.starts_with("/compare?repo=fixtures%2Falpha-fork")
        && text.contains("<pre><code>")
        && text.contains("retries")));
    // The ranked pages rank (strict) and have rows to compare.
    let ranked: Vec<&String> = base
        .iter()
        .map(|(_, t)| t)
        .filter(|t| t.lines().next().is_some_and(|u| u.contains("order=rank")))
        .collect();
    assert_eq!(ranked.len(), 4);
    for t in &ranked[..3] {
        assert!(t.contains("ranked (strict, weights "), "{t}");
        assert!(t.contains("class=\"results\""), "{t}");
        // The order link marks the answer's order (rank-ui step 2).
        assert!(
            t.contains("<strong aria-current=\"true\">ranked</strong>"),
            "{t}"
        );
    }
    // A page with no `order` on this canonical-default server marks
    // canonical, and its link to the ranked order is compared too.
    let canon = &base[0].1;
    assert!(canon.starts_with("/search?q=func\n"), "{canon}");
    assert!(
        canon.contains("<strong aria-current=\"true\">canonical</strong>")
            && canon.contains("order=rank\">ranked</a>"),
        "{canon}"
    );
    assert!(
        ranked[3].contains("<dt>Order</dt><dd>ranked (strict profile"),
        "{}",
        ranked[3]
    );
    // The weight table under it (rank-ui step 2), compared across worlds.
    assert!(
        ranked[3].contains("<dt>Weights</dt><dd>table "),
        "{}",
        ranked[3]
    );
    // The repo-counts table has rows, each with its commit cell.
    let counts = base
        .iter()
        .map(|(_, t)| t)
        .find(|t| t.starts_with("/search?q=select%3Arepo+func"))
        .unwrap();
    assert!(
        counts.contains("<th scope=\"col\">commit</th>")
            && counts.contains("<td><span class=\"commit\" title=\""),
        "{counts}"
    );
    for v in [
        Variant::HiddenPending,
        Variant::HiddenUnfetched,
        Variant::HiddenEmpty,
        Variant::HiddenQuarantinedFirst,
        Variant::HiddenExcluded,
        Variant::HiddenOverdue,
        Variant::HiddenQuarantined,
        Variant::HiddenDefaultMoved,
        Variant::HiddenStale,
        Variant::HiddenStaleUnrecorded,
        Variant::HiddenStalePastBound,
        Variant::HiddenDeletedPastBound,
        Variant::HiddenNeverChecked,
        Variant::HiddenMaintenance,
    ] {
        let got = ui_pages(synced_core(f, world(f, v)), &format!("{v:?}"));
        for (a, b) in base.iter().zip(&got) {
            assert!(a == b, "{v:?} changed a page:\nbase: {a:?}\ngot:  {b:?}");
        }
    }
    let store = world(f, Variant::Base);
    let zeta = zeta_key();
    store.repo(&zeta, RepoVis::Private);
    store.repo_meta(&zeta, "fixtures/zeta", None);
    store.repo_snapshot(&zeta, t0(), &[(acct("100"), unit(&zeta))]);
    store.poll(&zeta, ago(100), never_polled(1));
    store.poll(
        &f.keys["fixtures/vendorer"],
        ago(90_000),
        polled(ago(80_000), 2),
    );
    let got = ui_pages(synced_core(f, store), "VisibleLag");
    let search = &got[0].1;
    assert!(search.contains("ref_not_indexed"), "{search}");
    assert!(search.contains("fixtures/zeta"), "{search}");
    assert!(search.contains("index_stale"), "{search}");
    assert!(search.contains("not fetched yet"), "{search}");
    // The repository list shows the same two states on their rows.
    let repos = &got[got.len() - 4].1;
    assert!(repos.starts_with("/repos\n"), "{repos}");
    assert!(repos.contains("fixtures/zeta"), "{repos}");
    assert!(repos.contains("<code>ref_not_indexed</code>"), "{repos}");
    assert!(repos.contains("<code>index_stale</code>"), "{repos}");
}

// ===================================================================
// D37: shortfalls are scoped to the query
// ===================================================================

/// A lag state of `fixtures/alpha`, granted whole to the target.
type Setup = fn(&Fx, &MemPermStore);

/// A store-only `fixtures/zeta` granted whole to the target.
fn target_zeta(m: &MemPermStore) -> RepoKey {
    let zeta = zeta_key();
    m.repo(&zeta, RepoVis::Private);
    m.repo_meta(&zeta, "fixtures/zeta", Some("refs/heads/main"));
    m.repo_snapshot(&zeta, t0(), &[(acct("100"), unit(&zeta))]);
    zeta
}

/// D37 state table: (name, setup, whether it is a shortfall, the reason
/// the reader sees). Each puts `fixtures/alpha` (served) or
/// `fixtures/zeta` (nothing served), granted whole to the target, in one
/// state.
fn d37_states() -> Vec<(&'static str, Setup, bool, &'static str)> {
    vec![
        (
            "quarantined_served",
            |f, m| m.set_repo_state(&f.keys["fixtures/alpha"], RepoState::Quarantined),
            true,
            "repo_held",
        ),
        (
            "default_held",
            |f, m| {
                let a = &f.keys["fixtures/alpha"];
                m.repo_meta(a, "fixtures/alpha", Some("refs/heads/gone"));
            },
            true,
            "repo_held",
        ),
        (
            "quarantined_first",
            |_, m| quarantine_first(m, &target_zeta(m)),
            true,
            "repo_held",
        ),
        (
            "excluded",
            |_, m| exclude_all(m, &target_zeta(m)),
            true,
            "repo_held",
        ),
        (
            "stale_past_bound",
            |f, m| {
                let a = &f.keys["fixtures/alpha"];
                m.tip_observed(a, "refs/heads/main", Some(&"a".repeat(40)), ago(400));
            },
            true,
            "ref_stale",
        ),
        (
            "host_maintenance",
            |f, m| maintenance(m, &f.keys["fixtures/alpha"]),
            true,
            "repo_held",
        ),
        (
            "ref_cap",
            |f, m| {
                let a = &f.keys["fixtures/alpha"];
                m.sync_hold(a, Some((SYNC_HOLD_REF_CAP, ago(100))));
                m.poll(a, ago(600), polled(ago(5), 0));
            },
            true,
            "repo_held",
        ),
        (
            // R49 review L1: a ref-cap hold freezes nothing, so a repo
            // that is also past its schedule is told as overdue too (its
            // stored refs are no longer known to keep updating).
            "ref_cap_overdue",
            |f, m| {
                let a = &f.keys["fixtures/alpha"];
                m.sync_hold(a, Some((SYNC_HOLD_REF_CAP, ago(100))));
                m.poll(a, ago(90_000), polled(ago(80_000), 7));
            },
            true,
            "index_stale",
        ),
        (
            "never_checked",
            |f, m| never_checked(f, m, &f.keys["fixtures/alpha"]),
            true,
            "index_stale",
        ),
        (
            "host_disabled",
            |f, m| m.host_off(&f.keys["fixtures/alpha"], Some(HostOff::Disabled)),
            false,
            "repo_unavailable",
        ),
        (
            "no_clone_url_zeta",
            |_, m| {
                let z = target_zeta(m);
                m.poll(&z, ago(600), polled(ago(5), 0));
                m.host_off(&z, Some(HostOff::NoCloneUrl));
            },
            false,
            "repo_unavailable",
        ),
        (
            "unfetched",
            |_, m| {
                let z = target_zeta(m);
                m.poll(&z, ago(600), never_polled(3));
            },
            true,
            "ref_not_indexed",
        ),
        (
            "sync_error",
            |f, m| {
                m.sync_error(
                    &f.keys["fixtures/alpha"],
                    Some(ago(50)),
                    &["refs/heads/main"],
                )
            },
            true,
            "sync_error",
        ),
        (
            "overdue",
            |f, m| {
                m.poll(
                    &f.keys["fixtures/alpha"],
                    ago(90_000),
                    polled(ago(80_000), 7),
                )
            },
            true,
            "index_stale",
        ),
        (
            "pending_default",
            |f, m| {
                let a = &f.keys["fixtures/alpha"];
                m.repo_meta(a, "fixtures/alpha", Some("refs/heads/new"));
                m.tip_observed(a, "refs/heads/new", Some(&"a".repeat(40)), ago(30));
            },
            true,
            "ref_not_indexed",
        ),
    ]
}

/// The `/api/search` `Q` of [`scoped_answer`].
fn scoped_q(repos: Option<&[&str]>) -> String {
    match repos {
        Some(r) => format!("func r:^{}$", r[0].replace('/', "\\/")),
        None => "func".to_string(),
    }
}

/// `(complete, skipped reasons naming fixtures/alpha or fixtures/zeta)`
/// of a search scoped to `repos`, and the `/api/search` status of the
/// same scope.
fn scoped_answer(core: &Core, repos: Option<&[&str]>) -> (bool, Vec<String>, u16) {
    let mut a = json!({"query": "func"});
    let q = scoped_q(repos);
    if let Some(r) = repos {
        a["scope"] = json!({"repos": r});
    }
    let v = &call(core, TARGET, "search_code", &a)["ok"];
    let named: Vec<String> = v["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["scope"]["repo"] == "fixtures/alpha" || s["scope"]["repo"] == "fixtures/zeta")
        .map(|s| s["reason"].as_str().unwrap().to_string())
        .collect();
    let body = serde_json::to_vec(&json!({ "Q": q })).unwrap();
    let (st, _) = api(core, TARGET, &body);
    (v["complete"].as_bool().unwrap(), named, st)
}

/// D37 (scoped to the query): a reader of a repo in each state gets the
/// disclosure, `complete:false` and a 422 when the query's scope holds
/// the repo (the default scope, or naming it), and a complete answer and
/// a 200 when the query is scoped to another repo.
#[test]
fn shortfalls_are_scoped_to_the_query() {
    let f = fixture();
    let base = synced_core(f, world(f, Variant::TargetGranted));
    let other: &[&str] = &["fixtures/edge"];
    let (c, named, st) = scoped_answer(&base, Some(other));
    assert!(
        c && named.is_empty() && st == 200,
        "control: {c} {named:?} {st}"
    );
    for (name, setup, shortfall, reason) in d37_states() {
        let m = world(f, Variant::TargetGranted);
        setup(f, &m);
        let core = synced_core(f, m);
        let own: &[&str] = if name.contains("first")
            || name.ends_with("zeta")
            || name == "excluded"
            || name == "unfetched"
        {
            &["fixtures/zeta"]
        } else {
            &["fixtures/alpha"]
        };
        for scope in [None, Some(own)] {
            let (c, named, st) = scoped_answer(&core, scope);
            assert!(
                named.iter().any(|r| r == reason),
                "{name} {scope:?}: {named:?}"
            );
            assert_eq!(c, !shortfall, "{name} {scope:?}");
            assert_eq!(st == 200, !shortfall, "{name} {scope:?}: {st}");
            // O4, disclose mode: always a 200 here (no budget stop), the
            // state named, `complete` and `ShardsSkipped` as D37 rules.
            let (st, v) = api_disclose(&core, TARGET, &scoped_q(scope));
            assert_eq!(st, 200, "{name} {scope:?}: {v}");
            assert!(!skips(&v["Lanternfish"], reason).is_empty(), "{name}: {v}");
            assert_eq!(v["Lanternfish"]["complete"], !shortfall, "{name}: {v}");
            assert_eq!(
                v["Result"]["ShardsSkipped"],
                u64::from(shortfall),
                "{name} {scope:?}: {v}"
            );
            if scope.is_none() {
                assert!(
                    !v["Result"]["Files"].as_array().unwrap().is_empty(),
                    "{name}: the results that exist: {v}"
                );
            }
        }
        let (c, named, st) = scoped_answer(&core, Some(other));
        assert!(named.is_empty(), "{name}: out of scope, named {named:?}");
        assert!(c, "{name}: a query scoped elsewhere is complete");
        assert_eq!(st, 200, "{name}: a query scoped elsewhere is a 200");
        let (st, v) = api_disclose(&core, TARGET, &scoped_q(Some(other)));
        assert_eq!(st, 200, "{name}: {v}");
        assert_eq!(v["Lanternfish"]["complete"], true, "{name}: {v}");
        assert_eq!(v["Lanternfish"]["skipped"], json!([]), "{name}: {v}");
        assert_eq!(v["Result"]["ShardsSkipped"], 0, "{name}: {v}");
        let v = &call(
            &core,
            TARGET,
            "list_refs",
            &json!({"repo": "fixtures/edge"}),
        )["ok"];
        assert_eq!(v["complete"], true, "{name}: {v}");
    }
}

/// D37 for `list_repos` (web UI v2; leak review M1): for a reader of a
/// repo in each state, a listing whose window holds the repo has its row
/// with the state's note, and is incomplete exactly when the state is a
/// shortfall; a listing filtered or paged past it names nothing of it and
/// is complete. Paging one row at a time loses no row and never moves
/// backwards.
#[test]
fn list_repos_states_are_scoped_to_the_window() {
    let f = fixture();
    let base = synced_core(f, world(f, Variant::TargetGranted));
    let all = |core: &Core| -> Vec<String> {
        call(core, TARGET, "list_repos", &json!({}))["ok"]["results"]["repos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["repo"].as_str().unwrap().to_string())
            .collect()
    };
    let control = &call(&base, TARGET, "list_repos", &json!({"match": "edge"}))["ok"];
    assert_eq!(control["complete"], true, "control: {control}");
    for (name, setup, shortfall, reason) in d37_states() {
        let m = world(f, Variant::TargetGranted);
        setup(f, &m);
        let core = synced_core(f, m);
        let own = if name.contains("first")
            || name.ends_with("zeta")
            || name == "excluded"
            || name == "unfetched"
        {
            "fixtures/zeta"
        } else {
            "fixtures/alpha"
        };
        // Inside the window: the row and its note.
        let pre = own.trim_end_matches("/zeta").trim_end_matches("/alpha");
        for a in [
            json!({}),
            json!({"prefix": own}),
            json!({"match": &own[pre.len() + 1..]}),
        ] {
            let v = &call(&core, TARGET, "list_repos", &a)["ok"];
            let row = v["results"]["repos"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["repo"] == own)
                .unwrap_or_else(|| panic!("{name} {a}: no row for {own}: {v}"));
            let notes: Vec<&str> = row["notes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n["reason"].as_str().unwrap())
                .collect();
            assert!(notes.contains(&reason), "{name} {a}: {row}");
            assert_eq!(v["complete"], !shortfall, "{name} {a}: {v}");
        }
        // Outside it: by filter, by host, and paged past.
        for a in [
            json!({"match": "edge"}),
            json!({"prefix": "fixtures/v"}),
            json!({"after": own}),
            json!({"limit": 1, "after": "fixtures/edge", "prefix": "fixtures/v"}),
        ] {
            let v = &call(&core, TARGET, "list_repos", &a)["ok"];
            let text = v.to_string();
            assert_eq!(v["complete"], true, "{name} {a}: {v}");
            assert!(!text.contains(own) || a["after"] == own, "{name} {a}: {v}");
            assert_eq!(v["skipped"], json!([]), "{name} {a}: {v}");
        }
        // One row a page: the same rows, strictly forward.
        let want = all(&core);
        let mut seen: Vec<String> = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut a = json!({"limit": 1});
            if let Some(x) = &after {
                a["after"] = json!(x);
            }
            let v = &call(&core, TARGET, "list_repos", &a)["ok"];
            for r in v["results"]["repos"].as_array().unwrap() {
                seen.push(r["repo"].as_str().unwrap().to_string());
            }
            match v["results"]["next_after"].as_str() {
                Some(n) => {
                    assert!(after.as_deref().is_none_or(|x| n > x), "{name}: backwards");
                    after = Some(n.to_string());
                }
                None => break,
            }
        }
        assert_eq!(seen, want, "{name}: paging");
    }
}

/// D37 (host-disabled): a repo its code host made unavailable is served
/// to nobody (it was served before), and every reader holding a unit of
/// it, a `Classes` one too, is told so as `repo_unavailable` with the
/// cause: informational (`complete` stays true, `/api/search` 200), the
/// single-target tools `unknown_repo` naming the cause. A grant past
/// `max_staleness` tells nothing (D4). A disabled repo whose refs the
/// policy dropped as host-internal is unavailable, not "excluded".
/// Re-enabled, it is served again.
#[test]
fn a_host_disabled_repo_is_unavailable_and_not_served() {
    let f = fixture();
    let store = world(f, Variant::TargetGranted);
    let core = synced_core(f, store.clone());
    let alpha = &f.keys["fixtures/alpha"];
    let alpha_hits = |core: &Core, who: &str| {
        let v = &call(
            core,
            who,
            "search_code",
            &json!({"query": "func", "refs": ["refs/**"]}),
        )["ok"];
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["repo"] == "fixtures/alpha")
            .count()
    };
    assert!(alpha_hits(&core, TARGET) > 0);
    let before = call(
        &core,
        TARGET,
        "list_refs",
        &json!({"repo": "fixtures/edge"}),
    );
    // Each reader's `complete` before (bob is `perm_stale` on Gerrit).
    let complete0 = |who: &str| {
        call(&core, who, "search_code", &json!({"query": "func"}))["ok"]["complete"].clone()
    };
    let c0 = [(TARGET, complete0(TARGET)), ("bob", complete0("bob"))];
    let s0 = [
        (TARGET, api(&core, TARGET, br#"{"Q": "func"}"#).0),
        ("bob", api(&core, "bob", br#"{"Q": "func"}"#).0),
    ];
    for (off, cause) in [
        (HostOff::Disabled, "its code host reports it disabled"),
        (
            HostOff::NoCloneUrl,
            "its code host gives no clone URL for it",
        ),
    ] {
        store.host_off(alpha, Some(off));
        for who in [TARGET, "bob"] {
            assert_eq!(alpha_hits(&core, who), 0, "{who}: served while unavailable");
            let v = &call(&core, who, "search_code", &json!({"query": "func"}))["ok"];
            let base = &c0.iter().find(|(w, _)| *w == who).unwrap().1;
            assert_eq!(&v["complete"], base, "{who}: {v}");
            assert_eq!(
                hints(v, "repo_unavailable"),
                [(
                    &json!({"repo": "fixtures/alpha"}),
                    format!(
                        "unavailable on its code host: {cause}; lanternfish serves nothing of it \
                         until the host makes it available again"
                    )
                    .as_str()
                )],
                "{who}"
            );
            for (tool, a) in [
                ("list_refs", json!({"repo": "fixtures/alpha"})),
                ("list_tree", json!({"repo": "fixtures/alpha"})),
                (
                    "read_file",
                    json!({"repo": "fixtures/alpha", "path": "README.md"}),
                ),
            ] {
                let e = call(&core, who, tool, &a);
                assert_eq!(e["err"]["error"]["code"], "unknown_repo", "{e}");
                assert_eq!(
                    e["err"]["error"]["detail"],
                    format!(
                        "repo fixtures/alpha is unavailable: {cause}; lanternfish serves nothing of it"
                    )
                );
            }
            let base = s0.iter().find(|(w, _)| *w == who).unwrap().1;
            let (st, body) = api(&core, who, br#"{"Q": "func"}"#);
            assert_eq!(st, base, "{who}: {body}");
            let (st, body) = api(&core, who, br#"{"Q": "func r:fixtures/alpha"}"#);
            assert_eq!(st, base, "{who}: {body}");
        }
        // Out of scope: nothing named (the view generation moves: the
        // visible ref set did).
        let now = call(
            &core,
            TARGET,
            "list_refs",
            &json!({"repo": "fixtures/edge"}),
        );
        for k in ["complete", "skipped", "results"] {
            assert_eq!(now["ok"][k], before["ok"][k], "{k}");
        }
        // Carol has no grant on alpha: as if it did not exist.
        let v = &call(&core, "carol", "search_code", &json!({"query": "func"}))["ok"];
        assert!(skips(v, "repo_unavailable").is_empty(), "{v}");
    }
    // Re-enabled: served again, nothing named.
    store.host_off(alpha, None);
    assert!(alpha_hits(&core, TARGET) > 0);
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert!(skips(v, "repo_unavailable").is_empty(), "{v}");

    // `Classes` mode: the target holds class c1 of the Gerrit repo.
    let fork = &f.keys["fixtures/alpha-fork"];
    store.host_off(fork, Some(HostOff::Disabled));
    let v = &call(
        &core,
        TARGET,
        "search_code",
        &json!({"query": "func", "refs": ["refs/**"]}),
    )["ok"];
    assert_eq!(skips(v, "repo_unavailable").len(), 1, "{v}");
    assert!(
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["repo"] != "fixtures/alpha-fork"),
        "{v}"
    );
    store.host_off(fork, None);

    // Disabled with every ref dropped as host-internal (Azure DevOps,
    // GitHub): unavailable, not held as "excluded".
    let zeta = target_zeta(&store);
    store.poll(&zeta, ago(600), polled(ago(5), 0));
    store.drop_ref(&zeta, "refs/heads/main", DropReason::HostInternal);
    store.host_off(&zeta, Some(HostOff::Disabled));
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert!(skips(v, "repo_held").is_empty(), "{v}");
    assert_eq!(skips(v, "repo_unavailable").len(), 1, "{v}");
    assert_eq!(v["complete"], true, "{v}");

    // D4: a grant past max_staleness tells nothing of the state.
    let stale = |off: Option<HostOff>| {
        let m = world(f, Variant::StaleGrantQuiet);
        m.host_off(&zeta_key(), off);
        m.host_off(&omega_key(), off);
        run(&synced_core(f, m), TARGET, &battery(f))
    };
    let (want, got) = (stale(None), stale(Some(HostOff::Disabled)));
    if let Some(d) = first_diff(&want, &got, &battery(f)) {
        panic!("a stale grant disclosed a host-disabled repo:\n{d}");
    }
}

/// D37 (the bound): a served ref trailing the commit lanternfish fetched
/// moves only `index_lag_s` up to `[serve] index_lag_bound_s` (30 s by
/// default), counted from when the store's tip left the served commit;
/// past it, an answer over that ref is `ref_stale {repo, ref}`,
/// `complete: false`, a 422 on `/api/search`. Answers over the repo's
/// other refs, and queries scoped elsewhere, stay complete. A re-push
/// keeps the first time; a ref back at its served commit starts over; a
/// restart keeps it (the store records it).
#[test]
fn a_ref_trailing_the_store_past_the_bound_is_ref_stale() {
    let f = fixture();
    let store = world(f, Variant::TargetGranted);
    let core = synced_core(f, store.clone());
    let alpha = &f.keys["fixtures/alpha"];
    let served_main = refs_of(f, "fixtures/alpha")
        .into_iter()
        .find(|(n, _)| n == "refs/heads/main")
        .unwrap()
        .1;
    let over = |core: &Core, rf: &str| {
        call(
            core,
            TARGET,
            "search_code",
            &json!({"query": "func", "scope": {"repos": ["fixtures/alpha"]}, "refs": [rf]}),
        )["ok"]
            .clone()
    };
    let api_alpha = |core: &Core| api(core, TARGET, br#"{"Q": "func r:fixtures/alpha"}"#).0;
    // Under the bound: the lag figure only.
    store.tip_observed(alpha, "refs/heads/main", Some(&"a".repeat(40)), ago(30));
    let v = over(&core, "main");
    assert_eq!(v["complete"], true, "{v}");
    assert_eq!(v["index_lag_s"], 30, "{v}");
    assert!(skips(&v, "ref_stale").is_empty(), "{v}");
    assert_eq!(api_alpha(&core), 200);
    // Re-pushed: still 30 s since the tip left the served commit.
    store.tip_observed(alpha, "refs/heads/main", Some(&"b".repeat(40)), ago(2));
    let v = over(&core, "main");
    assert_eq!(v["index_lag_s"], 30, "re-push keeps the first time: {v}");
    // A restart keeps it (second leak review, MEDIUM 2: was 2 s).
    let restarted = synced_core(f, store.clone());
    let v = over(&restarted, "main");
    assert_eq!(v["index_lag_s"], 30, "restart: {v}");
    assert_eq!(v["complete"], true, "{v}");
    let store = world(f, Variant::TargetGranted);
    store.tip_observed(alpha, "refs/heads/main", Some(&"c".repeat(40)), ago(31));
    let fresh = synced_core(f, store.clone());
    let v = over(&fresh, "main");
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(
        hints(&v, "ref_stale"),
        [(
            &json!({"repo": "fixtures/alpha", "ref": "refs/heads/main"}),
            "served behind what lanternfish fetched (a newer commit, or the ref's deletion): \
             that was fetched 31 s ago, past the 30 s bound; retry later"
        )]
    );
    assert_eq!(api_alpha(&fresh), 422);
    // Re-pushed past the bound: still 31 s, still short.
    store.tip_observed(alpha, "refs/heads/main", Some(&"e".repeat(40)), ago(1));
    let v = over(&fresh, "main");
    assert_eq!(v["index_lag_s"], 31, "{v}");
    assert_eq!(skips(&v, "ref_stale").len(), 1, "{v}");
    // The default scope is over main too.
    let v = &call(&fresh, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(skips(v, "ref_stale").len(), 1, "{v}");
    for (tool, a) in [
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "README.md"}),
        ),
        (
            "list_tree",
            json!({"repo": "fixtures/alpha", "ref": "main"}),
        ),
        ("list_refs", json!({"repo": "fixtures/alpha"})),
    ] {
        let v = &call(&fresh, TARGET, tool, &a)["ok"];
        assert_eq!(v["complete"], false, "{tool}: {v}");
        assert_eq!(skips(v, "ref_stale").len(), 1, "{tool}: {v}");
    }
    // Over the repo's other refs, or another repo: complete.
    let v = over(&fresh, "release-1.0");
    assert_eq!(v["complete"], true, "{v}");
    assert!(skips(&v, "ref_stale").is_empty(), "{v}");
    let v = &call(
        &fresh,
        TARGET,
        "read_file",
        &json!({"repo": "fixtures/alpha", "ref": "release-1.0", "path": "README.md"}),
    )["ok"];
    assert_eq!(v["complete"], true, "{v}");
    let v = &call(
        &fresh,
        TARGET,
        "list_refs",
        &json!({"repo": "fixtures/alpha", "glob": "refs/heads/release-*"}),
    )["ok"];
    assert_eq!(v["complete"], true, "{v}");
    assert_eq!(
        api(&fresh, TARGET, br#"{"Q": "func r:fixtures/edge"}"#).0,
        200
    );
    // Back at its served commit: fresh, the entry gone; a new move counts
    // from itself.
    store.tip_observed(alpha, "refs/heads/main", Some(&served_main), ago(0));
    assert_eq!(over(&fresh, "main")["complete"], true);
    store.tip_observed(alpha, "refs/heads/main", Some(&"d".repeat(40)), ago(5));
    let v = over(&fresh, "main");
    assert_eq!(v["index_lag_s"], 5, "{v}");
    assert_eq!(v["complete"], true, "{v}");
    // The key: a bound of 0 makes any trailing ref a shortfall.
    let strict = synced_core_bound(f, store.clone(), Some(0));
    let v = over(&strict, "main");
    assert_eq!(v["complete"], false, "{v}");
    assert!(
        hints(&v, "ref_stale")[0].1.contains("past the 0 s bound"),
        "{v}"
    );
}

/// D37 (web UI): each state reaches the search page in words, with its
/// code and the hint: the heading of an incomplete answer names the
/// first shortfall; an unavailable repo is listed under a "Complete"
/// heading.
#[test]
fn the_search_page_names_each_state_in_words() {
    let f = fixture();
    for (name, setup, shortfall, reason) in d37_states() {
        let m = world(f, Variant::TargetGranted);
        setup(f, &m);
        let page = ui_search_text(f, &m);
        let label = lanternfish_server::web::view::reason_label(reason).unwrap();
        assert!(
            page.contains(&format!("{label} ({reason})")),
            "{name}: {page}"
        );
        if shortfall {
            assert!(page.contains("Incomplete: "), "{name}: {page}");
            assert!(!page.contains("see skipped entries"), "{name}: {page}");
        } else {
            assert!(page.contains("<strong>Complete</strong>"), "{name}: {page}");
        }
    }
}

/// D37 and the 50-entry cap: informational `repo_unavailable` entries,
/// however many, never make `/api/search` a 422 (the cap's overflow entry
/// is not informational), and never push a shortfall out of the list: a
/// held repo among them keeps `complete:false` and its own entry.
#[test]
fn many_unavailable_repos_never_hide_or_fake_a_shortfall() {
    let f = fixture();
    let store = world(f, Variant::TargetGranted);
    for i in 0..60 {
        let k = RepoKey::new(hid("ga"), HostRepoId::new(format!("off{i:02}")).unwrap());
        store.repo(&k, RepoVis::Private);
        store.repo_meta(&k, &format!("fixtures/aoff{i:02}"), Some("refs/heads/main"));
        store.repo_snapshot(&k, t0(), &[(acct("100"), unit(&k))]);
        store.poll(&k, ago(600), polled(ago(5), 0));
        store.host_off(&k, Some(HostOff::Disabled));
    }
    let core = synced_core(f, store.clone());
    let (base_st, _) = api(
        &synced_core(f, world(f, Variant::TargetGranted)),
        TARGET,
        br#"{"Q": "func"}"#,
    );
    let (st, body) = api(&core, TARGET, br#"{"Q": "func"}"#);
    assert_eq!(st, base_st, "{body}");
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(skips(v, "repo_unavailable").len(), 49, "{v}");
    // Plus a held repo whose id sorts after them all.
    let z = target_zeta(&store);
    quarantine_first(&store, &z);
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(skips(v, "repo_held").len(), 1, "{v}");
    assert_eq!(api(&core, TARGET, br#"{"Q": "func"}"#).0, 422);
}

/// D37 (`Classes` mode): a reader holding a class of a host-disabled
/// Gerrit repo that no ref is in is told nothing: every answer is the
/// same as with the repo enabled. A reader of a class a ref is in is told.
#[test]
fn a_class_with_no_ref_tells_nothing_of_a_disabled_repo() {
    let f = fixture();
    let fork = &f.keys["fixtures/alpha-fork"];
    let w = |off: bool| {
        let m = world(f, Variant::Base);
        m.link("dave", &hid("ge"), "202");
        m.user_snapshot(&hid("ge"), "202", t0(), true, &[class(fork, "c9")]);
        if off {
            m.host_off(fork, Some(HostOff::Disabled));
        }
        m
    };
    let b = battery(f);
    let want = run(&synced_core(f, w(false)), "dave", &b);
    let got = run(&synced_core(f, w(true)), "dave", &b);
    if let Some(d) = first_diff(&want, &got, &b) {
        panic!("a classless reader learned of the disabled repo:\n{d}");
    }
    let core = synced_core(f, w(true));
    let v = &call(&core, TARGET, "search_code", &json!({"query": "func"}))["ok"];
    assert_eq!(skips(v, "repo_unavailable").len(), 1, "{v}");
}

/// [`synced_core`] on the lean arm, with the navigation tools.
fn lean_core(f: &Fx, store: Arc<MemPermStore>) -> Core {
    let c = clock();
    let vis = SyncedVisibility::new(
        store,
        c.clone(),
        SyncedConfig {
            max_staleness: Duration::from_secs(86_400),
            host_max_staleness: Default::default(),
            public_visible_to_all: true,
            cache_ttl: Duration::from_secs(30),
            mirrors_root: f.root.clone(),
        },
    );
    let lean = lanternfish_server::toolset::Arm::Lean;
    let toolset = lanternfish_server::toolset::Toolset::new(lean, None).unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(vis),
        c,
        CoreConfig {
            toolset: toolset.with_nav(true).unwrap(),
            ..nav_config()
        },
    )
}

/// The lean arm's status line counts disabled repositories. To callers whose
/// access is by class, and who hold no class that a ref of a disabled one is
/// in, every whole answer (text, JSON, error) that names it is that for a
/// name nobody has, and that of a server where it is not disabled. A reader
/// of a class that a ref is in is told.
#[test]
fn a_lean_answer_tells_a_class_reader_nothing_of_a_hidden_disabled_repo() {
    let f = fixture();
    let fork = &f.keys["fixtures/alpha-fork"];
    let w = |off: bool| {
        let m = world(f, Variant::Base);
        // dave: a class that no ref is in, and a repository to read.
        // erin: a class that was taken away since.
        m.link("dave", &hid("ge"), "202");
        m.user_snapshot(&hid("ge"), "202", t0(), true, &[class(fork, "c9")]);
        m.explicit("dave", &unit(&f.keys["fixtures/edge"]), None);
        m.link("erin", &hid("ge"), "203");
        m.user_snapshot(&hid("ge"), "203", t0(), true, &[class(fork, "c1")]);
        m.user_snapshot(&hid("ge"), "203", t0(), true, &[]);
        if off {
            m.host_off(fork, Some(HostOff::Disabled));
        }
        lean_core(f, m)
    };
    let calls = |repo: &str| {
        let mut all = vec![
            ("search_code", json!({"query": "func"})),
            ("glob", json!({"pattern": "**"})),
            ("list_repos", json!({})),
            ("list_repos", json!({"match": repo})),
            ("list_refs", json!({"repo": repo})),
            ("read_file", json!({"repo": repo, "path": "README.md"})),
            (
                "search_code",
                json!({"query": format!("repo:{repo} func"), "syntax": "zoekt"}),
            ),
        ];
        for repos in [json!([repo]), json!([repo, "fixtures/edge"])] {
            let scope = json!({"repos": repos});
            all.push(("search_code", json!({"query": "func", "scope": scope})));
            all.push(("glob", json!({"pattern": "**", "scope": scope})));
        }
        for tool in ["lf_nav_definitions", "lf_nav_references"] {
            all.push((tool, json!({"symbol": "main"})));
            all.push((tool, json!({"symbol": "main", "repo": repo})));
            all.push((tool, json!({"symbol": "main", "repos": [repo]})));
        }
        all
    };
    // As long as the other name, and in no repository's.
    let (named, nobodys) = (calls("fixtures/alpha-fork"), calls("fixtures/alpha-none"));
    let (off, on) = (w(true), w(false));
    for who in ["dave", "erin"] {
        let got = run(&off, who, &named);
        if let Some(d) = first_diff(&run(&on, who, &named), &got, &named) {
            panic!("{who} learned of the disabled repo:\n{d}");
        }
        let missing = run(&off, who, &nobodys);
        for ((a, b), (tool, args)) in got.iter().zip(&missing).zip(&named) {
            let a = a.to_string();
            assert!(!a.contains("disabled"), "{who}: {tool} {args}: {a}");
            let a = a.replace("fixtures/alpha-fork", "fixtures/alpha-none");
            assert_eq!(a, b.to_string(), "{who}: {tool} {args}");
        }
    }
    // The control: every call is over it for who can see it.
    for (v, (tool, args)) in run(&off, TARGET, &named).iter().zip(&named) {
        let text = v["text"].as_str().unwrap();
        assert!(text.contains("reports it disabled"), "{tool} {args}: {v}");
        if v.get("ok").is_some() {
            let mut lines = text.lines().filter(|l| l.starts_with("answer: "));
            let line = lines.next().unwrap();
            assert!(line.contains("; 1 repo unavailable ("), "{tool}: {line}");
        }
    }
}

/// Shorthand for the held states with nothing served (excluded,
/// quarantined on the first fetch): `fixtures/omega` names the store-only
/// `ga/fixtures/omega` and answers its hold under its full id, for the
/// target granted it. (The hidden variants cover the same shorthand for
/// bob's copy: byte-identical for the target.)
#[test]
fn shorthand_names_a_held_repo_with_nothing_served() {
    let f = fixture();
    for (name, held) in [
        ("excluded", exclude_all as fn(&MemPermStore, &RepoKey)),
        ("quarantined_first", quarantine_first),
    ] {
        let store = world(f, Variant::Base);
        let om = omega_key();
        store.repo(&om, RepoVis::Private);
        store.repo_meta(&om, OMEGA_ID, Some("refs/heads/main"));
        store.repo_snapshot(&om, t0(), &[(acct("100"), unit(&om))]);
        held(&store, &om);
        let core = synced_core(f, store);
        let e = call(
            &core,
            TARGET,
            "list_refs",
            &json!({"repo": "fixtures/omega"}),
        );
        assert_eq!(e["err"]["error"]["code"], "ref_not_indexed", "{name}: {e}");
        let d = e["err"]["error"]["detail"].as_str().unwrap();
        assert!(
            d.starts_with(&format!("repo {OMEGA_ID} is not indexed: ")),
            "{name}: {d}"
        );
        let v = &call(
            &core,
            TARGET,
            "search_code",
            &json!({"query": "func", "scope": {"repos": ["fixtures/omega"]}}),
        )["ok"];
        assert_eq!(v["complete"], false, "{name}: {v}");
        assert_eq!(
            skips(v, "repo_held")[0]["scope"],
            json!({"repo": OMEGA_ID}),
            "{name}: {v}"
        );
    }
}

/// D79: a reader of an assigned class learns the same generic state for
/// quarantine and a ref-cap hold. An indexer-held default remains private.
#[test]
fn class_readers_get_one_generic_sync_hold_while_nonreaders_see_nothing() {
    let f = fixture();
    let fork = &f.keys["fixtures/alpha-fork"];
    let refs = refs_of(f, "fixtures/alpha-fork");
    let w = |state: &str, repo_mode: bool| {
        let m = world(f, Variant::Base);
        m.link("dave", &hid("ge"), "202");
        m.user_snapshot(&hid("ge"), "202", t0(), true, &[class(fork, "c9")]);
        if repo_mode {
            m.classes(fork, Some(AclMode::Repo), &[]);
            m.repo_snapshot(fork, t0(), &[(acct("201"), unit(fork))]);
        }
        // HEAD names a c2 branch (the target holds c1 only).
        m.repo_meta(fork, "fixtures/alpha-fork", Some(&refs[1].0));
        match state {
            "no_default" => m.repo_meta(fork, "fixtures/alpha-fork", None),
            "quarantined" => m.set_repo_state(fork, RepoState::Quarantined),
            // R49: the advertisement is over a cap (it spans every class).
            "ref_cap" => m.sync_hold(fork, Some((SYNC_HOLD_REF_CAP, ago(100)))),
            _ => {}
        }
        m
    };
    let b = battery(f);
    let base = run(&synced_core(f, w("", false)), TARGET, &b);
    let missing_default = run(&synced_core(f, w("no_default", false)), TARGET, &b);
    assert!(first_diff(&base, &missing_default, &b).is_none());
    let quarantined = run(&synced_core(f, w("quarantined", false)), TARGET, &b);
    let capped = run(&synced_core(f, w("ref_cap", false)), TARGET, &b);
    assert!(first_diff(&base, &quarantined, &b).is_some());
    assert!(first_diff(&quarantined, &capped, &b).is_none());
    let absent = run(&synced_core(f, w("", false)), "dave", &b);
    for state in ["no_default", "quarantined", "ref_cap"] {
        let got = run(&synced_core(f, w(state, false)), "dave", &b);
        assert!(first_diff(&absent, &got, &b).is_none(), "{state}");
    }
    for state in ["no_default", "quarantined", "ref_cap"] {
        let v = &call(
            &synced_core(f, w(state, true)),
            "carol",
            "search_code",
            &json!({"query": "func"}),
        )["ok"];
        assert_eq!(
            hints(v, "repo_held").len(),
            1,
            "Repo-mode control, {state}: {v}"
        );
    }
}

/// R49: a `repo_cap` drop reaches a ref-class reader only as "not indexed
/// yet", a shortfall with no cause, on every surface: the cap is over an
/// advertisement that spans classes the reader may lack. Positive
/// control: a reader of the whole repo (`Repo` mode) gets the reason.
#[test]
fn classes_mode_renders_a_repo_cap_drop_as_not_indexed_yet() {
    let f = fixture();
    let fork = &f.keys["fixtures/alpha-fork"];
    let refs = refs_of(f, "fixtures/alpha-fork");
    let capped = "refs/heads/capped-c1";
    let w = |repo_mode: bool| {
        let m = world(f, Variant::Base);
        if repo_mode {
            m.classes(fork, Some(AclMode::Repo), &[]);
            m.repo_snapshot(fork, t0(), &[(acct("201"), unit(fork))]);
        } else {
            let mut pairs: Vec<(&str, &str)> = refs
                .iter()
                .enumerate()
                .map(|(i, (n, _))| (n.as_str(), if i == 0 { "c1" } else { "c2" }))
                .collect();
            pairs.push((capped, "c1"));
            m.classes(fork, Some(AclMode::Classes), &pairs);
        }
        m.drop_ref(fork, capped, DropReason::RepoCap);
        m
    };
    let named = |core: &Core, who: &str| {
        call(
            core,
            who,
            "search_code",
            &json!({"query": "func", "scope": {"repos": ["fixtures/alpha-fork"]}, "refs": [capped]}),
        )
    };
    let core = synced_core(f, w(false));
    let v = &named(&core, TARGET)["ok"];
    assert_eq!(v["complete"], false, "{v}");
    let s = skips(v, "ref_not_indexed");
    assert_eq!(s.len(), 1, "{v}");
    assert_eq!(
        s[0]["suggested"]["hint"], "synced, not yet indexed; retry after index_lag_s",
        "{v}"
    );
    let lr = call(
        &core,
        TARGET,
        "list_refs",
        &json!({"repo": "fixtures/alpha-fork"}),
    );
    let mut all = run(&core, TARGET, &battery(f));
    all.push(named(&core, TARGET));
    all.push(lr);
    // The drop reason renders only as "by policy (<reason>)"; the
    // per-query `repo_cap` truncation entry is unrelated and may appear.
    for out in &all {
        let t = out.to_string();
        assert!(!t.contains("(repo_cap)") && !t.contains("by policy"), "{t}");
    }

    let core = synced_core(f, w(true));
    let v = &named(&core, "carol")["ok"];
    assert_eq!(
        skips(v, "ref_not_indexed")[0]["suggested"]["hint"],
        "not indexed by policy (repo_cap)",
        "Repo-mode control: {v}"
    );
}

/// R49 review L4 (final review M-1): a ref-cap hold still updates its
/// stored refs, so a stored ref not indexed yet is "being indexed" to a
/// reader of the whole repo, beside the hold. The default stays `main`
/// (a moved default would disclose the ref by another path) and the
/// query names the waiting ref; a quarantine of the same repo is the
/// control (a freezing hold removes the pending view).
#[test]
fn a_ref_cap_hold_keeps_a_repo_readers_pending_refs() {
    let f = fixture();
    let ask = |hold: &str| {
        let m = world(f, Variant::TargetGranted);
        let a = &f.keys["fixtures/alpha"];
        match hold {
            "ref_cap" => m.sync_hold(a, Some((SYNC_HOLD_REF_CAP, ago(100)))),
            _ => m.set_repo_state(a, RepoState::Quarantined),
        }
        m.poll(a, ago(600), polled(ago(5), 0));
        m.tip_observed(a, "refs/heads/new", Some(&"a".repeat(40)), ago(30));
        let core = synced_core(f, m);
        call(
            &core,
            TARGET,
            "search_code",
            &json!({"query": "func", "scope": {"repos": ["fixtures/alpha"]},
                    "refs": ["refs/heads/new"]}),
        )["ok"]
            .clone()
    };
    let v = ask("ref_cap");
    let s = skips(&v, "ref_not_indexed");
    assert_eq!(s.len(), 1, "{v}");
    assert_eq!(
        s[0]["scope"],
        json!({"repo": "fixtures/alpha", "ref": "refs/heads/new"}),
        "{v}"
    );
    assert!(!skips(&v, "repo_held").is_empty(), "{v}");
    let q = ask("quarantined");
    assert!(skips(&q, "ref_not_indexed").is_empty(), "control: {q}");
    assert!(!skips(&q, "repo_held").is_empty(), "control: {q}");
}

/// R49: a ref-cap hold freezes nothing, so it must not remove a disclosure
/// either. The fork's default moves to a new ref in the target's class c1
/// (a moved default the target is told of, A4); a `ref_cap` hold on the
/// fork (driven by refs the target may not see) leaves every answer to
/// the target equal across D79 causes, and leaves dave unchanged.
#[test]
fn a_ref_cap_hold_never_removes_a_classes_disclosure() {
    let f = fixture();
    let fork = &f.keys["fixtures/alpha-fork"];
    let refs = refs_of(f, "fixtures/alpha-fork");
    let w = |moved: bool, state: &str| {
        let m = world(f, Variant::Base);
        m.link("dave", &hid("ge"), "202");
        m.user_snapshot(&hid("ge"), "202", t0(), true, &[class(fork, "c9")]);
        if moved {
            let mut pairs: Vec<(&str, &str)> = refs
                .iter()
                .enumerate()
                .map(|(i, (n, _))| (n.as_str(), if i == 0 { "c1" } else { "c2" }))
                .collect();
            pairs.push(("refs/heads/new-c1", "c1"));
            m.classes(fork, Some(AclMode::Classes), &pairs);
            m.tip_observed(fork, "refs/heads/new-c1", Some(&"c".repeat(40)), ago(20));
            m.repo_meta(fork, "fixtures/alpha-fork", Some("refs/heads/new-c1"));
        }
        if state == "ref_cap" {
            m.sync_hold(fork, Some((SYNC_HOLD_REF_CAP, ago(100))));
        }
        if state == "quarantine" {
            m.set_repo_state(fork, RepoState::Quarantined);
        }
        m
    };
    let b = battery(f);
    let still = run(&synced_core(f, w(false, "")), TARGET, &b);
    let moved = run(&synced_core(f, w(true, "")), TARGET, &b);
    assert!(
        first_diff(&still, &moved, &b).is_some(),
        "control: the moved default reaches the target"
    );
    for p in [TARGET, "dave"] {
        for mv in [false, true] {
            let base = run(
                &synced_core(f, w(mv, if p == TARGET { "quarantine" } else { "" })),
                p,
                &b,
            );
            let got = run(&synced_core(f, w(mv, "ref_cap")), p, &b);
            if let Some(d) = first_diff(&base, &got, &b) {
                panic!("moved={mv}: a ref-cap hold changed {p}'s answer:\n{d}");
            }
        }
    }
}

/// Second leak review, HIGH: a Gerrit repo whose layout is not known yet
/// is read by nobody, but a principal holding a grant fact on it sees
/// "repos pending a permission sync" (perm_stale). No D37 state of that
/// repo (host-disabled, no clone URL, quarantined, a held or moved
/// default, everything excluded, a ref past the bound) may change any
/// answer for anyone: before the fix, host-disabled dropped the hint.
#[test]
fn an_unknown_layout_repo_changes_nothing_whatever_its_state() {
    let f = fixture();
    let fork = &f.keys["fixtures/alpha-fork"];
    let refs = refs_of(f, "fixtures/alpha-fork");
    let w = |state: &str| {
        let m = world(f, Variant::Base);
        m.link("dave", &hid("ge"), "202");
        m.user_snapshot(&hid("ge"), "202", t0(), true, &[class(fork, "c9")]);
        m.classes(fork, None, &[]);
        match state {
            "disabled" => m.host_off(fork, Some(HostOff::Disabled)),
            "no_clone_url" => m.host_off(fork, Some(HostOff::NoCloneUrl)),
            "quarantined" => m.set_repo_state(fork, RepoState::Quarantined),
            "quarantined_first" => quarantine_first(&m, fork),
            "excluded" => exclude_all(&m, fork),
            "no_default" => m.repo_meta(fork, "fixtures/alpha-fork", None),
            "default_moved" => m.repo_meta(fork, "fixtures/alpha-fork", Some(&refs[1].0)),
            "default_held" => m.repo_meta(fork, "fixtures/alpha-fork", Some("refs/heads/gone")),
            "past_bound" => m.tip_observed(fork, &refs[0].0, Some(&"e".repeat(40)), ago(400)),
            "pending" => m.tip_observed(fork, "refs/heads/new", Some(&"c".repeat(40)), ago(60)),
            "overdue" => m.poll(fork, ago(90_000), polled(ago(80_000), 3)),
            "sync_error" => m.sync_error(fork, Some(ago(90)), &[&refs[0].0]),
            _ => {}
        }
        m
    };
    let b = battery(f);
    let who = [TARGET, "carol", "dave", "bob"];
    let base: Vec<Vec<Value>> = who
        .iter()
        .map(|p| run(&synced_core(f, w("")), p, &b))
        .collect();
    // The hint the review traced is there to lose.
    let d = &call(
        &synced_core(f, w("")),
        "dave",
        "search_code",
        &json!({"query": "func"}),
    )["ok"];
    assert!(
        d["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("pending a permission sync")
            || d.to_string().contains("pending a permission sync"),
        "{d}"
    );
    for state in [
        "disabled",
        "no_clone_url",
        "quarantined",
        "quarantined_first",
        "excluded",
        "no_default",
        "default_moved",
        "default_held",
        "past_bound",
        "pending",
        "overdue",
        "sync_error",
    ] {
        for (p, base) in who.iter().zip(&base) {
            let got = run(&synced_core(f, w(state)), p, &b);
            if let Some(d) = first_diff(base, &got, &b) {
                panic!("{state} changed {p}'s answers:\n{d}");
            }
        }
    }
}

/// A quarantine supplies the generic D79 signal to an authorized class
/// reader. A held default supplies no class-level hold detail. Neither
/// state may remove an already-visible pending ref from that reader.
#[test]
fn an_undisclosed_hold_never_hides_a_class_readers_pending_ref() {
    let f = fixture();
    let fork = &f.keys["fixtures/alpha-fork"];
    let refs = refs_of(f, "fixtures/alpha-fork");
    let w = |state: &str| {
        let m = world(f, Variant::Base);
        let mut assign: Vec<(String, String)> = refs
            .iter()
            .enumerate()
            .map(|(i, (n, _))| (n.clone(), if i == 0 { "c1" } else { "c2" }.to_string()))
            .collect();
        assign.push(("refs/heads/new-c1".into(), "c1".into()));
        let pairs: Vec<(&str, &str)> = assign
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        m.classes(fork, Some(AclMode::Classes), &pairs);
        m.tip_observed(fork, "refs/heads/new-c1", Some(&"c".repeat(40)), ago(60));
        match state {
            "ref_cap" => m.sync_hold(fork, Some((SYNC_HOLD_REF_CAP, ago(100)))),
            "quarantined" => m.set_repo_state(fork, RepoState::Quarantined),
            "default_held" => m.repo_meta(fork, "fixtures/alpha-fork", Some("refs/heads/gone")),
            _ => {}
        }
        m
    };
    let v = &call(
        &synced_core(f, w("")),
        TARGET,
        "search_code",
        &json!({"query": "func"}),
    )["ok"];
    assert_eq!(v["index_lag_s"], 60, "control: {v}");
    let b = battery(f);
    for p in [TARGET, "carol"] {
        for (state, control) in [("quarantined", "ref_cap"), ("default_held", "")] {
            let base = run(&synced_core(f, w(control)), p, &b);
            let got = run(&synced_core(f, w(state)), p, &b);
            if let Some(d) = first_diff(&base, &got, &b) {
                panic!("{state} changed {p}'s answers:\n{d}");
            }
        }
    }
}

/// Second leak review, MEDIUM 1: `HEAD` of a moved default resolves to
/// the store's new default; when that ref is served but trails the store
/// past the bound, every tool reading it through `HEAD` (or no `ref`) is
/// short with `ref_stale` on that ref. Before the fix the moved-head path
/// returned before recording the ref, so each answered complete.
#[test]
fn head_of_a_moved_default_past_the_bound_is_ref_stale() {
    let f = fixture();
    let alpha = &f.keys["fixtures/alpha"];
    let names: Vec<String> = refs_of(f, "fixtures/alpha")
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let moved = names
        .iter()
        .find(|n| n.starts_with("refs/heads/") && *n != "refs/heads/main")
        .unwrap()
        .clone();
    let store = world(f, Variant::TargetGranted);
    store.repo_meta(alpha, "fixtures/alpha", Some(&moved));
    store.tip_observed(alpha, &moved, Some(&"e".repeat(40)), ago(400));
    let core = synced_core(f, store);
    let tree = call(
        &core,
        TARGET,
        "list_tree",
        &json!({"repo": "fixtures/alpha", "depth": 1}),
    );
    let path = tree["ok"]["results"]["entries"]
        .as_array()
        .and_then(|e| e.iter().find(|x| x["kind"] == "file"))
        .and_then(|x| x["path"].as_str())
        .unwrap_or_else(|| panic!("no file: {tree}"))
        .to_string();
    let short = |what: &str, v: &Value| {
        let v = &v["ok"];
        assert_eq!(v["complete"], false, "{what}: {v}");
        let s = skips(v, "ref_stale");
        assert_eq!(
            s.first().map(|x| x["scope"].clone()),
            Some(json!({"repo": "fixtures/alpha", "ref": moved})),
            "{what}: {v}"
        );
    };
    short("list_tree", &tree);
    for rf in [None, Some("HEAD")] {
        let mut a = json!({"repo": "fixtures/alpha", "path": path});
        if let Some(r) = rf {
            a["ref"] = json!(r);
        }
        short("read_file", &call(&core, TARGET, "read_file", &a));
    }
    short(
        "where_else",
        &call(
            &core,
            TARGET,
            "where_else",
            &json!({"target": {"file": {"repo": "fixtures/alpha", "path": path}}}),
        ),
    );
    short(
        "verify_claims",
        &call(
            &core,
            TARGET,
            "verify_claims",
            &json!({"claims": [{"repo": "fixtures/alpha", "kind": "contains", "subject": {"query": "func"}}]}),
        ),
    );
}

/// Second leak review, MEDIUM 2: the bound's age is how long the caller
/// has been entitled to content the index does not have, from the
/// store's durable record of when the tip left the served commit; never
/// from the latest push, from when a request happened to look, or from
/// process start. On an injected clock.
#[test]
fn the_bound_counts_from_when_the_tip_left_the_served_commit() {
    let f = fixture();
    let alpha = &f.keys["fixtures/alpha"];
    let main = "refs/heads/main";
    let over = |core: &Core| {
        call(
            core,
            TARGET,
            "search_code",
            &json!({"query": "func", "scope": {"repos": ["fixtures/alpha"]}, "refs": ["main"]}),
        )["ok"]
            .clone()
    };
    let push = |m: &MemPermStore, n: u64, at: UnixMillis| {
        m.tip_observed(alpha, main, Some(&format!("{n:040x}")), at)
    };
    // (a) A publish of an older commit while pushes continue: the served
    // commit left 60 s ago; pushes every 10 s since. A new served commit
    // used to start counting at the latest push (5 s): never stale.
    let m = world(f, Variant::TargetGranted);
    for (i, s) in [60, 50, 40, 30, 20, 10, 5].into_iter().enumerate() {
        push(&m, i as u64 + 1, ago(s));
    }
    let v = over(&synced_core(f, m));
    assert_eq!(v["index_lag_s"], 60, "(a): {v}");
    assert_eq!(v["complete"], false, "(a): {v}");
    assert_eq!(skips(&v, "ref_stale").len(), 1, "(a): {v}");
    // (b) Lazy builds: pushes at T-125, T-65, T-5 with no request in
    // between; the first request at T reads 125 s, not 5.
    let c = clock();
    let m = world(f, Variant::TargetGranted);
    let core = synced_core_clock(f, m.clone(), None, c.clone());
    push(&m, 1, ago(125));
    push(&m, 2, ago(65));
    push(&m, 3, ago(5));
    let v = over(&core);
    assert_eq!(v["index_lag_s"], 125, "(b): {v}");
    assert_eq!(v["complete"], false, "(b): {v}");
    // Re-push while waiting: a request under the bound, then a push and
    // 25 s more: the age grows from the first move, not from the push.
    let c = clock();
    let m = world(f, Variant::TargetGranted);
    let core = synced_core_clock(f, m.clone(), None, c.clone());
    push(&m, 1, ago(10));
    let v = over(&core);
    assert_eq!(
        (v["index_lag_s"].clone(), v["complete"].clone()),
        (json!(10), json!(true)),
        "{v}"
    );
    c.advance(Duration::from_secs(5));
    push(&m, 2, UnixMillis(ago(0).0 + 5_000));
    c.advance(Duration::from_secs(20));
    let v = over(&core);
    assert_eq!(v["index_lag_s"], 35, "re-push while waiting: {v}");
    assert_eq!(v["complete"], false, "{v}");
    // Bound 0: any trailing ref is short, even in its first second.
    let m = world(f, Variant::TargetGranted);
    push(&m, 1, ago(0));
    let v = over(&synced_core_bound(f, m, Some(0)));
    assert_eq!(v["index_lag_s"], 0, "{v}");
    assert_eq!(v["complete"], false, "bound 0: {v}");
    // Unrecorded (the served commit was never a stored tip, as on a store
    // from before the record existed): past any bound, said so.
    let m = world(f, Variant::TargetGranted);
    m.tip(alpha, main, &"9".repeat(40));
    let v = over(&synced_core(f, m));
    assert_eq!(v["complete"], false, "unrecorded: {v}");
    assert!(
        hints(&v, "ref_stale")[0]
            .1
            .contains("is not known (not recorded, or stamped ahead of this server's clock), so it counts as past the 30 s bound"),
        "{v}"
    );
    // Third leak review, LOW 1, and its follow-up LOW 2: the tip left the
    // served commit at a time stamped ahead of this clock (the sync role's
    // clock ahead). Its age is unknown, so it counts as past the bound at
    // once, with no skew allowance: 1 s and 60 s ahead (well within
    // FUTURE_SKEW) as 400 s ahead.
    for ahead in [1, 60, 400] {
        let m = world(f, Variant::TargetGranted);
        push(&m, 1, ago(-ahead));
        let v = over(&synced_core(f, m));
        assert_eq!(v["complete"], false, "{ahead} s ahead: {v}");
        assert!(
            hints(&v, "ref_stale")[0]
                .1
                .contains("stamped ahead of this server's clock"),
            "{v}"
        );
    }
    // At the clock exactly: age 0, within the bound.
    let m = world(f, Variant::TargetGranted);
    push(&m, 1, ago(0));
    let v = over(&synced_core(f, m));
    assert_eq!(v["complete"], true, "at the clock: {v}");
}

/// Third leak review, LOW 2: a served ref the store no longer holds
/// (deleted on the code host) trails the store like a moved one: within
/// the bound only `index_lag_s` moves; past it, an answer over the ref is
/// `ref_stale`, counted from the deletion (the V12 row); over SQLite the
/// same.
#[test]
fn a_served_ref_deleted_from_the_store_is_lag_under_the_bound() {
    let f = fixture();
    let alpha = &f.keys["fixtures/alpha"];
    let feat = "refs/heads/feature-x";
    let over = |core: &Core| {
        call(
            core,
            TARGET,
            "search_code",
            &json!({"query": "func", "scope": {"repos": ["fixtures/alpha"]}, "refs": [feat]}),
        )["ok"]
            .clone()
    };
    let deleted = |s: i64| {
        let m = world(f, Variant::TargetGranted);
        m.tip_observed(alpha, feat, None, ago(s));
        m
    };
    let base = over(&synced_core(f, world(f, Variant::TargetGranted)));
    assert_eq!(
        (base["index_lag_s"].clone(), base["complete"].clone()),
        (json!(0), json!(true)),
        "{base}"
    );
    let v = over(&synced_core(f, deleted(10)));
    assert_eq!(
        (v["index_lag_s"].clone(), v["complete"].clone()),
        (json!(10), json!(true)),
        "within the bound: {v}"
    );
    for core in [synced_core(f, deleted(400)), sqlite_core(f, deleted(400))] {
        let v = over(&core);
        assert_eq!(v["index_lag_s"], 400, "{v}");
        assert_eq!(v["complete"], false, "{v}");
        assert_eq!(
            hints(&v, "ref_stale"),
            [(
                &json!({"repo": "fixtures/alpha", "ref": feat}),
                "served behind what lanternfish fetched (a newer commit, or the ref's deletion): \
                 that was fetched 400 s ago, past the 30 s bound; retry later"
            )],
            "{v}"
        );
    }
}

/// behind-day follow-up (R64 review residual 1): a served ref deleted
/// from the store with no record of when it left its commit is already
/// `ref_stale` past any bound; it adds no lag. It used to add the time
/// since the repo's last successful poll, which every poll resets, hidden-
/// driven ones included (the cadence is adaptive over all refs), so a
/// reader's `index_lag_s` timed polls paced by refs it cannot see. Two
/// worlds that differ only by when the last poll ran answer identically.
#[test]
fn an_unrecorded_deletion_adds_no_lag_that_moves_with_polls() {
    let f = fixture();
    let b = battery(f);
    let alpha = &f.keys["fixtures/alpha"];
    let feat = "refs/heads/feature-x";
    let w = |last_poll: UnixMillis| {
        let m = world(f, Variant::TargetGranted);
        m.poll(alpha, ago(86_400), polled(last_poll, 0));
        m.forget_tip(alpha, feat);
        m
    };
    let over = |core: &Core| {
        call(
            core,
            TARGET,
            "search_code",
            &json!({"query": "func", "scope": {"repos": ["fixtures/alpha"]}, "refs": [feat]}),
        )["ok"]
            .clone()
    };
    for core in [synced_core(f, w(ago(500))), sqlite_core(f, w(ago(500)))] {
        let v = over(&core);
        assert_eq!(v["complete"], false, "{v}");
        assert_eq!(skips(&v, "ref_stale").len(), 1, "control: {v}");
        assert_eq!(v["index_lag_s"], 0, "{v}");
    }
    // Cursor tokens are random per call (`lease::random_token`).
    let uncursored = |mut seq: Vec<Value>| {
        for v in &mut seq {
            if let Some(c) = v["ok"]
                .get("cursor")
                .and_then(Value::as_str)
                .map(String::from)
            {
                v["ok"]["cursor"] = json!("C");
                let text = v["text"].as_str().unwrap().replace(&c, "C");
                v["text"] = json!(text);
            }
        }
        seq
    };
    let quiet = uncursored(run(&synced_core(f, w(ago(500))), TARGET, &b));
    let busy = uncursored(run(&synced_core(f, w(ago(5))), TARGET, &b));
    if let Some(d) = first_diff(&quiet, &busy, &b) {
        panic!("a poll moved the answer:\n{d}");
    }
}

/// F1 (perm-freshness): a public repo's `Anonymous` grant is evidence of
/// its visibility only as of the repo snapshot that read it. Past
/// `max_staleness` it is refused like any other grant (a public-to-private
/// flip that sync could not observe must not keep the content readable),
/// on every surface: the MCP and nav tools of the battery, `/api/search`
/// and the web UI's search page. Every caller that could read it is told
/// with the host-level `perm_stale` disclosure (`complete: false`); a
/// caller that could never read it sees byte-identical responses whether
/// the gate is open or closed.
#[test]
fn a_stale_public_grant_is_refused_on_every_surface() {
    let f = fixture();
    let b = battery(f);
    let alpha = &f.keys["fixtures/alpha"];
    // alpha is public, read by a repo snapshot `age` seconds old (bob's
    // account grant ages with it).
    let public_world = |age: i64| {
        let m = world(f, Variant::Base);
        m.repo(alpha, RepoVis::Public);
        m.repo_snapshot(
            alpha,
            ago(age),
            &[
                (Subject::Anonymous, unit(alpha)),
                (acct("101"), unit(alpha)),
            ],
        );
        m
    };
    let alpha_only: Vec<String> = refs_of(f, "fixtures/alpha")
        .into_iter()
        .map(|(_, c)| c)
        .filter(|c| {
            !f.manifest
                .repos
                .iter()
                .filter(|r| r.repo_id != "fixtures/alpha")
                .any(|r| r.refs.iter().any(|x| &x.commit == c))
        })
        .collect();
    assert!(!alpha_only.is_empty());
    let shows_alpha = |seq: &[Value]| {
        let all = serde_json::to_string(seq).unwrap();
        alpha_only.iter().any(|c| all.contains(c.as_str()))
    };
    // "anon" is linked nowhere: a reader of public repos only under
    // `public_visible_to_all`.
    for who in [TARGET, "anon"] {
        // Fresh: the suite can see alpha.
        let fresh = run(&synced_core(f, public_world(60)), who, &b);
        assert!(
            shows_alpha(&fresh),
            "{who}: a fresh public grant serves alpha"
        );
        // One second past max_staleness: refused everywhere.
        let core = synced_core(f, public_world(86_401));
        let stale = run(&core, who, &b);
        assert!(
            !shows_alpha(&stale),
            "{who}: a public grant past max_staleness still serves alpha"
        );
        // Named alpha answers like a name that does not exist.
        for (tool, args) in [
            ("list_refs", json!({"repo": "fixtures/alpha"})),
            ("list_tree", json!({"repo": "fixtures/alpha"})),
            (
                "read_file",
                json!({"repo": "fixtures/alpha", "path": "README.md"}),
            ),
        ] {
            let got = call(&core, who, tool, &args);
            let mut nope_args = args.clone();
            nope_args["repo"] = json!("fixtures/nope");
            let nope = call(&core, who, tool, &nope_args);
            assert_eq!(
                got.to_string().replace("fixtures/alpha", "X"),
                nope.to_string().replace("fixtures/nope", "X"),
                "{who} {tool}"
            );
        }
        // The disclosure: host-level, names no repo, makes it incomplete.
        let s = &call(&core, who, "search_code", &json!({"query": "func"}))["ok"];
        assert_eq!(s["complete"], false, "{who}: {s}");
        let hints: Vec<&str> = skips(s, "perm_stale")
            .iter()
            .map(|d| d["suggested"]["hint"].as_str().unwrap())
            .collect();
        assert_eq!(hints.len(), 1, "{who}: {s}");
        assert!(
            hints[0].contains("host ga: permissions older than 86400s"),
            "{who}: {hints:?}"
        );
        assert!(!hints[0].contains("alpha"), "{hints:?}");
        // /api/search: the 422, never a short 200.
        let r = lanternfish_server::zoekt_api::api_search(
            &core,
            &Principal::user(who),
            br#"{"Q": "func"}"#,
            CancelToken::new(),
        );
        let body = String::from_utf8_lossy(&r.body).to_string();
        assert_eq!(r.status, 422, "{who}: {body}");
        assert!(body.contains("perm_stale"), "{body}");
        assert!(!alpha_only.iter().any(|c| body.contains(c.as_str())));
        // The web UI's search page renders the same tool answer.
        let html = ui_search(&core, who);
        assert!(!names_alpha(&html), "{who}: the UI lists alpha");
        assert!(
            html.contains("permissions stale"),
            "{who}: the UI discloses"
        );
        assert!(names_alpha(&ui_search(
            &synced_core(f, public_world(60)),
            who
        )));
    }
    // A caller that can never read alpha (linked nowhere, and public
    // repos are for linked principals only): the gate changes nothing.
    let open = run(&synced_core_with(f, public_world(60), false), "anon", &b);
    let closed = run(
        &synced_core_with(f, public_world(86_401), false),
        "anon",
        &b,
    );
    if let Some(d) = first_diff(&open, &closed, &b) {
        panic!("the closed gate reached a caller who could not read alpha:\n{d}");
    }
    assert!(!shows_alpha(&open));
}

/// The web UI's search page for `func` over every ref, as `who`.
fn ui_search(core: &Core, who: &str) -> String {
    use lanternfish_server::web;
    let pairs = web::url::decode_query("q=func&refs=refs%2F**").unwrap();
    let p = web::url::SearchParams::from_pairs(&pairs);
    let args = web::search::search_args(&p).unwrap();
    let o = tools::call(
        core,
        &Principal::user(who),
        "search_code",
        &args,
        CancelToken::new(),
    )
    .unwrap();
    web::search::render(
        &p,
        web::search::Outcome::Ok(&o.structured),
        &web::asset_paths(),
        None,
        core.rank_config().enabled && core.backend_name().is_none(),
    )
    .1
}

/// The page names `fixtures/alpha` (not `fixtures/alpha-fork`).
fn names_alpha(html: &str) -> bool {
    html.replace("fixtures/alpha-fork", "")
        .contains("fixtures/alpha")
}

/// F5 (perm-freshness): IdP link ordering survives a restart. A newer
/// token dropped the target's link claim; after a restart (empty
/// in-memory gate and writer state, same store) an older, still-valid
/// token that asserted the link arrives first. It must not restore the
/// link: on every surface the target's answers are byte-identical to the
/// ones it got right after the removal, and another principal's answers
/// do not change. Real path: the link writer's `apply` into a SQLite
/// store, read back through `StorePermSource` with the request gate.
#[test]
fn an_older_token_cannot_restore_a_link_after_a_restart() {
    use lanternfish_daemon::oidc::links::{AssertedLinks, LinkCounters, LinkMsg, apply};
    use lanternfish_daemon::perms::StorePermSource;
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
    use lanternfish_scm::model::{
        Grant, Granularity, IdentityId, PermSnapshot, PrincipalId, RepoMeta, SnapshotScope,
    };
    use lanternfish_scm::store::{HostRecord, Store};

    const WHO: &str = "oidc:target";
    let f = fixture();
    let b = battery(f);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let mut st = Store::open(&path).unwrap();
    st.upsert_host(
        &HostRecord {
            id: hid("ga"),
            base_url: "https://ga.example.test".into(),
            caps: HostCaps::defaults(HostKind::Gitea),
            guard_mode: GuardMode::FailClosed,
        },
        ago(10),
    )
    .unwrap();
    let ok = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            ..Default::default()
        },
    );
    for (repo, acc) in [("fixtures/alpha", "100"), ("fixtures/vendorer", "101")] {
        let k = &f.keys[repo];
        st.upsert_repo(
            &RepoMeta {
                key: k.clone(),
                repo_id: repo.into(),
                clone_url: "https://ga.example.test/r.git".into(),
                default_branch: Some("refs/heads/main".into()),
                visibility: RepoVis::Private,
                archived: false,
                disabled: false,
                fork_of: None,
                repository_access_private: false,
                guest_audience: Default::default(),
                etag: None,
                updated_at: None,
            },
            ago(10),
        )
        .unwrap();
        st.commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::Repo { repo: k.clone() },
                as_of: ago(5),
                granularity: Granularity::Repo,
                grants: vec![Grant {
                    subject: acct(acc),
                    unit: unit(k),
                    level: None,
                    evidence_as_of: None,
                }],
                visibility: None,
                complete: true,
                lossy: vec![],
                identity: IdentityId("sync".into()),
            },
            &ok,
            None,
            ago(5),
        )
        .unwrap();
    }
    let sw = st.begin_sweep(&hid("ga"), "sync", "repo", ago(5)).unwrap();
    st.finish_sweep(sw, 2, ago(4)).unwrap();
    // bob holds vendorer through an operator link (the differential).
    st.reconcile_operator_links(
        &[lanternfish_scm::store::OperatorLink {
            principal: PrincipalId("bob".into()),
            host: hid("ga"),
            account: "101".into(),
        }],
        ago(4),
    )
    .unwrap();

    let gate = || {
        let mut h = BTreeMap::new();
        h.insert(hid("ga"), ("gitea_id".to_string(), HostKind::Gitea));
        Arc::new(AssertedLinks::new(h, 1000))
    };
    let core_with = |g: Arc<AssertedLinks>| {
        let c = clock();
        let vis = SyncedVisibility::new(
            Arc::new(StorePermSource::open(&path).unwrap()),
            c.clone(),
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: true,
                cache_ttl: Duration::from_secs(30),
                mirrors_root: f.root.clone(),
            },
        )
        .with_idp_gate(g);
        Core::with_config(
            Arc::new(StaticSource::new(f.snap.clone())),
            Arc::new(vis),
            c,
            nav_config(),
        )
    };
    let t0s = T0 as f64;
    // A token: (iat, the account its claim names). Valid for an hour.
    let token = |g: &AssertedLinks, st: &mut Store, iat: f64, acc: Option<&str>, at: i64| {
        let mut m = BTreeMap::new();
        m.insert(hid("ga"), acc.map(str::to_string));
        g.record(WHO, &m, iat, t0s + 3600.0, t0s);
        apply(
            st,
            &LinkMsg {
                principal: PrincipalId(WHO.into()),
                host: hid("ga"),
                account: acc.map(str::to_string),
                issued: iat,
                exp: t0s + 3600.0,
            },
            Duration::from_secs(86_400),
            ago(at),
            &LinkCounters::default(),
        )
        .unwrap()
    };
    // Old token (iat T0-200) links account 100: alpha is readable.
    let g1 = gate();
    let core = core_with(g1.clone());
    token(&g1, &mut st, t0s - 200.0, Some("100"), 3);
    let linked = run(&core, WHO, &b);
    let has_alpha = |seq: &[Value]| {
        refs_of(f, "fixtures/alpha").iter().any(|(_, c)| {
            !f.manifest
                .repos
                .iter()
                .filter(|r| r.repo_id != "fixtures/alpha")
                .any(|r| r.refs.iter().any(|x| &x.commit == c))
                && serde_json::to_string(seq).unwrap().contains(c.as_str())
        })
    };
    assert!(has_alpha(&linked), "the link grants alpha");
    // A newer token (iat T0-100) no longer carries the claim: unlinked.
    token(&g1, &mut st, t0s - 100.0, None, 2);
    let removed = run(&core, WHO, &b);
    assert!(!has_alpha(&removed));
    let bob_before = run(&core, "bob", &b);
    let api = |core: &Core| {
        let r = lanternfish_server::zoekt_api::api_search(
            core,
            &Principal::user(WHO),
            br#"{"Q": "func"}"#,
            CancelToken::new(),
        );
        (r.status, String::from_utf8_lossy(&r.body).to_string())
    };
    let api_removed = api(&core);
    let ui_removed = ui_search(&core, WHO);

    // Restart: empty gate, same store. The old token is seen first.
    // Its claim names an account, and the host's condition reads "linking"
    // for a short window whatever the store decides (the words never tell
    // a refused link from an accepted one); apart from those words, every
    // answer is byte-identical to the unlinked one.
    let words = |s: &str| {
        s.replace(
            "linking to an account on this host; retry later",
            "not linked to an account on this host",
        )
        .replace(
            "linking to an account on this host",
            "not linked to an account on this host",
        )
    };
    let g2 = gate();
    let core = core_with(g2.clone());
    let out = token(&g2, &mut st, t0s - 200.0, Some("100"), 1);
    let replayed: Vec<Value> = run(&core, WHO, &b)
        .iter()
        .map(|v| serde_json::from_str(&words(&v.to_string())).unwrap())
        .collect();
    if let Some(d) = first_diff(&removed, &replayed, &b) {
        panic!("an older token restored the link after a restart ({out:?}):\n{d}");
    }
    let (st_api, body_api) = api(&core);
    assert_eq!((st_api, words(&body_api)), api_removed, "/api/search");
    let ui = ui_search(&core, WHO);
    assert!(!names_alpha(&ui), "the UI lists alpha");
    assert_eq!(words(&ui), ui_removed, "the UI search page");
    if let Some(d) = first_diff(&bob_before, &run(&core, "bob", &b), &b) {
        panic!("bob's answers changed:\n{d}");
    }
    // A token newer than the removal links again (no lock-out).
    token(&g2, &mut st, t0s - 50.0, Some("100"), 0);
    assert!(has_alpha(&run(&core, WHO, &b)));
}

/// F4 (perm-freshness): a repo snapshot read in the millisecond of a
/// visibility narrowing (public to private) grants nothing. Its answers on
/// every surface are byte-identical to the ones with no snapshot committed;
/// another principal's answers do not change. One millisecond later the
/// grant applies (nothing is withheld for good). Real path: SQLite store,
/// `StorePermSource`, the synced view.
#[test]
fn a_snapshot_tied_with_a_reset_grants_nothing() {
    use lanternfish_daemon::perms::StorePermSource;
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
    use lanternfish_scm::model::{
        Grant, Granularity, IdentityId, PermSnapshot, PrincipalId, RepoMeta, SnapshotScope,
    };
    use lanternfish_scm::store::{HostRecord, OperatorLink, Store};

    let f = fixture();
    let b = battery(f);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let mut st = Store::open(&path).unwrap();
    st.upsert_host(
        &HostRecord {
            id: hid("ga"),
            base_url: "https://ga.example.test".into(),
            caps: HostCaps::defaults(HostKind::Gitea),
            guard_mode: GuardMode::FailClosed,
        },
        ago(60),
    )
    .unwrap();
    let ok = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            ..Default::default()
        },
    );
    let meta = |repo: &str, vis: RepoVis| RepoMeta {
        key: f.keys[repo].clone(),
        repo_id: repo.into(),
        clone_url: "https://ga.example.test/r.git".into(),
        default_branch: Some("refs/heads/main".into()),
        visibility: vis,
        archived: false,
        disabled: false,
        fork_of: None,
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    };
    let snap = |repo: &str, acc: &str, as_of: UnixMillis| PermSnapshot {
        scope: SnapshotScope::Repo {
            repo: f.keys[repo].clone(),
        },
        as_of,
        granularity: Granularity::Repo,
        grants: vec![Grant {
            subject: acct(acc),
            unit: unit(&f.keys[repo]),
            level: None,
            evidence_as_of: None,
        }],
        visibility: None,
        complete: true,
        lossy: vec![],
        identity: IdentityId("sync".into()),
    };
    // bob reads vendorer (the differential); the target is account 100.
    st.upsert_repo(&meta("fixtures/vendorer", RepoVis::Private), ago(50))
        .unwrap();
    st.commit_perm_snapshot(
        &snap("fixtures/vendorer", "101", ago(40)),
        &ok,
        None,
        ago(40),
    )
    .unwrap();
    st.reconcile_operator_links(
        &[
            OperatorLink {
                principal: PrincipalId(TARGET.into()),
                host: hid("ga"),
                account: "100".into(),
            },
            OperatorLink {
                principal: PrincipalId("bob".into()),
                host: hid("ga"),
                account: "101".into(),
            },
        ],
        ago(40),
    )
    .unwrap();
    let sw = st.begin_sweep(&hid("ga"), "sync", "repo", ago(40)).unwrap();
    st.finish_sweep(sw, 2, ago(39)).unwrap();
    // alpha was public; the listing at T narrows it to private: reset at T.
    let t = ago(10);
    st.upsert_repo(&meta("fixtures/alpha", RepoVis::Public), ago(30))
        .unwrap();
    st.upsert_repo(&meta("fixtures/alpha", RepoVis::Private), t)
        .unwrap();

    let core = {
        let c = clock();
        let vis = SyncedVisibility::new(
            Arc::new(StorePermSource::open(&path).unwrap()),
            c.clone(),
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: true,
                cache_ttl: Duration::from_secs(30),
                mirrors_root: f.root.clone(),
            },
        );
        Core::with_config(
            Arc::new(StaticSource::new(f.snap.clone())),
            Arc::new(vis),
            c,
            nav_config(),
        )
    };
    let api = |core: &Core| {
        let r = lanternfish_server::zoekt_api::api_search(
            core,
            &Principal::user(TARGET),
            br#"{"Q": "func"}"#,
            CancelToken::new(),
        );
        (r.status, String::from_utf8_lossy(&r.body).to_string())
    };
    let none = run(&core, TARGET, &b);
    let api_none = api(&core);
    let ui_none = ui_search(&core, TARGET);
    let bob_before = run(&core, "bob", &b);
    assert!(!names_alpha(&ui_none));

    // A snapshot from the reset's own millisecond, granting the target.
    let out = st
        .commit_perm_snapshot(&snap("fixtures/alpha", "100", t), &ok, None, t)
        .unwrap();
    let tied = run(&core, TARGET, &b);
    if let Some(d) = first_diff(&none, &tied, &b) {
        panic!("a snapshot tied with the reset granted alpha ({out:?}):\n{d}");
    }
    assert_eq!(api(&core), api_none, "/api/search");
    assert_eq!(ui_search(&core, TARGET), ui_none, "the UI search page");
    if let Some(d) = first_diff(&bob_before, &run(&core, "bob", &b), &b) {
        panic!("bob's answers changed:\n{d}");
    }
    // One millisecond later: the read is after the narrowing; it applies.
    let later = UnixMillis(t.0 + 1);
    st.commit_perm_snapshot(&snap("fixtures/alpha", "100", later), &ok, None, later)
        .unwrap();
    assert!(
        names_alpha(&ui_search(&core, TARGET)),
        "never withheld for good"
    );
}

/// Review L1 (perm-freshness): a wall clock stepped back cannot make old
/// evidence look young again. Sync died at T0 (evidence at T0); the serve
/// process saw T0 + 25 h (stale: refused) and recorded it as the store's
/// clock high-water mark; its clock then steps back 2 h. Answers stay
/// byte-identical to the refused ones, on every surface.
#[test]
fn a_clock_stepped_back_does_not_revive_stale_evidence() {
    use lanternfish_daemon::perms::StorePermSource;
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
    use lanternfish_scm::model::{
        Grant, Granularity, IdentityId, PermSnapshot, PrincipalId, RepoMeta, SnapshotScope,
    };
    use lanternfish_scm::store::{HostRecord, OperatorLink, Store};

    let f = fixture();
    let b = battery(f);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let mut st = Store::open(&path).unwrap();
    let t0 = ago(0);
    st.upsert_host(
        &HostRecord {
            id: hid("ga"),
            base_url: "https://ga.example.test".into(),
            caps: HostCaps::defaults(HostKind::Gitea),
            guard_mode: GuardMode::FailClosed,
        },
        t0,
    )
    .unwrap();
    let ok = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            ..Default::default()
        },
    );
    let k = f.keys["fixtures/alpha"].clone();
    st.upsert_repo(
        &RepoMeta {
            key: k.clone(),
            repo_id: "fixtures/alpha".into(),
            clone_url: "https://ga.example.test/r.git".into(),
            default_branch: Some("refs/heads/main".into()),
            visibility: RepoVis::Private,
            archived: false,
            disabled: false,
            fork_of: None,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        },
        t0,
    )
    .unwrap();
    let sw = st.begin_sweep(&hid("ga"), "sync", "repo", t0).unwrap();
    st.commit_perm_snapshot(
        &PermSnapshot {
            scope: SnapshotScope::Repo { repo: k.clone() },
            as_of: t0,
            granularity: Granularity::Repo,
            grants: vec![Grant {
                subject: acct("100"),
                unit: unit(&k),
                level: None,
                evidence_as_of: None,
            }],
            visibility: None,
            complete: true,
            lossy: vec![],
            identity: IdentityId("sync".into()),
        },
        &ok,
        Some(sw),
        t0,
    )
    .unwrap();
    st.finish_sweep(sw, 1, t0).unwrap();
    st.reconcile_operator_links(
        &[OperatorLink {
            principal: PrincipalId(TARGET.into()),
            host: hid("ga"),
            account: "100".into(),
        }],
        t0,
    )
    .unwrap();
    let core_at = |secs_after_t0: u64| {
        let c = Arc::new(ManualClock::new(
            SystemTime::UNIX_EPOCH + Duration::from_secs(T0 + secs_after_t0),
        ));
        let vis = SyncedVisibility::new(
            Arc::new(StorePermSource::open(&path).unwrap()),
            c.clone(),
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: true,
                cache_ttl: Duration::from_secs(30),
                mirrors_root: f.root.clone(),
            },
        );
        Core::with_config(
            Arc::new(StaticSource::new(f.snap.clone())),
            Arc::new(vis),
            c,
            nav_config(),
        )
    };
    // Fresh: the target reads alpha.
    assert!(names_alpha(&ui_search(&core_at(60), TARGET)));
    // T0 + 25 h: stale, refused. The process records what it observed.
    let late = core_at(25 * 3600);
    let refused = run(&late, TARGET, &b);
    let ui_refused = ui_search(&late, TARGET);
    assert!(!names_alpha(&ui_refused));
    st.raise_clock_high_water(UnixMillis(((T0 + 25 * 3600) * 1000) as i64))
        .unwrap();
    // The clock steps back 2 h: evidence would look 23 h old.
    let back = core_at(23 * 3600);
    assert!(
        !names_alpha(&ui_search(&back, TARGET)),
        "a clock step back revived stale evidence"
    );
    if let Some(d) = first_diff(&refused, &run(&back, TARGET, &b), &b) {
        panic!("a clock step back changed the refused answers:\n{d}");
    }
}

/// Review (F4 follow-up): the user-scope and suspension tie sites through
/// the leak suite. (a) A user snapshot read in the millisecond of alpha's
/// narrowing grants nothing on alpha; (b) a good user snapshot from the
/// millisecond of a suspension's deny evidence does not lift it. Answers
/// stay byte-identical on every surface; bob's do not change; one
/// millisecond later each applies.
#[test]
fn user_scope_and_suspension_ties_grant_nothing() {
    use lanternfish_daemon::perms::StorePermSource;
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
    use lanternfish_scm::model::{
        Grant, Granularity, HostAccount, IdentityId, PermSnapshot, PrincipalId, RepoMeta,
        SnapshotScope,
    };
    use lanternfish_scm::store::{HostRecord, OperatorLink, Store};

    let f = fixture();
    let b = battery(f);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let mut st = Store::open(&path).unwrap();
    st.upsert_host(
        &HostRecord {
            id: hid("ga"),
            base_url: "https://ga.example.test".into(),
            caps: HostCaps::defaults(HostKind::Gitea),
            guard_mode: GuardMode::FailClosed,
        },
        ago(60),
    )
    .unwrap();
    let ok = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            ..Default::default()
        },
    );
    let meta = |repo: &str, vis: RepoVis| RepoMeta {
        key: f.keys[repo].clone(),
        repo_id: repo.into(),
        clone_url: "https://ga.example.test/r.git".into(),
        default_branch: Some("refs/heads/main".into()),
        visibility: vis,
        archived: false,
        disabled: false,
        fork_of: None,
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    };
    let owner = SnapshotScope::User {
        account: HostAccount {
            host: hid("ga"),
            account: "100".into(),
        },
    };
    let snap = |scope: SnapshotScope, repos: &[&str], as_of: UnixMillis| PermSnapshot {
        scope,
        as_of,
        granularity: Granularity::Repo,
        grants: repos
            .iter()
            .map(|r| Grant {
                subject: acct("100"),
                unit: unit(&f.keys[*r]),
                level: None,
                evidence_as_of: None,
            })
            .collect(),
        visibility: None,
        complete: true,
        lossy: vec![],
        identity: IdentityId("sync".into()),
    };
    st.upsert_repo(&meta("fixtures/vendorer", RepoVis::Private), ago(50))
        .unwrap();
    st.commit_perm_snapshot(
        &snap(
            SnapshotScope::Repo {
                repo: f.keys["fixtures/vendorer"].clone(),
            },
            &["fixtures/vendorer"],
            ago(40),
        ),
        &ok,
        None,
        ago(40),
    )
    .unwrap();
    st.reconcile_operator_links(
        &[OperatorLink {
            principal: PrincipalId(TARGET.into()),
            host: hid("ga"),
            account: "100".into(),
        }],
        ago(40),
    )
    .unwrap();
    let sw = st.begin_sweep(&hid("ga"), "sync", "repo", ago(40)).unwrap();
    st.finish_sweep(sw, 2, ago(39)).unwrap();
    st.commit_perm_snapshot(&snap(owner.clone(), &[], ago(39)), &ok, None, ago(39))
        .unwrap();
    st.upsert_repo(&meta("fixtures/alpha", RepoVis::Public), ago(30))
        .unwrap();

    let core = {
        let c = clock();
        let vis = SyncedVisibility::new(
            Arc::new(StorePermSource::open(&path).unwrap()),
            c.clone(),
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: true,
                cache_ttl: Duration::from_secs(30),
                mirrors_root: f.root.clone(),
            },
        );
        Core::with_config(
            Arc::new(StaticSource::new(f.snap.clone())),
            Arc::new(vis),
            c,
            nav_config(),
        )
    };
    let api = |core: &Core| {
        let r = lanternfish_server::zoekt_api::api_search(
            core,
            &Principal::user(TARGET),
            br#"{"Q": "func"}"#,
            CancelToken::new(),
        );
        (r.status, String::from_utf8_lossy(&r.body).to_string())
    };
    // Commits only `repo` has: content that appears nowhere else.
    let unique = |repo: &str| -> Vec<String> {
        refs_of(f, repo)
            .into_iter()
            .map(|(_, c)| c)
            .filter(|c| {
                !f.manifest
                    .repos
                    .iter()
                    .filter(|r| r.repo_id != repo)
                    .any(|r| r.refs.iter().any(|x| &x.commit == c))
            })
            .collect()
    };
    // The target is refused `repo` on every surface (its own disclosure of
    // an incomplete sync may change); bob's answers are byte-identical.
    let same =
        |before: &(Vec<Value>, (u16, String), String, Vec<Value>), repo: &str, what: &str| {
            let seq = serde_json::to_string(&run(&core, TARGET, &b)).unwrap();
            let (_, body) = api(&core);
            let ui = ui_search(&core, TARGET);
            for c in unique(repo) {
                assert!(!seq.contains(&c), "{what}: the target's tools serve {repo}");
                assert!(!body.contains(&c), "{what}: /api/search serves {repo}");
            }
            assert!(
                !ui.replace(&format!("{repo}-fork"), "").contains(repo),
                "{what}: the UI lists {repo}"
            );
            if let Some(d) = first_diff(&before.3, &run(&core, "bob", &b), &b) {
                panic!("{what}: bob's answers changed:\n{d}");
            }
        };
    let state = || {
        (
            run(&core, TARGET, &b),
            api(&core),
            ui_search(&core, TARGET),
            run(&core, "bob", &b),
        )
    };

    // (a) alpha narrowed to private at T; its repo-scope evidence after
    // the reset (T + 1 ms, nobody by repo), then a user snapshot from T.
    let t = ago(20);
    st.upsert_repo(&meta("fixtures/alpha", RepoVis::Private), t)
        .unwrap();
    st.commit_perm_snapshot(
        &snap(
            SnapshotScope::Repo {
                repo: f.keys["fixtures/alpha"].clone(),
            },
            &[],
            UnixMillis(t.0 + 1),
        ),
        &ok,
        None,
        UnixMillis(t.0 + 1),
    )
    .unwrap();
    let before = state();
    assert!(!names_alpha(&before.2));
    st.commit_perm_snapshot(&snap(owner.clone(), &["fixtures/alpha"], t), &ok, None, t)
        .unwrap();
    same(
        &before,
        "fixtures/alpha",
        "a user snapshot tied with the reset",
    );
    let later = UnixMillis(t.0 + 2);
    st.commit_perm_snapshot(
        &snap(owner.clone(), &["fixtures/alpha"], later),
        &ok,
        None,
        later,
    )
    .unwrap();
    assert!(
        names_alpha(&ui_search(&core, TARGET)),
        "(a) never withheld for good"
    );

    // (b) vendorer's grant suspended on deny evidence at D.
    let d = ago(10);
    assert!(
        st.suspend_grant(
            &owner,
            &f.keys["fixtures/vendorer"],
            &acct("100"),
            "user_listing",
            d,
            d
        )
        .unwrap()
    );
    let suspended = state();
    assert!(
        !unique("fixtures/vendorer")
            .iter()
            .any(|c| serde_json::to_string(&suspended.0)
                .unwrap()
                .contains(c.as_str())),
        "the suspension hides vendorer"
    );
    st.commit_perm_snapshot(&snap(owner.clone(), &["fixtures/alpha"], d), &ok, None, d)
        .unwrap();
    same(
        &suspended,
        "fixtures/vendorer",
        "a good snapshot tied with the deny",
    );
    let later = UnixMillis(d.0 + 1);
    st.commit_perm_snapshot(
        &snap(owner.clone(), &["fixtures/alpha"], later),
        &ok,
        None,
        later,
    )
    .unwrap();
    if first_diff(&suspended.0, &run(&core, TARGET, &b), &b).is_none() {
        panic!("(b) a later snapshot did not lift the suspension");
    }
}

/// Merge of perm-freshness and D37: a repo whose permission evidence aged
/// out is denied, never disclosed as held, unavailable or stale: past
/// `max_staleness` a public repo's readers get byte-identical answers
/// whatever D37 state it is in (they are told `perm_stale` instead).
/// Positive control: with fresh evidence the same states reach them.
#[test]
fn aged_out_evidence_denies_before_any_d37_state() {
    let f = fixture();
    let b = battery(f);
    let alpha = &f.keys["fixtures/alpha"];
    let w = |age: i64, state: &str| {
        let m = world(f, Variant::Base);
        m.repo(alpha, RepoVis::Public);
        m.repo_snapshot(
            alpha,
            ago(age),
            &[
                (Subject::Anonymous, unit(alpha)),
                (acct("101"), unit(alpha)),
            ],
        );
        match state {
            "quarantined" => m.set_repo_state(alpha, RepoState::Quarantined),
            "disabled" => m.host_off(alpha, Some(HostOff::Disabled)),
            "past_bound" => {
                m.tip_observed(alpha, "refs/heads/main", Some(&"e".repeat(40)), ago(400))
            }
            _ => {}
        }
        m
    };
    for who in [TARGET, "bob"] {
        let base = run(&synced_core_with(f, w(86_401, ""), false), who, &b);
        for state in ["quarantined", "disabled", "past_bound"] {
            let got = run(&synced_core_with(f, w(86_401, state), false), who, &b);
            if let Some(d) = first_diff(&base, &got, &b) {
                panic!("{state} reached {who} past max_staleness:\n{d}");
            }
            let fresh = run(&synced_core_with(f, w(60, ""), false), who, &b);
            let got = run(&synced_core_with(f, w(60, state), false), who, &b);
            assert!(
                first_diff(&fresh, &got, &b).is_some(),
                "control: {state} is invisible to {who} with fresh evidence"
            );
        }
    }
}

/// Third leak review, LOW 5: a Gerrit project turned `HIDDEN` is
/// host-disabled. Its permissions are not refreshed (`sync_perms_repo`
/// answers `ResourceGone`, and user syncs leave hidden projects out), so
/// a non-owner's class grant on it ages out at `max_staleness`. Until then
/// the reader is told `repo_unavailable`; past it, the former reader gets
/// byte-identical answers whether the project is hidden or not (D4 denies
/// first). Positive control: with a fresh grant, hidden changes the
/// answers.
#[test]
fn a_hidden_gerrit_project_is_unavailable_only_to_fresh_class_grants() {
    let f = fixture();
    let b = battery(f);
    let fork = &f.keys["fixtures/alpha-fork"];
    let w = |age: i64, hidden: bool| {
        let m = world(f, Variant::Base);
        // The target's Gerrit user sync (class c1, not the owner) as of
        // `age` seconds ago.
        m.user_snapshot(&hid("ge"), "200", ago(age), true, &[class(fork, "c1")]);
        if hidden {
            m.host_off(fork, Some(HostOff::Disabled));
        }
        m
    };
    let fresh = run(&synced_core(f, w(60, false)), TARGET, &b);
    let got = run(&synced_core(f, w(60, true)), TARGET, &b);
    assert!(
        first_diff(&fresh, &got, &b).is_some(),
        "control: HIDDEN is invisible to a fresh class grant"
    );
    assert!(
        got.iter().any(|v| {
            let s = v.to_string();
            s.contains("repo_unavailable") && s.contains("fixtures/alpha-fork")
        }),
        "a fresh class reader is told the project is unavailable"
    );
    let aged = run(&synced_core(f, w(86_401, false)), TARGET, &b);
    let got = run(&synced_core(f, w(86_401, true)), TARGET, &b);
    if let Some(d) = first_diff(&aged, &got, &b) {
        panic!("HIDDEN reached a former reader past max_staleness:\n{d}");
    }
}

/// Follow-up nit: a source that does not track the schedule (`poll:
/// None`) makes no repo-level claim. A served repo with no tips under it
/// is not `index_stale`. Positive control: the same repo, polled facts
/// with no successful check, is.
#[test]
fn an_untracked_schedule_claims_nothing_for_a_tipless_served_repo() {
    let f = fixture();
    let alpha = &f.keys["fixtures/alpha"];
    let over = |core: &Core| {
        call(
            core,
            TARGET,
            "search_code",
            &json!({"query": "func", "scope": {"repos": ["fixtures/alpha"]}}),
        )["ok"]
            .clone()
    };
    let m = world(f, Variant::TargetGranted);
    never_checked(f, &m, alpha);
    m.poll(alpha, ago(600), None);
    let v = over(&synced_core(f, m));
    assert!(skips(&v, "index_stale").is_empty(), "untracked: {v}");
    let m = world(f, Variant::TargetGranted);
    never_checked(f, &m, alpha);
    let v = over(&synced_core(f, m));
    assert_eq!(skips(&v, "index_stale").len(), 1, "control: {v}");
    assert_eq!(v["complete"], false, "control: {v}");
}

// ---- R47: caps decided over refs a `Classes` reader cannot see ----------

/// A served generation holding exactly `keep` of alpha-fork's refs (the
/// other repos as in the fixture): what the index serves after a reconcile
/// selected `keep`.
fn fork_snapshot(f: &Fx, keep: &[String]) -> (tempfile::TempDir, Arc<dyn IndexSnapshot>) {
    let mut m = f.manifest.clone();
    for r in &mut m.repos {
        if r.repo_id == "fixtures/alpha-fork" {
            r.refs.retain(|x| keep.contains(&x.name));
        }
    }
    m.validate().unwrap();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let nb = lanternfish_index::nav::NavBuild::in_process();
    let scheme = nb.scheme();
    SpikeEngine::legacy_d2()
        .with_nav(nb)
        .index(&m, dir.path())
        .unwrap();
    let s = SpikeSnapshot::open(&m, dir.path(), 1)
        .unwrap()
        .with_nav(scheme)
        .unwrap();
    (dir, Arc::new(s))
}

/// R47 (backlog): on a Gerrit repo in `Classes` mode, `max_refs` and
/// `max_tags` must not let refs the target cannot see change what it sees.
///
/// alpha-fork's three refs are all in the target's class c1 here. State 2
/// adds refs in c2 (the target lacks it): two branches newer than the
/// target's `release-1.0` and two tags versioned above its `v1.0`. Each
/// state runs the real policy evaluation (`PolicySet::evaluate`, Gerrit),
/// then builds what a reconcile and the indexer leave from its selection:
/// the served generation holds the selected fixture refs; dropped refs are
/// `ref_dropped` rows with no tip; selected new refs are stored, not
/// indexed yet; classes are assigned to the stored refs only (the Gerrit
/// structure is derived from the indexed tips). The target's whole
/// response sequence (the leak battery plus exact-name calls on its refs)
/// must be identical in state 1, after the push (state 2) and after the
/// hidden refs are deleted again (state 3).
#[test]
fn hidden_class_refs_never_displace_a_visible_ref_under_a_cap() {
    use lanternfish_scm::model::{Oid, RefTip, RepoMeta};
    use lanternfish_scm::policy::{EvalInput, PolicySet};

    let f = fixture();
    let fork = &f.keys["fixtures/alpha-fork"];
    let fixture_refs = refs_of(f, "fixtures/alpha-fork");
    let visible: Vec<String> = fixture_refs.iter().map(|(n, _)| n.clone()).collect();
    assert_eq!(
        visible,
        [
            "refs/heads/main",
            "refs/heads/release-1.0",
            "refs/tags/v1.0"
        ]
    );
    let hidden: [(&str, i64); 4] = [
        ("refs/heads/hidden-a", 300),
        ("refs/heads/hidden-b", 301),
        ("refs/tags/v9.0", 50),
        ("refs/tags/v9.1", 50),
    ];
    let fake = |i: usize| format!("{:040x}", 0xf00 + i);
    let meta = RepoMeta {
        key: fork.clone(),
        repo_id: "fixtures/alpha-fork".into(),
        clone_url: String::new(),
        default_branch: Some("refs/heads/main".into()),
        visibility: RepoVis::Private,
        archived: false,
        disabled: false,
        fork_of: None,
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    };

    // Exact-name calls on each of the target's refs, on top of the battery.
    let mut bat = battery(f);
    for name in &visible {
        bat.push((
            "search_code",
            json!({"query": "func", "scope": {"repos": ["fixtures/alpha-fork"]}, "refs": [name]}),
        ));
        bat.push((
            "read_file",
            json!({"repo": "fixtures/alpha-fork", "ref": name, "path": "README.md"}),
        ));
    }
    bat.push((
        "search_code",
        json!({"query": "func", "scope": {"repos": ["fixtures/alpha-fork"]}, "refs": ["refs/**"]}),
    ));

    let state = |policy: &PolicySet, pushed: bool| -> (Vec<Value>, Vec<String>) {
        let mut adv: Vec<RefTip> = fixture_refs
            .iter()
            .map(|(n, c)| RefTip::new(n.as_str(), Oid::new(c).unwrap(), None).unwrap())
            .collect();
        let mut times: BTreeMap<String, UnixMillis> = [
            ("refs/heads/main", 100),
            ("refs/heads/release-1.0", 200),
            ("refs/tags/v1.0", 150),
        ]
        .into_iter()
        .map(|(n, t)| (n.to_string(), UnixMillis(t)))
        .collect();
        if pushed {
            for (i, (n, t)) in hidden.iter().enumerate() {
                adv.push(RefTip::new(*n, Oid::new(fake(i)).unwrap(), None).unwrap());
                times.insert(n.to_string(), UnixMillis(*t));
            }
        }
        let sel = policy
            .evaluate(&EvalInput {
                host_kind: HostKind::Gerrit,
                repo: &meta,
                advertised: &adv,
                head_target: Some("refs/heads/main"),
                open_pr_sources: &[],
                tip_times: &times,
                now: t0(),
            })
            .unwrap();
        let selected: Vec<String> = sel.selected.iter().map(|t| t.name.clone()).collect();
        let store = world(f, Variant::Base);
        for (name, reason) in &sel.dropped {
            store.drop_ref(fork, name, *reason);
        }
        for (i, (n, _)) in hidden.iter().enumerate() {
            if selected.iter().any(|s| s == n) {
                store.tip_observed(fork, n, Some(&fake(i)), ago(30));
            }
        }
        let assign: Vec<(&str, &str)> = selected
            .iter()
            .map(|n| {
                let c = if visible.contains(n) { "c1" } else { "c2" };
                (n.as_str(), c)
            })
            .collect();
        store.classes(fork, Some(AclMode::Classes), &assign);
        let (_dir, snap) = fork_snapshot(f, &selected);
        let vis = SyncedVisibility::new(
            store,
            clock(),
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: true,
                cache_ttl: Duration::from_secs(30),
                mirrors_root: f.root.clone(),
            },
        );
        let core = Core::with_config(
            Arc::new(StaticSource::new(snap)),
            Arc::new(vis),
            clock(),
            nav_config(),
        );
        (run(&core, TARGET, &bat), selected)
    };

    for doc in [
        r#"{"default":{"refs":{"max_refs":3}}}"#,
        r#"{"default":{"refs":{"max_tags":1}}}"#,
    ] {
        let policy = PolicySet::compile(&serde_json::from_str(doc).unwrap()).unwrap();
        let (before, kept) = state(&policy, false);
        assert_eq!(kept, visible, "{doc}: state 1 keeps every visible ref");
        let (after, _) = state(&policy, true);
        let (deleted, _) = state(&policy, false);
        if let Some(d) = first_diff(&before, &after, &bat) {
            panic!("{doc}: hidden refs pushed changed the target's view:\n{d}");
        }
        if let Some(d) = first_diff(&after, &deleted, &bat) {
            panic!("{doc}: hidden refs deleted changed the target's view:\n{d}");
        }
    }
}

/// R68 review L1: a `repo_sync_hold` cause this version does not know (a
/// newer version wrote it, say one driven by hidden refs) is not taken for
/// host maintenance. It reaches exactly the readers a ref-cap hold reaches
/// (readers of the whole repo, D37), told as held with no cause; readers
/// it does not reach see what they saw before; nothing names the stored
/// cause.
#[test]
fn an_unknown_hold_cause_is_held_with_no_cause() {
    let f = fixture();
    let readers = [TARGET, "bob", "carol"];
    let answers = |cause: Option<&str>| -> Vec<Value> {
        let store = world(f, Variant::TargetGranted);
        let alpha = &f.keys["fixtures/alpha"];
        if let Some(c) = cause {
            store.sync_hold(alpha, Some((c, ago(100))));
        }
        store.poll(alpha, ago(600), polled(ago(5), 0));
        let core = synced_core(f, store);
        readers
            .iter()
            .map(|who| call(&core, who, "search_code", &json!({"query": "func"}))["ok"].clone())
            .collect()
    };
    let base = answers(None);
    let ref_cap = answers(Some(SYNC_HOLD_REF_CAP));
    let unknown = answers(Some("hidden_ref_cap_7f3a"));
    let alpha_held = |v: &Value| -> Option<String> {
        let h = hints(v, "repo_held");
        assert!(h.len() <= 1, "{v}");
        h.first().map(|(scope, text)| {
            assert_eq!(*scope, &json!({"repo": "fixtures/alpha"}));
            text.to_string()
        })
    };
    assert!(
        alpha_held(&unknown[0]).is_some(),
        "the target reads it whole"
    );
    for (i, who) in readers.iter().enumerate() {
        let (b, r, u) = (&base[i], &ref_cap[i], &unknown[i]);
        assert!(!u.to_string().contains("hidden_ref_cap_7f3a"), "{who}: {u}");
        match (alpha_held(r), alpha_held(u)) {
            (Some(_), Some(text)) => {
                assert!(
                    text.starts_with(
                        "lanternfish holds this repository: its reason is not shown; "
                    ) && text.ends_with("; if it lasts, ask the operator"),
                    "{who}: {text}"
                );
                assert!(!text.contains("maintenance"), "{who}: {text}");
                assert!(!text.contains("limit"), "{who}: {text}");
                assert_eq!(u["complete"], false, "{who}");
            }
            (None, None) => {
                assert_eq!(u["complete"], b["complete"], "{who}");
                assert_eq!(u["skipped"], b["skipped"], "{who}");
            }
            (r, u) => panic!("{who}: ref_cap {r:?}, unknown {u:?}"),
        }
    }
}

/// D79 gives both ACL modes the same generic entry, bound or unbound.
/// D37 also gives a whole-repository reader the true quarantine reason.
#[test]
fn behind_signal_uses_the_same_wire_shape_for_every_authorized_repo() {
    let f = fixture();
    for (variant, id) in [
        (Variant::TargetGranted, "fixtures/alpha"),
        (Variant::Base, "fixtures/alpha-fork"),
        (Variant::Base, "fixtures/zeta"),
        (Variant::Base, "fixtures/class-zeta"),
    ] {
        let mut first = None;
        for cause in ["quarantine", "ref_cap", "maintenance", "deadline"] {
            let m = world(f, variant);
            let key = if id == "fixtures/zeta" {
                target_zeta(&m)
            } else if id == "fixtures/class-zeta" {
                let key = RepoKey::new(hid("ge"), HostRepoId::new("class-zeta").unwrap());
                m.repo(&key, RepoVis::Private);
                m.repo_meta(&key, id, Some("refs/heads/main"));
                m.repo_snapshot(&key, t0(), &[]);
                m.classes(&key, Some(AclMode::Classes), &[("refs/heads/main", "c1")]);
                m.user_snapshot(&hid("ge"), "200", t0(), true, &[class(&key, "c1")]);
                key
            } else {
                f.keys[id].clone()
            };
            let last = if cause == "deadline" { 7 * 86400 } else { 61 };
            m.poll(&key, ago(last + 300), polled(ago(last), 0));
            match cause {
                "quarantine" => m.set_repo_state(&key, RepoState::Quarantined),
                "ref_cap" => m.sync_hold(&key, Some((SYNC_HOLD_REF_CAP, ago(10)))),
                "maintenance" => m.sync_hold(&key, Some((SYNC_HOLD_MAINTENANCE, ago(20)))),
                _ => {}
            }
            let core = synced_core(f, m);
            let search = |repo| {
                call(
                    &core,
                    TARGET,
                    "search_code",
                    &json!({"query": "func", "scope": {"repos": [repo]}}),
                )
            };
            let own = search(id);
            let v = &own["ok"];
            assert_eq!(v["complete"], false, "{id} {cause}: {own}");
            let behind = skips(v, "index_stale");
            assert_eq!(behind.len(), 1, "{id} {cause}: {own}");
            let day = if cause == "deadline" {
                "2025-12-25"
            } else {
                "2025-12-31"
            };
            assert_eq!(
                behind[0],
                &json!({
                    "reason": "index_stale",
                    "scope": {"repo": id},
                    "suggested": {
                        "param": "scope",
                        "hint": format!("this repository is behind its code host (last confirmed on {day} UTC)")
                    }
                }),
                "{id} {cause}: {own}"
            );
            let held = skips(v, "repo_held");
            if matches!(id, "fixtures/alpha-fork" | "fixtures/class-zeta") {
                assert!(held.is_empty(), "{id} {cause}: {own}");
            } else if cause == "quarantine" {
                assert_eq!(held.len(), 1, "{id}: {own}");
                assert_eq!(held[0]["scope"], json!({"repo": id}));
                let detail = held[0]["suggested"]["hint"].as_str().unwrap();
                assert!(
                    detail.contains("over an operator limit (the size cap for one repository)"),
                    "{detail}"
                );
                if id == "fixtures/alpha" {
                    assert!(
                        detail.contains("its code host last checked at 2025-12-31T23:58:59Z"),
                        "{detail}"
                    );
                }
            }
            if cause != "deadline" {
                let disclosure = behind[0];
                assert_eq!(first.get_or_insert_with(|| disclosure.clone()), disclosure);
            }
            let other = search("fixtures/edge");
            assert_eq!(other["ok"]["complete"], true, "{id} {cause}: {other}");
            // Nothing about the signalled repo; edge's own path-only counts
            // (R114 stage B) are the only entries.
            assert!(
                other["ok"]["skipped"].as_array().unwrap().iter().all(|s| {
                    lanternfish_server::meta::is_path_only(s["reason"].as_str().unwrap())
                        && s["scope"]["repo"] == "fixtures/edge"
                }),
                "{other}"
            );
        }
    }
}

/// R52 keeps a verified incumbent class readable while its structure is
/// held. A fresh content poll does not refresh the class derivation.
#[test]
fn a_held_structure_only_reaches_readers_of_a_current_class() {
    let f = fixture();
    let responses = |held| {
        let m = world(f, Variant::Base);
        let key = &f.keys["fixtures/alpha-fork"];
        m.link("dave", &hid("ge"), "202");
        m.user_snapshot(&hid("ge"), "202", t0(), true, &[class(key, "c9")]);
        m.poll(key, ago(600), polled(t0(), 0));
        if held {
            m.hold_structure(key, t0());
        }
        let core = sqlite_core(f, m);
        let battery = [(
            "search_code",
            json!({"query":"func", "scope":{"repos":["fixtures/alpha-fork"]}}),
        )];
        [TARGET, "dave"].map(|p| run(&core, p, &battery).remove(0))
    };
    let base = responses(false);
    let held = responses(true);
    assert!(skips(&base[0]["ok"], "index_stale").is_empty());
    assert_eq!(skips(&held[0]["ok"], "index_stale").len(), 1);
    assert!(skips(&held[0]["ok"], "repo_held").is_empty());
    assert_eq!(base[1], held[1]);
}

/// Exercise the same reader battery through the real store for each held cause.
#[test]
fn gerrit_structure_hold_causes_have_identical_reader_answers() {
    use lanternfish_core::git::history::SpawnHook;
    use lanternfish_scm::store::{Store, StructureHoldCause, default_path};
    use std::ffi::OsString;
    #[derive(Default)]
    struct Spawns(std::sync::Mutex<Vec<(Vec<OsString>, Vec<u8>)>>);
    impl SpawnHook for Spawns {
        fn before_spawn(&self, args: &[OsString], stdin: &[u8]) {
            self.0.lock().unwrap().push((args.to_vec(), stdin.to_vec()));
        }
    }
    let f = fixture();
    let b = battery(f);
    let responses = |cause| {
        let m = world(f, Variant::Base);
        let key = &f.keys["fixtures/alpha-fork"];
        m.link("dave", &hid("ge"), "202");
        m.user_snapshot(&hid("ge"), "202", t0(), true, &[class(key, "c9")]);
        let refs = sqlite_refs(m);
        let mut store = Store::open(&default_path(refs._dir.path())).unwrap();
        store.hold_structure_for(key, t0(), cause).unwrap();
        drop(store);
        let spawns = Arc::new(Spawns::default());
        let mut config = nav_config();
        config.toolset = config.toolset.with_history(true).unwrap();
        config.history.hook = Some(spawns.clone());
        let core = sqlite_core_from_refs(f, refs, config);
        [TARGET, "dave"].map(|who| {
            let answers = run(&core, who, &b);
            spawns.0.lock().unwrap().clear();
            let history = run(
                &core,
                who,
                &[(
                    "list_commits",
                    json!({"repo":"fixtures/alpha-fork","k":100}),
                )],
            );
            let calls = std::mem::take(&mut *spawns.0.lock().unwrap());
            assert_eq!(
                history[0].get("ok").is_some(),
                who == TARGET,
                "{who}: {history:?}"
            );
            assert_eq!(calls.is_empty(), who == "dave", "{who}: {history:?}");
            (answers, history, calls)
        })
    };
    let classes = responses(StructureHoldCause::Classes);
    for cause in [
        StructureHoldCause::ReachBudget,
        StructureHoldCause::ReachTimeout,
    ] {
        assert_eq!(classes, responses(cause));
    }
}

#[test]
fn behind_deadline_ages_without_a_new_store_write() {
    let f = fixture();
    let m = world(f, Variant::Base);
    let repo = &f.keys["fixtures/alpha-fork"];
    let c = clock();
    m.poll(repo, ago(2 * 86400), polled(ago(9 * 3600), 0));
    let core = synced_core_clock(f, m.clone(), None, c.clone());
    let look = || {
        call(
            &core,
            TARGET,
            "list_refs",
            &json!({"repo":"fixtures/alpha-fork"}),
        )
    };
    assert!(skips(&look()["ok"], "index_stale").is_empty());
    c.advance(Duration::from_millis(1));
    assert_eq!(
        hints(&look()["ok"], "index_stale")[0].1,
        "this repository is behind its code host (last confirmed on 2025-12-31 UTC)"
    );
    m.poll(repo, ago(2 * 86400), polled(UnixMillis(0), 0));
    assert_eq!(
        hints(&look()["ok"], "index_stale")[0].1,
        "this repository is behind its code host (last confirmed on 1970-01-01 UTC)"
    );
    for invalid in [UnixMillis(-1), ago(-100)] {
        m.poll(repo, ago(2 * 86400), polled(invalid, 0));
        assert_eq!(
            hints(&look()["ok"], "index_stale")[0].1,
            "this repository is behind its code host"
        );
    }
    m.poll(repo, ago(2 * 86400), never_polled(1));
    assert!(skips(&look()["ok"], "index_stale").is_empty());
    m.poll(repo, ago(10), never_polled(1));
    assert!(skips(&look()["ok"], "index_stale").is_empty());
}

/// R64 review (MEDIUM): a ref-cap or Gerrit structure hold keeps polling
/// (R49: stored refs keep updating; a held structure's polls succeed), and
/// the poll cadence is adaptive over every ref, hidden ones included. The
/// behind entry's day must not move with those polls, or a reader learns
/// when hidden refs changed (D79). Two otherwise identical held repos: in
/// "busy", hidden activity drove a successful poll just after UTC midnight
/// (the newer `last_poll_at` and an unclassed hidden tip model it); in
/// "quiet", the last poll is the one before midnight. Both are asked on the
/// same injected clock, before and after midnight. D87: the day is the same
/// in both modes, so a whole-repository reader gets the same entry.
/// `ref_cap_straddle`: the poll that set the hold started before midnight
/// and committed after it, so the day must not wait for the next poll.
/// It is the hold's start's day (and no day while the clock is before
/// that start).
#[test]
fn behind_day_during_a_hold_does_not_move_with_hidden_polls() {
    let f = fixture();
    let b = battery(f);
    let before = UnixMillis(t0().0 - 120_000);
    let hidden_poll = UnixMillis(t0().0 + 60_000);
    // (variant, repo, the reader's ACL mode)
    let cases = [
        (Variant::Base, "fixtures/alpha-fork", "classes"),
        (Variant::Base, "fixtures/class-zeta", "classes"),
        (Variant::TargetGranted, "fixtures/alpha", "repo"),
    ];
    let dated = |day: &str| {
        format!("this repository is behind its code host (last confirmed on {day} UTC)")
    };
    let undated = "this repository is behind its code host".to_string();
    // (cause, last poll, hold start, entry before midnight, after it)
    let causes = [
        (
            "ref_cap",
            ago(3600),
            ago(3600),
            dated("2025-12-31"),
            dated("2025-12-31"),
        ),
        (
            "structure",
            ago(3600),
            ago(3600),
            dated("2025-12-31"),
            dated("2025-12-31"),
        ),
        (
            "ref_cap_straddle",
            ago(10),
            UnixMillis(t0().0 + 5_000),
            undated.clone(),
            dated("2026-01-01"),
        ),
    ];
    for (cause, last_poll, hold_start, want_pre, want_post) in &causes {
        let (cause, last_poll, hold_start) = (*cause, *last_poll, *hold_start);
        for (variant, id, mode) in cases {
            // Snapshot tokens are normalized per run, as everywhere here.
            let mut asked = b.clone();
            asked.extend([
                (
                    "search_code",
                    json!({"query": "func", "scope": {"repos": [id]}}),
                ),
                ("list_refs", json!({"repo": id})),
                ("list_repos", json!({})),
            ]);
            let answers = |busy: bool| {
                let m = world(f, variant);
                let key = if id == "fixtures/class-zeta" {
                    let key = RepoKey::new(hid("ge"), HostRepoId::new("class-zeta").unwrap());
                    m.repo(&key, RepoVis::Private);
                    m.repo_meta(&key, id, Some("refs/heads/main"));
                    m.repo_snapshot(&key, t0(), &[]);
                    m.classes(&key, Some(AclMode::Classes), &[("refs/heads/main", "c1")]);
                    m.user_snapshot(&hid("ge"), "200", t0(), true, &[class(&key, "c1")]);
                    key
                } else {
                    f.keys[id].clone()
                };
                m.poll(&key, ago(7200), polled(last_poll, 0));
                match cause {
                    "ref_cap" | "ref_cap_straddle" => {
                        m.sync_hold(&key, Some((SYNC_HOLD_REF_CAP, hold_start)))
                    }
                    _ => m.hold_structure(&key, hold_start),
                }
                let c = Arc::new(ManualClock::new(
                    SystemTime::UNIX_EPOCH + Duration::from_millis(before.0 as u64),
                ));
                let core = synced_core_clock(f, m.clone(), None, c.clone());
                let ask = || run(&core, TARGET, &asked);
                let pre = ask();
                c.advance(Duration::from_secs(240));
                if busy {
                    m.tip_observed(
                        &key,
                        "refs/heads/hidden-busy-7c1e",
                        Some(&"b".repeat(40)),
                        hidden_poll,
                    );
                    m.poll(&key, ago(7200), polled(hidden_poll, 0));
                }
                let post = ask();
                (pre, post)
            };
            let (quiet_pre, quiet_post) = answers(false);
            let (busy_pre, busy_post) = answers(true);
            let entry = |v: &[Value]| {
                let own = &v[v.len() - 3];
                let behind = skips(&own["ok"], "index_stale");
                assert_eq!(behind.len(), 1, "{cause} {id}: {own}");
                behind[0].clone()
            };
            let want = |hint: &str| {
                json!({
                    "reason": "index_stale",
                    "scope": {"repo": id},
                    "suggested": {"param": "scope", "hint": hint}
                })
            };
            for v in [&quiet_pre, &busy_pre] {
                assert_eq!(entry(v), want(want_pre), "{cause} {id}: before midnight");
            }
            for v in [&quiet_post, &busy_post] {
                assert_eq!(entry(v), want(want_post), "{cause} {id}: after midnight");
            }
            assert!(
                !serde_json::to_string(&busy_post)
                    .unwrap()
                    .contains("hidden-busy-7c1e")
                    || mode == "repo",
                "{cause} {id}"
            );
            if mode == "repo" {
                // Control: the busy world's poll is real (a whole-repository
                // reader's `repo_held` names its exact time).
                assert_ne!(quiet_post, busy_post, "{cause} {id}");
            } else {
                for (when, quiet, busy) in [
                    ("before midnight", &quiet_pre, &busy_pre),
                    ("after midnight", &quiet_post, &busy_post),
                ] {
                    assert_eq!(
                        first_diff(quiet, busy, &asked),
                        None,
                        "{cause} {id}: {when}"
                    );
                }
            }
        }
    }
}

#[test]
fn behind_status_does_not_break_pending_repository_shorthand_ambiguity() {
    let f = fixture();
    let m = world(f, Variant::Base);
    let a = target_zeta(&m);
    let b = omega_key();
    m.repo_meta(&a, "a/team/shared", Some("refs/heads/main"));
    m.repo(&b, RepoVis::Private);
    m.repo_meta(&b, "b/team/shared", Some("refs/heads/main"));
    m.repo_snapshot(&b, t0(), &[(acct("100"), unit(&b))]);
    for key in [&a, &b] {
        m.tip_observed(key, "refs/heads/main", Some(&"a".repeat(40)), ago(10));
    }
    let core = synced_core(f, m.clone());
    let ask = |name| call(&core, TARGET, "list_refs", &json!({"repo": name}));
    let control = ask("team/shared");
    assert_eq!(control["err"]["error"]["code"], "unknown_repo", "{control}");
    let hint = control["err"]["error"]["hint"].as_str().unwrap();
    assert!(hint.contains("a/team/shared") && hint.contains("b/team/shared"));
    m.poll(&a, ago(90_000), polled(ago(80_000), 0));
    assert_eq!(ask("team/shared"), control);
    assert!(
        ask("a/team/shared")["err"]["error"]["detail"]
            .as_str()
            .unwrap()
            .contains("is behind")
    );
}

#[test]
fn explicit_repositories_rejected_by_the_query_never_contribute_behind_status() {
    let f = fixture();
    let m = world(f, Variant::TargetGranted);
    let unbound = target_zeta(&m);
    m.tip_observed(&unbound, "refs/heads/main", Some(&"a".repeat(40)), ago(10));
    let core = synced_core(f, m.clone());
    for (key, id) in [
        (&f.keys["fixtures/alpha"], "fixtures/alpha"),
        (&unbound, "fixtures/zeta"),
    ] {
        m.poll(key, ago(90_000), polled(ago(80_000), 0));
        let lookup = |query| {
            call(
                &core,
                TARGET,
                "search_code",
                &json!({"query":query, "syntax":"zoekt", "scope":{"repos":[id,"fixtures/edge"]}}),
            )
        };
        let included = lookup("func");
        assert_eq!(skips(&included["ok"], "index_stale").len(), 1, "{included}");
        let excluded = lookup("func repo:^fixtures/edge$");
        assert_eq!(excluded["ok"]["complete"], true, "{id}: {excluded}");
        assert!(
            skips(&excluded["ok"], "index_stale").is_empty(),
            "{id}: {excluded}"
        );
    }
}

#[test]
fn an_overdue_empty_repository_does_not_assert_its_host_is_still_empty() {
    let f = fixture();
    let m = world(f, Variant::Base);
    let repo = target_zeta(&m);
    let core = synced_core(f, m.clone());
    let search = || call(&core, TARGET, "search_code", &json!({"query":"func"}));
    m.poll(&repo, ago(90_000), polled(ago(1), 0));
    let healthy = search();
    let zeta = json!({"repo":"fixtures/zeta"});
    assert!(
        skips(&healthy["ok"], "no_visible_default")
            .iter()
            .any(|s| s["scope"] == zeta)
    );
    m.poll(&repo, ago(90_000), polled(ago(80_000), 0));
    let overdue = search();
    assert!(
        skips(&overdue["ok"], "index_stale")
            .iter()
            .any(|s| s["scope"] == zeta)
    );
    assert!(
        !skips(&overdue["ok"], "no_visible_default")
            .iter()
            .any(|s| s["scope"] == zeta)
    );
}

/// R117: the `refs_unnameable` entries of an answer.
fn unnameable_entries(v: &Value) -> Vec<Value> {
    v["ok"]["skipped"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|s| s["reason"] == "refs_unnameable")
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// R117: a reader of the whole repo is told how many of its branches and
/// tags cannot be named (never a name), under a ref glob (a negated one
/// too) and in `list_refs` (so on the repo page), not in a default-scope
/// or exact-ref answer, and never as a shortfall. Both stores. A reader
/// of the Gerrit repo granted whole is told; a class reader is not.
#[test]
fn unnameable_refs_are_counted_to_a_reader_of_the_whole_repo() {
    let f = fixture();
    let alpha = &f.keys["fixtures/alpha"];
    let told = [
        ("list_refs", json!({"repo": "fixtures/alpha"})),
        (
            "list_refs",
            json!({"repo": "fixtures/alpha", "kind": "tag"}),
        ),
        ("search_code", json!({"query": "func", "refs": ["refs/**"]})),
        (
            "search_code",
            json!({"query": "func", "scope": {"repos": ["fixtures/alpha"]}, "refs": ["!refs/tags/**"]}),
        ),
    ];
    let untold = [
        ("search_code", json!({"query": "func"})),
        (
            "search_code",
            json!({"query": "func", "scope": {"repos": ["fixtures/alpha"]}, "refs": ["main"]}),
        ),
    ];
    // Each core has its own snapshot token: compared without it.
    let same = |mut v: Value| {
        if let Some(t) = v["ok"]["snapshot"].as_str().map(String::from) {
            v["ok"]["snapshot"] = json!("T");
            let text = v["text"].as_str().unwrap_or_default().replace(&t, "T");
            v["text"] = json!(text);
        }
        v
    };
    for sqlite in [false, true] {
        let core_of = |n: u32| {
            let m = world(f, Variant::TargetGranted);
            m.unnameable_refs(alpha, n);
            if sqlite {
                sqlite_core(f, m)
            } else {
                synced_core(f, m)
            }
        };
        let (none, three) = (core_of(0), core_of(3));
        for (tool, a) in &told {
            let (x, y) = (call(&none, TARGET, tool, a), call(&three, TARGET, tool, a));
            assert!(unnameable_entries(&x).is_empty(), "{tool} {a}: {x}");
            let e = unnameable_entries(&y);
            assert_eq!(e.len(), 1, "{tool} {a} (sqlite {sqlite}): {y}");
            assert_eq!(e[0]["count"], 3, "{y}");
            assert_eq!(
                e[0]["scope"],
                json!({"repo": "fixtures/alpha"}),
                "no ref is named: {y}"
            );
            let hint = e[0]["suggested"]["hint"].as_str().unwrap();
            assert!(hint.contains("3 branches or tags"), "{hint}");
            // Not a shortfall: the answer is as complete as without it.
            assert_eq!(x["ok"]["complete"], y["ok"]["complete"], "{tool} {a}: {y}");
        }
        for (tool, a) in &untold {
            let (x, y) = (call(&none, TARGET, tool, a), call(&three, TARGET, tool, a));
            assert!(unnameable_entries(&y).is_empty(), "{tool} {a}: {y}");
            assert_eq!(same(x), same(y), "{tool} {a} (sqlite {sqlite})");
        }
    }
    // The Gerrit repo: told to carol granted it whole, not to carol (nor
    // the target) reading it by class.
    let fork = &f.keys["fixtures/alpha-fork"];
    let refs = json!({"repo": "fixtures/alpha-fork"});
    let whole = world(f, Variant::ForkRepoMode);
    whole.unnameable_refs(fork, 2);
    let got = call(&synced_core(f, whole), "carol", "list_refs", &refs);
    let e = unnameable_entries(&got);
    assert_eq!(e.len(), 1, "{got}");
    assert_eq!(e[0]["count"], 2, "{got}");
    for who in ["carol", TARGET] {
        let base = call(
            &synced_core(f, world(f, Variant::Base)),
            who,
            "list_refs",
            &refs,
        );
        let class = call(
            &synced_core(f, world(f, Variant::ClassUnnameable)),
            who,
            "list_refs",
            &refs,
        );
        assert!(unnameable_entries(&class).is_empty(), "{who}: {class}");
        assert_eq!(same(base), same(class), "{who}: a class reader was told");
    }
}

/// R124 slice 2, E5 (`team-eval.md` §4 T7, §5.1): an enrolled principal is
/// a plain operator link to visibility. Config principal `target` linked to
/// account 100 and enrolled `eval:target` linked to account 100 (through
/// `enroll_add` and the round's `reconcile_operator_links_with`, in another
/// store with otherwise the same facts) get byte-identical answers on every
/// surface: the tool battery, `/api/search` (in the battery) and the web UI
/// pages, once the principal id is normalised. Real path: SQLite store,
/// `StorePermSource`, the synced view.
///
/// Where the principal id shows (the design's open U): in none of the tool
/// or `/api/search` answers, and in none of the UI pages' bytes beyond
/// what the test normalises (the test counts both, below). Not vacuous: the
/// target reads alpha, which only account 100 is granted; another
/// principal's answers are equal in both stores; and an enrolled link to
/// another account changes the answers.
#[test]
fn enrolled_equals_configured() {
    use lanternfish_daemon::perms::StorePermSource;
    use lanternfish_scm::caps::HostCaps;
    use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
    use lanternfish_scm::model::{
        Grant, Granularity, IdentityId, PermSnapshot, PrincipalId, RepoMeta, SnapshotScope,
    };
    use lanternfish_scm::store::{
        EnrollAdd, EnrollKey, EnrolledDesire, HostRecord, OperatorLink, Store,
    };

    const ENROLLED: &str = "eval:target";
    let f = fixture();
    let b = battery(f);
    let key = EnrollKey::from_bytes(&[5u8; 32]).unwrap();
    let hosts = vec!["ga".to_string()];
    let bob = OperatorLink {
        principal: PrincipalId("bob".into()),
        host: hid("ga"),
        account: "101".into(),
    };
    // One store: alpha granted to account 100 only, vendorer to 101 only.
    // `link`: how the target's principal is linked, and to which account.
    let build = |dir: &std::path::Path, enrolled: bool, account: &str| -> Core {
        let path = dir.join("state.sqlite");
        let mut st = Store::open(&path).unwrap();
        st.upsert_host(
            &HostRecord {
                id: hid("ga"),
                base_url: "https://ga.example.test".into(),
                caps: HostCaps::defaults(HostKind::Gitea),
                guard_mode: GuardMode::FailClosed,
            },
            ago(60),
        )
        .unwrap();
        let ok = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 10,
                ..Default::default()
            },
        );
        for (repo, acc) in [("fixtures/alpha", "100"), ("fixtures/vendorer", "101")] {
            let k = f.keys[repo].clone();
            st.upsert_repo(
                &RepoMeta {
                    key: k.clone(),
                    repo_id: repo.into(),
                    clone_url: "https://ga.example.test/r.git".into(),
                    default_branch: Some("refs/heads/main".into()),
                    visibility: RepoVis::Private,
                    archived: false,
                    disabled: false,
                    fork_of: None,
                    repository_access_private: false,
                    guest_audience: Default::default(),
                    etag: None,
                    updated_at: None,
                },
                ago(50),
            )
            .unwrap();
            st.commit_perm_snapshot(
                &PermSnapshot {
                    scope: SnapshotScope::Repo { repo: k.clone() },
                    as_of: ago(40),
                    granularity: Granularity::Repo,
                    grants: vec![Grant {
                        subject: acct(acc),
                        unit: unit(&k),
                        level: None,
                        evidence_as_of: None,
                    }],
                    visibility: None,
                    complete: true,
                    lossy: vec![],
                    identity: IdentityId("sync".into()),
                },
                &ok,
                None,
                ago(40),
            )
            .unwrap();
        }
        if enrolled {
            st.enroll_add(
                &EnrollAdd {
                    principal_id: ENROLLED.into(),
                    display: "target".into(),
                    kind: "user".into(),
                    token_mac: key.token_mac("lfe_e5"),
                    expires_at: t0().0 + 30 * 86_400_000,
                    unchecked: false,
                    links: vec![(hid("ga"), account.into())],
                },
                &key,
                ago(45),
            )
            .unwrap();
            st.reconcile_operator_links_with(
                std::slice::from_ref(&bob),
                &EnrolledDesire {
                    key: Some(&key),
                    hosts: &hosts,
                },
                ago(40),
            )
            .unwrap();
        } else {
            st.reconcile_operator_links(
                &[
                    OperatorLink {
                        principal: PrincipalId(TARGET.into()),
                        host: hid("ga"),
                        account: account.into(),
                    },
                    bob.clone(),
                ],
                ago(40),
            )
            .unwrap();
        }
        let sw = st.begin_sweep(&hid("ga"), "sync", "repo", ago(40)).unwrap();
        st.finish_sweep(sw, 2, ago(39)).unwrap();
        let c = clock();
        let vis = SyncedVisibility::new(
            Arc::new(StorePermSource::open(&path).unwrap()),
            c.clone(),
            SyncedConfig {
                max_staleness: Duration::from_secs(86_400),
                host_max_staleness: Default::default(),
                public_visible_to_all: true,
                cache_ttl: Duration::from_secs(30),
                mirrors_root: f.root.clone(),
            },
        );
        Core::with_config(
            Arc::new(StaticSource::new(f.snap.clone())),
            Arc::new(vis),
            c,
            nav_config(),
        )
    };
    let (da, db, dc) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let configured = build(da.path(), false, "100");
    let enrolled = build(db.path(), true, "100");
    let elsewhere = build(dc.path(), true, "101");

    // The principal id, normalised: every occurrence of `eval:target`
    // becomes `target` (counted, so the U is recorded).
    let norm = |seq: Vec<Value>| -> (Vec<Value>, usize) {
        let mut n = 0;
        let out = seq
            .into_iter()
            .map(|v| {
                let s = v.to_string();
                n += s.matches(ENROLLED).count();
                serde_json::from_str(&s.replace(ENROLLED, TARGET)).unwrap()
            })
            .collect();
        (out, n)
    };
    let a = run(&configured, TARGET, &b);
    let (e, in_tools) = norm(run(&enrolled, ENROLLED, &b));
    assert!(
        a.iter().any(|v| names_alpha(&v.to_string())),
        "the target reads alpha (account 100's grant)"
    );
    if let Some(d) = first_diff(&a, &e, &b) {
        panic!("an enrolled principal answers differently from a configured one:\n{d}");
    }
    assert_eq!(
        in_tools, 0,
        "the principal id appears in no tool or API answer"
    );
    // Another principal is untouched by how the target was linked.
    if let Some(d) = first_diff(&run(&configured, "bob", &b), &run(&enrolled, "bob", &b), &b) {
        panic!("bob's answers differ between the stores:\n{d}");
    }
    // Control: an enrolled link to another account is seen.
    let (x, _) = norm(run(&elsewhere, ENROLLED, &b));
    assert!(
        first_diff(&a, &x, &b).is_some(),
        "the comparison can see a different link"
    );
    // The web UI pages, signed in as each.
    let ua = ui_pages_as(configured, "configured", TARGET);
    let ue = ui_pages_as(enrolled, "enrolled", ENROLLED);
    let in_ui: usize = ue.iter().map(|(_, t)| t.matches(ENROLLED).count()).sum();
    let ue: Vec<(u16, String)> = ue
        .into_iter()
        .map(|(s, t)| (s, t.replace(ENROLLED, TARGET)))
        .collect();
    assert_eq!(ua.len(), ue.len());
    for (x, y) in ua.iter().zip(&ue) {
        assert_eq!(x, y, "a UI page differs between configured and enrolled");
    }
    assert!(ua.iter().any(|(_, t)| names_alpha(t)));
    assert_eq!(in_ui, 0, "the principal id appears on no UI page");
}

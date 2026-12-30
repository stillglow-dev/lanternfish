//! The index role (design `e2e.md` §3): store → desired manifest →
//! `update`/`compact` → published generation.
//!
//! - **Level-triggered (E1).** The desired manifest is a pure function of
//!   one read of the SCM store ([`Store::index_view`]), the served
//!   generation's manifest copy (for held repos) and a commit → tree cache.
//!   Outbox events only wake the loop ([`Wake`]); a lost wake-up or a crash
//!   delays convergence, never loses a change.
//! - **Bad repos are isolated (§3.3 step 4).** A repo that cannot be put in
//!   a valid manifest is *held* at its served entry, or *withheld* when the
//!   served generation does not have it; it never fails the generation.
//! - **Crash safety (E7).** Every write goes through `lanternfish-index`'s
//!   writer lock and atomic `CURRENT` publish; a kill at any instruction
//!   leaves the old generation or the new one. Startup always runs one pass,
//!   so whatever the store moved while no indexer ran is picked up.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::HashAlgo;
use lanternfish_core::git::GitRepo;
use lanternfish_core::git::child::LimitKind;
use lanternfish_core::manifest::{MANIFEST_FORMAT_VERSION, Manifest, RefEntry, RepoEntry};
use lanternfish_index::limits::{BuildOpts, IndexLimits, overlay_full};
use lanternfish_index::nav::{NAV_FILE, NAV_TMP_FILE, NavBuild, NavView};
use lanternfish_index::scip::publish::Request;
use lanternfish_index::scip::table::{TABLE_FILE, is_segment_file};
use lanternfish_index::snapshot::{self, SnapshotRecord};
use lanternfish_index::{SpikeEngine, manifest_fingerprint, update};
use lanternfish_nav::{NavInfraError, NavLimits, ParseBackend, WorkerCommand, WorkerConfig};
use lanternfish_scm::fetch::{marker_repo_key, mirror_dir};
use lanternfish_scm::model::{RefChange, RefTip, RepoEvent, RepoKey, UnixMillis};
use lanternfish_scm::sink::{AclDelta, AclSink, RefChangeSink, RepoEventSink};
use lanternfish_scm::store::{RepoRecord, RepoState, Store};

use crate::config::Config;
use crate::scip::Hand;

/// The manifest tier of every generation the daemon writes.
pub const TIER: &str = "daemon";
/// `[index] disk_floor_gb` when unset: GiB the index role keeps free.
pub const DEFAULT_DISK_FLOOR_GB: u64 = 70;

// ------------------------------------------------------------ manifest

/// Why a repo could not be put in the desired manifest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum HoldCause {
    /// The store does not know the default branch.
    UnknownDefaultBranch,
    /// The default branch is not among the indexed refs (an empty default
    /// branch while other refs exist).
    DefaultBranchNotAmongRefs,
    /// The mirror is missing or its marker names another key (E3).
    MirrorUnbound,
    /// A tip's tree could not be read from the mirror.
    TreeRead(String),
    /// git could not read its content within the limits every git child
    /// has (memory, time, size of a listing).
    GitLimit,
    /// A full build worked on it for as long as one repository may take.
    BuildTime,
    /// Its changes need a new base, which is not due yet (the least time
    /// between compactions, or free disk space).
    WaitsForRebuild,
    /// Two repos share a display `repo_id` (a rename race).
    DuplicateRepoId,
}

impl HoldCause {
    pub fn as_str(&self) -> &'static str {
        match self {
            HoldCause::UnknownDefaultBranch => "unknown_default_branch",
            HoldCause::DefaultBranchNotAmongRefs => "default_branch_not_among_refs",
            HoldCause::MirrorUnbound => "mirror_unbound",
            HoldCause::TreeRead(_) => "tree_read",
            HoldCause::GitLimit => "git_limit",
            HoldCause::BuildTime => "build_time",
            HoldCause::WaitsForRebuild => "waits_for_rebuild",
            HoldCause::DuplicateRepoId => "duplicate_repo_id",
        }
    }
}

/// A repo left out of the store-derived state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Isolated {
    pub key: RepoKey,
    pub repo_id: String,
    pub cause: HoldCause,
    /// `true`: its served entry was carried over unchanged (held);
    /// `false`: it is not in the manifest at all (withheld).
    pub held: bool,
}

/// The file in the index directory that names the repositories left out of
/// the index because they are over a limit, for the serve role, which can be
/// another process. Without it a caller is told that a repository is not
/// indexed yet, and with it that a retry does not help.
pub const OVER_LIMIT_FILE: &str = "over-limit.json";

/// Write [`OVER_LIMIT_FILE`] in `dir`, whole or not at all.
fn write_over_limit(dir: &Path, repos: &BTreeSet<RepoKey>) -> Result<()> {
    let tmp = dir.join(format!("{OVER_LIMIT_FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec(repos)?)?;
    std::fs::rename(&tmp, dir.join(OVER_LIMIT_FILE))?;
    Ok(())
}

/// The repositories [`OVER_LIMIT_FILE`] in `dir` names; none without one.
pub fn read_over_limit(dir: &Path) -> Result<BTreeSet<RepoKey>> {
    match std::fs::read(dir.join(OVER_LIMIT_FILE)) {
        Ok(b) => serde_json::from_slice(&b).context(OVER_LIMIT_FILE),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e).context(OVER_LIMIT_FILE),
    }
}

/// The desired manifest and the repos it isolates.
#[derive(Debug, Clone)]
pub struct Desired {
    pub manifest: Manifest,
    pub isolated: Vec<Isolated>,
}

impl Desired {
    pub fn held(&self) -> usize {
        self.isolated.iter().filter(|i| i.held).count()
    }
    pub fn withheld(&self) -> usize {
        self.isolated.iter().filter(|i| !i.held).count()
    }
}

/// Commit → root tree, per object format. A commit's tree never changes,
/// so entries never go stale; the map is cleared when it grows past
/// [`TreeCache::MAX`].
#[derive(Debug, Default)]
pub struct TreeCache {
    map: HashMap<String, String>,
    /// Content no run takes for now.
    refused: HashMap<Refused, Refusal>,
    /// Repositories that took too long, by mirror. Whatever their content
    /// is now: finding out costs the whole time again.
    slow: HashMap<PathBuf, Slow>,
}

/// A repository that took too long.
#[derive(Debug, Clone)]
struct Slow {
    /// How often in a row.
    times: u32,
    until: Instant,
    /// What an update did when it ran out of time, not only a full build:
    /// it measured new content, or what is served as well.
    update: Option<Out>,
}

/// Longest wait after failures in a row **[T]**.
const LONGEST_WAIT: Duration = Duration::from_secs(24 * 3600);

/// `base` after the first failure, doubled after each other one in a row.
fn growing(base: Duration, failures: u32) -> Duration {
    base.saturating_mul(1u32 << failures.saturating_sub(1).min(16))
        .min(LONGEST_WAIT)
}

/// Why refused content is left alone, and how long.
#[derive(Debug, Clone)]
struct Refusal {
    cause: HoldCause,
    until: Instant,
    /// An update failed on it although it was served as it is: a run cannot
    /// carry it over either.
    served_too: bool,
}

impl Refusal {
    /// A full build takes what an overlay had no room for.
    fn passes(&self, full: bool) -> bool {
        full && self.cause == HoldCause::WaitsForRebuild
    }
}

/// Content an index run gave up on: its repository is isolated instead of
/// failing every later run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Refused {
    /// One root tree, whichever refs have it.
    Tree(PathBuf, String),
    /// All of a repository's root trees together: each can be listed, and
    /// something else in them (a file, a comparison) is over a limit.
    Entry(PathBuf, Vec<String>),
}

fn root_trees(e: &RepoEntry) -> Vec<String> {
    let mut t: Vec<String> = e.refs.iter().map(|r| r.root_tree.clone()).collect();
    t.sort_unstable();
    t.dedup();
    t
}

impl TreeCache {
    /// Entries kept before the cache starts over **[T]**.
    pub const MAX: usize = 1 << 20;
    /// How long refused content is left alone before it is tried again
    /// **[T]**: a time limit can pass on a less busy machine, and a try
    /// can cost the whole time limit.
    pub const REFUSED_FOR: Duration = Duration::from_secs(6 * 3600);
    /// How long a repository that took too long is left alone the first
    /// time **[T]**; twice as long after each other time in a row.
    pub const SLOW_FOR: Duration = Duration::from_secs(3600);

    /// The repository at `mirror` took too long, in a full build or, with
    /// `update`, in an update: how often in a row, and how long it is left
    /// alone.
    fn took_too_long(&mut self, mirror: &Path, update: Option<Out>) -> (u32, Duration) {
        let now = Instant::now();
        self.slow
            .retain(|m, s| m == mirror || now < s.until + LONGEST_WAIT);
        let times = self.slow.get(mirror).map_or(0, |s| s.times) + 1;
        let wait = growing(Self::SLOW_FOR, times);
        let s = Slow {
            times,
            until: now + wait,
            update,
        };
        self.slow.insert(mirror.to_path_buf(), s);
        (times, wait)
    }

    fn slow(&self, mirror: &Path) -> Option<&Slow> {
        self.slow.get(mirror).filter(|s| Instant::now() < s.until)
    }

    /// How long full builds leave the repository at `mirror` alone, if they
    /// do.
    fn slow_for(&self, mirror: &Path) -> Option<Duration> {
        let s = self.slow(mirror)?;
        Some(s.until.saturating_duration_since(Instant::now()))
    }

    /// A full build of `repos` ended.
    fn built(&mut self, repos: &[RepoEntry]) {
        for r in repos {
            self.slow.remove(&r.mirror_path);
        }
    }

    fn refusal(&self, e: &RepoEntry) -> Option<&Refusal> {
        if self.refused.is_empty() {
            return None;
        }
        let on = |r: Refused| self.refused.get(&r).filter(|r| Instant::now() < r.until);
        let trees = root_trees(e);
        trees
            .iter()
            .find_map(|t| on(Refused::Tree(e.mirror_path.clone(), t.clone())))
            .or_else(|| on(Refused::Entry(e.mirror_path.clone(), trees)))
    }

    /// Whether a run can carry the served entry `e` over. An update reads
    /// nothing of an unchanged entry from git, so it can, whatever a full
    /// build found; a full build reads all of it again.
    fn holds(&self, e: &RepoEntry, full: bool) -> bool {
        if let Some(s) = self.slow(&e.mirror_path)
            && (full || s.update == Some(Out::All))
        {
            return false;
        }
        self.refusal(e)
            .is_none_or(|r| r.passes(full) || !full && !r.served_too)
    }

    /// Why a run does not take the new content `e` for now, if it does not.
    /// `served`: something of the repository is served, and an update takes
    /// what is new although a full build could not take all.
    fn cause(&self, e: &RepoEntry, full: bool, served: bool) -> Option<&HoldCause> {
        if let Some(s) = self.slow(&e.mirror_path)
            && (full || !served || s.update.is_some())
        {
            return Some(&HoldCause::BuildTime);
        }
        let r = self.refusal(e)?;
        (!r.passes(full)).then_some(&r.cause)
    }

    fn refuse(&mut self, what: Refused, r: Refusal) {
        self.refused.retain(|_, r| Instant::now() < r.until);
        self.refused.insert(what, r);
    }

    fn get(&self, algo: HashAlgo, commit: &str) -> Option<&String> {
        self.map.get(&format!("{}:{commit}", algo.as_str()))
    }

    fn put(&mut self, algo: HashAlgo, commit: String, tree: String) {
        if self.map.len() >= Self::MAX {
            self.map.clear();
        }
        self.map.insert(format!("{}:{commit}", algo.as_str()), tree);
    }
}

/// What a run leaves out of a repository, the least first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Out {
    /// What is new, where it needs room in an overlay.
    Updates,
    /// What is new: it is held at what is served.
    New,
    /// What is served too, where a full build would have to read it.
    FullBuilds,
    /// All of it.
    All,
}

/// The repositories a run has given up on so far, by mirror. Unlike the
/// refusals of [`TreeCache`], these last as long as the run does and hold
/// for any content: each failed attempt adds to them, so a run ends.
#[derive(Debug, Default)]
struct LeftOut(BTreeMap<PathBuf, (Out, HoldCause)>);

impl LeftOut {
    /// Leave out `out` of the repository at `mirror`: false when the run
    /// did so before, and another attempt would be the same again.
    fn add(&mut self, mirror: &Path, out: Out, cause: HoldCause) -> bool {
        if self.0.get(mirror).is_some_and(|(o, _)| *o >= out) {
            return false;
        }
        self.0.insert(mirror.to_path_buf(), (out, cause));
        true
    }

    /// Why what is new of `mirror` is left out, if it is.
    fn cause(&self, mirror: &Path, full: bool) -> Option<&HoldCause> {
        let (out, cause) = self.0.get(mirror)?;
        (*out > Out::Updates || !full).then_some(cause)
    }

    /// Whether the run still carries over what is served of `mirror`.
    fn holds(&self, mirror: &Path, full: bool) -> bool {
        match self.0.get(mirror) {
            Some((Out::All, _)) => false,
            Some((Out::FullBuilds, _)) => !full,
            Some((Out::Updates | Out::New, _)) | None => true,
        }
    }
}

/// One store read: every repository and its tips.
type StoreView = [(RepoRecord, BTreeMap<String, RefTip>)];

/// One [`Indexer::run_once`].
struct Run {
    /// Read once, so that pushes during the run cannot prolong it: they
    /// wake the next one.
    view: Vec<(RepoRecord, BTreeMap<String, RefTip>)>,
    left_out: LeftOut,
    /// The mirror of the repository whose changes do not fit an overlay:
    /// the run makes a full build for it.
    rebuild_for: Option<PathBuf>,
}

/// What the last attempt of a run was to index, and what was served then.
#[derive(Debug, Default)]
struct Tried {
    /// It was a full build: then its manifest left out what a full build
    /// cannot read.
    full: bool,
    manifest: Vec<RepoEntry>,
    served: Vec<RepoEntry>,
}

/// The root trees of `commits` in the mirror at `dir`, through one hardened
/// `cat-file --batch-check` process. Any commit that does not resolve to a
/// tree fails the whole call (the repo is then held).
fn read_trees(repo: &GitRepo, commits: &[String]) -> Result<Vec<String>> {
    if commits.is_empty() {
        return Ok(Vec::new());
    }
    let mut cmd = repo.command();
    cmd.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
    let mut input = String::new();
    for c in commits {
        input.push_str(c);
        input.push_str("^{tree}\n");
    }
    let out = repo
        .output(&mut cmd, Some(input.into_bytes()))
        .context("git cat-file")?;
    ensure!(out.status.success(), "git cat-file failed ({})", out.status);
    let mut trees = Vec::with_capacity(commits.len());
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split(' ');
        match (it.next(), it.next(), it.next()) {
            (Some(oid), Some("tree"), None) => trees.push(oid.to_string()),
            _ => bail!("tree of a stored tip does not resolve: {line:?}"),
        }
    }
    ensure!(
        trees.len() == commits.len(),
        "git cat-file answered {} of {} lines",
        trees.len(),
        commits.len()
    );
    Ok(trees)
}

fn indexable_state(s: RepoState) -> bool {
    // Visibility is enforced per request, so unsynced and suspended repos
    // stay indexed (dropping them would flap the index on every permission
    // blip); `gone` is left out, which purges it.
    matches!(
        s,
        RepoState::Active | RepoState::Quarantined | RepoState::Unsynced | RepoState::Suspended
    )
}

/// Is a repo with these stored branch and tag names held for its default
/// branch? The one predicate the indexer holds by and the serve role
/// discloses by (D37: the `repo_held` state), so the two cannot diverge.
/// `None` when nothing holds it for its default (or it has no branch or
/// tag, which is no entry rather than a hold).
pub fn default_hold<'a>(
    default_branch: Option<&str>,
    branch_and_tag_names: impl IntoIterator<Item = &'a str>,
) -> Option<HoldCause> {
    let mut names = branch_and_tag_names.into_iter().peekable();
    names.peek()?;
    let Some(d) = default_branch else {
        return Some(HoldCause::UnknownDefaultBranch);
    };
    if names.any(|n| n == d) {
        None
    } else {
        Some(HoldCause::DefaultBranchNotAmongRefs)
    }
}

/// One repo's entry from its stored tips, or why it cannot have one.
fn repo_entry(
    rec: &RepoRecord,
    tips: &BTreeMap<String, RefTip>,
    mirrors_root: &Path,
    cache: &mut TreeCache,
) -> Result<Option<RepoEntry>, HoldCause> {
    // Branches and tags only (`refs/meta/*` and anything else stays out).
    let refs: Vec<(&String, &RefTip)> = tips
        .iter()
        .filter(|(n, _)| n.starts_with("refs/heads/") || n.starts_with("refs/tags/"))
        .collect();
    if refs.is_empty() {
        return Ok(None);
    }
    if let Some(c) = default_hold(
        rec.default_branch.as_deref(),
        refs.iter().map(|(n, _)| n.as_str()),
    ) {
        return Err(c);
    }
    let default_branch = rec
        .default_branch
        .clone()
        .ok_or(HoldCause::UnknownDefaultBranch)?;
    // E3: the mirror path is derived from the key, never canonicalized,
    // and its marker must name the key.
    let mirror = mirror_dir(mirrors_root, &rec.key);
    if marker_repo_key(&mirror).as_ref() != Some(&rec.key) {
        return Err(HoldCause::MirrorUnbound);
    }
    let git = GitRepo::open(&mirror).map_err(|e| HoldCause::TreeRead(e.to_string()))?;
    let algo = git.hash_algo();
    let commits: Vec<String> = refs
        .iter()
        .map(|(_, t)| t.peeled.as_ref().unwrap_or(&t.oid).as_str().to_string())
        .collect();
    let missing: Vec<String> = commits
        .iter()
        .filter(|c| cache.get(algo, c).is_none())
        .cloned()
        .collect();
    if !missing.is_empty() {
        let trees = read_trees(&git, &missing).map_err(|e| HoldCause::TreeRead(e.to_string()))?;
        for (c, t) in missing.into_iter().zip(trees) {
            cache.put(algo, c, t);
        }
    }
    let entries = refs
        .iter()
        .zip(&commits)
        .map(|((n, _), c)| RefEntry {
            name: (*n).clone(),
            commit: c.clone(),
            root_tree: cache.get(algo, c).cloned().unwrap_or_default(),
        })
        .collect();
    let entry = RepoEntry {
        repo_id: rec.repo_id.clone(),
        host: rec.key.host.as_str().to_string(),
        clone_url: rec.clone_url.clone(),
        mirror_path: mirror,
        hash_algo: algo,
        default_branch,
        refs: entries,
    };
    Ok(Some(entry))
}

/// One repo's entry, nothing to index, or why it is isolated.
type EntryResult = Result<Option<RepoEntry>, HoldCause>;

/// Whether a served entry's `mirror` is the key's mirror `want`
/// (`mirror_dir(mirrors_root, key)`): the same path, or, after the data
/// directory moved, a path ending in the same components below the
/// mirrors root (`<host>/<key hash>.git`, unique per key). Never
/// canonicalized.
fn same_mirror(mirror: &Path, want: &Path, mirrors_root: &Path) -> bool {
    mirror == want
        || want
            .strip_prefix(mirrors_root)
            .is_ok_and(|rel| rel.components().count() > 0 && mirror.ends_with(rel))
}

/// The desired manifest (design §3.3) of an update: a pure function of one
/// store read (`view`), the served manifest (`served`, for held repos) and
/// the tree cache.
pub fn desired_manifest(
    view: &[(RepoRecord, BTreeMap<String, RefTip>)],
    mirrors_root: &Path,
    served: Option<&Manifest>,
    cache: &mut TreeCache,
) -> Desired {
    let none = LeftOut::default();
    desired_for(view, mirrors_root, served, cache, &none, false)
}

/// [`desired_manifest`] without what is `left_out`; `full`: for a full
/// build, which leaves out a held repository it could not read.
fn desired_for(
    view: &StoreView,
    mirrors_root: &Path,
    served: Option<&Manifest>,
    cache: &mut TreeCache,
    left_out: &LeftOut,
    full: bool,
) -> Desired {
    let mut isolated = Vec::new();
    let mut by_id: BTreeMap<String, Vec<(&RepoRecord, EntryResult)>> = BTreeMap::new();
    for (rec, tips) in view {
        if !indexable_state(rec.state) {
            continue;
        }
        let e = repo_entry(rec, tips, mirrors_root, cache).and_then(|e| {
            let Some(entry) = &e else { return Ok(e) };
            let served = served.is_some_and(|m| m.repo(&entry.repo_id).is_some());
            let now = left_out.cause(&entry.mirror_path, full);
            match now.or_else(|| cache.cause(entry, full, served)) {
                Some(c) => Err(c.clone()),
                None => Ok(e),
            }
        });
        by_id.entry(rec.repo_id.clone()).or_default().push((rec, e));
    }
    let mut repos = Vec::new();
    for (id, group) in by_id {
        let dup = group.len() > 1;
        for (rec, e) in group {
            let cause = match e {
                Ok(None) => continue,
                Ok(Some(entry)) if !dup => {
                    repos.push(entry);
                    continue;
                }
                Ok(Some(_)) => HoldCause::DuplicateRepoId,
                Err(c) => c,
            };
            // Held only when the served entry is this very key's (bound by
            // its mirror path, E3). The path is compared below the mirrors
            // root, so a data directory that moved (or was restored at
            // another path) still holds the entry; it is re-rooted at the
            // key's path here, and visibility re-checks the marker there.
            let want = mirror_dir(mirrors_root, &rec.key);
            let prev = served.and_then(|m| {
                m.repos
                    .iter()
                    .find(|r| r.repo_id == id && same_mirror(&r.mirror_path, &want, mirrors_root))
            });
            let prev = prev.cloned().map(|mut p| {
                p.mirror_path = want;
                p
            });
            // Held at its last good content, unless this very run would
            // fail on that too: then it is withheld, so that the others
            // are indexed.
            let held = match prev {
                Some(p)
                    if !repos.iter().any(|r: &RepoEntry| r.repo_id == id)
                        && left_out.holds(&p.mirror_path, full)
                        && cache.holds(&p, full) =>
                {
                    repos.push(p);
                    true
                }
                _ => false,
            };
            isolated.push(Isolated {
                key: rec.key.clone(),
                repo_id: id.clone(),
                cause,
                held,
            });
        }
    }
    let mut manifest = Manifest {
        format_version: MANIFEST_FORMAT_VERSION,
        tier: TIER.into(),
        repos,
    };
    manifest.sort();
    Desired { manifest, isolated }
}

// ---------------------------------------------------------- compaction

/// When to compact (design §3.4) **[T]**.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactPolicy {
    /// Overlay docs over base docs.
    pub overlay_doc_ratio: f64,
    /// Overlay bytes over base bytes.
    pub overlay_byte_ratio: f64,
    /// Last update time over last full build time.
    pub update_cost_ratio: f64,
    /// Least time between compactions.
    pub min_interval: Duration,
    /// Free space needed above the floor, as a multiple of the base size.
    pub headroom: f64,
}

impl Default for CompactPolicy {
    fn default() -> Self {
        CompactPolicy {
            overlay_doc_ratio: 0.05,
            overlay_byte_ratio: 0.10,
            update_cost_ratio: 0.25,
            min_interval: Duration::from_secs(3600),
            headroom: 1.2,
        }
    }
}

/// What the compaction decision looks at.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CompactInputs {
    pub base_docs: u64,
    pub overlay_docs: u64,
    pub base_bytes: u64,
    pub overlay_bytes: u64,
    pub last_update: Option<Duration>,
    pub last_full_build: Option<Duration>,
    /// Time since the last compaction (or since start).
    pub since_compact: Duration,
    /// Free bytes on the index filesystem, and the floor.
    pub free_bytes: Option<u64>,
    pub floor_bytes: u64,
    /// Nav is enabled and the current generation is nav-unavailable under
    /// the configured scheme (the re-enable path, nav design §6.5).
    pub nav_unavailable: bool,
    /// The base predates per-document checksums (format 5/6): it is served
    /// unchecked until a compaction rewrites it (lane index-robust D1).
    pub unchecked_base: bool,
    /// The last update found a doc that failed its checksum (disk
    /// corruption): compact, rebuilding the base from the mirrors.
    pub corrupt_seen: bool,
}

/// Why a compaction runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactReason {
    OverlayDocs,
    OverlayBytes,
    UpdateCost,
    /// Nav is enabled and the current generation lacks it: a first build
    /// whose workers could not start, a new nav scheme (an upgrade), a
    /// limit change (nav design §6.5).
    NavUnavailable,
    /// The base has no per-document checksums (an index from before
    /// format 7/8): compacted once, on the first run after the upgrade.
    UncheckedBase,
    /// An update read a doc that failed its checksum: the corruption may
    /// reach the base too, which only a compaction rewrites.
    CorruptContent,
    /// The configured content rules (`[index] max_content_bytes`) differ
    /// from the served base's: a full rebuild under the configured rules,
    /// while the old generation keeps serving under its own (D42; an
    /// upgrade to the 2 MiB default does this once).
    ContentRules,
    /// The changes of an update do not fit an overlay
    /// ([`lanternfish_index::limits::OverlayFull`]).
    OverlayFull,
}

impl CompactReason {
    pub fn as_str(self) -> &'static str {
        match self {
            CompactReason::OverlayDocs => "overlay_docs",
            CompactReason::OverlayBytes => "overlay_bytes",
            CompactReason::UpdateCost => "update_cost",
            CompactReason::NavUnavailable => "nav_unavailable",
            CompactReason::UncheckedBase => "unchecked_base",
            CompactReason::CorruptContent => "corrupt_content",
            CompactReason::ContentRules => "content_rules",
            CompactReason::OverlayFull => "overlay_full",
        }
    }
}

/// The compaction decision, a pure function (design §3.4).
pub fn should_compact(p: &CompactPolicy, x: &CompactInputs) -> Option<CompactReason> {
    let has_overlay = x.overlay_docs != 0 || x.overlay_bytes != 0;
    let repair = x.corrupt_seen || x.unchecked_base;
    if !has_overlay && !x.nav_unavailable && !repair {
        return None;
    }
    if x.since_compact < p.min_interval {
        return None;
    }
    // Disk headroom: the rebuild writes a new base next to the old one.
    let need = x
        .floor_bytes
        .saturating_add((x.base_bytes as f64 * p.headroom) as u64);
    if x.free_bytes.is_none_or(|f| f < need) {
        return None;
    }
    if x.corrupt_seen {
        return Some(CompactReason::CorruptContent);
    }
    if x.unchecked_base {
        return Some(CompactReason::UncheckedBase);
    }
    if !has_overlay {
        // Only the nav re-enable fires without an overlay.
        return Some(CompactReason::NavUnavailable);
    }
    let over = |a: u64, b: u64, r: f64| (a as f64) > r * (b as f64);
    if over(x.overlay_docs, x.base_docs, p.overlay_doc_ratio) {
        return Some(CompactReason::OverlayDocs);
    }
    if over(x.overlay_bytes, x.base_bytes, p.overlay_byte_ratio) {
        return Some(CompactReason::OverlayBytes);
    }
    if let (Some(u), Some(f)) = (x.last_update, x.last_full_build)
        && u.as_secs_f64() > p.update_cost_ratio * f.as_secs_f64()
    {
        return Some(CompactReason::UpdateCost);
    }
    x.nav_unavailable.then_some(CompactReason::NavUnavailable)
}

/// A segment's nav file, SCIP table or prepared file: never a compaction
/// input, so the policy is the same with either on or off (nav design §7.6,
/// A10).
fn is_sidecar(e: &std::fs::DirEntry) -> bool {
    let n = e.file_name();
    n == NAV_FILE || n == NAV_TMP_FILE || n.to_str().is_some_and(is_segment_file)
}

fn dir_bytes(p: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| !is_sidecar(e))
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_bytes(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

/// Bytes of the base segment (`.` counts the top-level files only).
fn base_bytes(dir: &Path, rec: &SnapshotRecord) -> u64 {
    if rec.base.dir == snapshot::BASE_IN_PLACE {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_file()) && !is_sidecar(e))
                    .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
                    .sum()
            })
            .unwrap_or(0)
    } else {
        dir_bytes(&dir.join(&rec.base.dir))
    }
}

/// The room that a build of the generation `rec` is reckoned to need: what a
/// compaction and a rebuild must have above the disk floor before they run
/// ([`CompactPolicy::headroom`] times the base). A base without a byte is one
/// that could not be read, and no room is enough for it.
pub(crate) fn build_room(dir: &Path, rec: &SnapshotRecord, headroom: f64) -> u64 {
    match base_bytes(dir, rec) {
        0 => u64::MAX,
        base => (base as f64 * headroom) as u64,
    }
}

/// What must be free below the disk floor, besides the bytes of the overlay that
/// serves, before another one is written that only takes precise data away
/// **[T]**. The new one is made beside the old and is about as large; this is
/// for what it has more, its manifest copy and the file system's own needs.
pub const SCIP_OVERLAY_MARGIN: u64 = 64 << 20;

/// The room that an update to what is served needs: the bytes of the served
/// overlay, if there is one, and [`SCIP_OVERLAY_MARGIN`]. A prepared file is a
/// link and takes none.
fn overlay_room(dir: &Path, rec: &SnapshotRecord) -> Result<u64> {
    let mut bytes = SCIP_OVERLAY_MARGIN;
    if let Some(overlay) = &rec.overlay {
        for e in std::fs::read_dir(dir.join(&overlay.dir))? {
            let e = e?;
            let name = e.file_name();
            let is_link = name != TABLE_FILE && name.to_str().is_some_and(is_segment_file);
            if !is_link {
                bytes = bytes.saturating_add(e.metadata()?.len());
            }
        }
    }
    Ok(bytes)
}

/// Free bytes on the filesystem holding `p` (`statvfs`).
/// Test-only (`lanternfish-index`'s `test-seams` builds, which warn at
/// start): the free bytes [`free_bytes`] reports, instead of `df`. Lets a
/// binary test defer a headroom-gated rebuild (review M2).
pub const TEST_FREE_BYTES_ENV: &str = "LANTERNFISH_TEST_FREE_BYTES";

/// Test-only, like [`TEST_FREE_BYTES_ENV`]: a file holding the free bytes,
/// read again at every measurement, so a binary test can free space under
/// a running daemon (R158). Takes precedence over the plain variable.
pub const TEST_FREE_BYTES_FILE_ENV: &str = "LANTERNFISH_TEST_FREE_BYTES_FILE";

pub fn free_bytes(p: &Path) -> Option<u64> {
    if lanternfish_index::update::TEST_SEAMS {
        if let Some(f) = std::env::var_os(TEST_FREE_BYTES_FILE_ENV) {
            return std::fs::read_to_string(f)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok());
        }
        if let Some(v) = std::env::var(TEST_FREE_BYTES_ENV)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            return Some(v);
        }
    }
    let out = std::process::Command::new("/bin/df")
        .arg("-Pk")
        .arg(p)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().nth(1)?;
    let avail_kb: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
    Some(avail_kb.saturating_mul(1024))
}

// --------------------------------------------------------------- runner

/// Indexer settings.
#[derive(Debug, Clone)]
pub struct IndexerConfig {
    pub index_dir: PathBuf,
    pub mirrors_root: PathBuf,
    /// Quiet time after the last wake-up before a run **[T]**.
    pub debounce: Duration,
    /// Longest wait after the first un-indexed wake-up **[T]**.
    pub max_delay: Duration,
    /// Unconditional run period, the level-triggered backstop **[T]**.
    pub resync: Duration,
    /// Skip runs when the index filesystem has less free space **[T]**.
    pub disk_floor_bytes: u64,
    pub compact: CompactPolicy,
    /// What a run takes from one repository, and an overlay from all.
    pub limits: IndexLimits,
    /// Postings memory budget for builds (`None`: the index default).
    pub memory_budget: Option<usize>,
    /// What to do with an index of another format (TM-G14).
    pub on_format_mismatch: crate::config::FormatMismatch,
    /// Nav sidecar builds (`[index.nav] enabled`), parsed by this
    /// executable's `__nav-worker` (`None`: nav off).
    pub nav: Option<NavBuild>,
    /// The skip rules every build, update and compaction classifies with
    /// (`[index] max_content_bytes`; docs/design/content-rules.md §2).
    pub rules: lanternfish_core::SkipRules,
}

/// The nav build of `[index.nav]`, or `None` when nav is off. The worker
/// is this executable re-run as `__nav-worker` (nav design §5). When the
/// executable's path is unknown the program is empty, so every pool start
/// fails as a spawn failure: an infrastructure failure, never a PATH
/// lookup of some other binary.
pub fn nav_build(n: Option<&crate::config::NavConfig>) -> Option<NavBuild> {
    let n = n.filter(|n| n.enabled)?;
    let mut w = WorkerConfig::new(WorkerCommand {
        program: std::env::current_exe().unwrap_or_default(),
        args: vec!["__nav-worker".into()],
    });
    if let Some(k) = n.workers {
        w.workers = k;
    }
    if let Some(ms) = n.timeout_ms {
        w.backstop = Duration::from_millis(ms);
        w.cpu_secs = lanternfish_nav::supervisor::cpu_ceiling(w.backstop, w.recycle_after);
    }
    if let Some(mb) = n.worker_memory_mb {
        w.memory_bytes = mb.saturating_mul(1 << 20);
    }
    let mut limits = NavLimits::default();
    if let Some(v) = n.max_file_bytes {
        limits.max_file_bytes = v;
    }
    if let Some(v) = n.max_line_bytes {
        limits.max_line_bytes = v;
    }
    if let Some(v) = n.max_nesting {
        limits.max_nesting = v;
    }
    Some(NavBuild {
        limits,
        backend: ParseBackend::Worker(w),
    })
}

impl IndexerConfig {
    pub fn from_config(cfg: &Config) -> Self {
        let i = cfg.index.clone().unwrap_or(crate::config::IndexConfig {
            debounce_ms: None,
            max_delay_s: None,
            resync_s: None,
            disk_floor_gb: None,
            compact: None,
            on_format_mismatch: None,
            nav: None,
            scrub: None,
            content_verify: None,
            max_content_bytes: None,
            always_index_content: Vec::new(),
            never_index_content: Vec::new(),
        });
        let d = CompactPolicy::default();
        let c = i.compact.as_ref();
        IndexerConfig {
            index_dir: cfg.index_dir(),
            mirrors_root: cfg.mirrors_root(),
            debounce: Duration::from_millis(i.debounce_ms.unwrap_or(2000)),
            max_delay: Duration::from_secs(i.max_delay_s.unwrap_or(10)),
            resync: Duration::from_secs(i.resync_s.unwrap_or(300)),
            disk_floor_bytes: i
                .disk_floor_gb
                .unwrap_or(DEFAULT_DISK_FLOOR_GB)
                .saturating_mul(1 << 30),
            compact: CompactPolicy {
                overlay_doc_ratio: c
                    .and_then(|c| c.overlay_doc_ratio)
                    .unwrap_or(d.overlay_doc_ratio),
                overlay_byte_ratio: c
                    .and_then(|c| c.overlay_byte_ratio)
                    .unwrap_or(d.overlay_byte_ratio),
                update_cost_ratio: c
                    .and_then(|c| c.update_cost_ratio)
                    .unwrap_or(d.update_cost_ratio),
                min_interval: c
                    .and_then(|c| c.min_interval_s)
                    .map_or(d.min_interval, Duration::from_secs),
                headroom: d.headroom,
            },
            limits: IndexLimits::default(),
            memory_budget: None,
            on_format_mismatch: i.on_format_mismatch.unwrap_or_default(),
            nav: nav_build(i.nav.as_ref()),
            // Every `Config` is validated when parsed, so this never fails;
            // if it did, nothing is built under rules nobody configured.
            rules: cfg
                .content_rules()
                .expect("index.max_content_bytes is checked by Config::validate"),
        }
    }
}

/// How a run wrote the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    /// The first generation of an empty directory.
    Built,
    Updated,
    /// Updated, then compacted at the same manifest.
    Compacted(CompactReason),
}

impl RunKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RunKind::Built => "built",
            RunKind::Updated => "updated",
            RunKind::Compacted(_) => "compacted",
        }
    }
}

/// What one run did.
#[derive(Debug, Clone, PartialEq)]
pub enum RunOutcome {
    /// `CURRENT` already answers for the desired manifest.
    Unchanged { generation: u64, held: usize },
    /// A new generation is published.
    Published {
        generation: u64,
        kind: RunKind,
        refs: usize,
        held: usize,
        withheld: usize,
        elapsed: Duration,
    },
    /// The disk floor refused the run; the old generation keeps serving.
    DiskFloor { free_bytes: Option<u64> },
    /// The nav worker pool could not run during an update or compaction
    /// of a nav-available generation: nothing was published by that step,
    /// the old generation keeps serving, and the next cycle retries
    /// (nav design §5, O20(a)). Reported like the disk floor.
    NavInfra { error: String },
}

/// Whether `e` is a lock held by another holder (`LeaseError::Held`): the
/// publish lock a reader holds while resolving `CURRENT`, or the writer
/// lock of another writer. Transient, never a fault of the run.
pub fn is_lock_busy(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<lanternfish_core::LeaseError>(),
            Some(lanternfish_core::LeaseError::Held { .. })
        )
    })
}

/// The mirror git could not read within its limits, and the limit, if that
/// is what `e` is.
fn git_limit(e: &anyhow::Error) -> Option<(PathBuf, LimitKind)> {
    e.chain().find_map(|c| match c.downcast_ref() {
        Some(lanternfish_core::Error::GitLimit { git_dir, kind }) => {
            Some((git_dir.clone()?, *kind))
        }
        _ => None,
    })
}

/// How long to look for the one tree that is over a limit **[T]**.
const FIND_TREE: Duration = Duration::from_secs(60);

/// Whether `e` is a nav pool infrastructure failure (nav design §5).
pub fn is_nav_infra(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|c| c.downcast_ref::<NavInfraError>().is_some())
}

/// `(repo_id, refs)` of every repository in `m`.
fn served_of(m: &Manifest) -> Vec<(String, usize)> {
    m.repos
        .iter()
        .map(|r| (r.repo_id.clone(), r.refs.len()))
        .collect()
}

/// The suffix of the marker file beside the index directory that records
/// the `<dir>.old-*` names [`Indexer::move_aside`] moved the index to: one
/// per line, a bare name for one [`Indexer::remove_moved_aside`] removes
/// after a publish (R67 L4), `kept<TAB><name>` for the one kept for the
/// operator (at most one: a new kept directory replaces it), and
/// `superseded<TAB><name>` for a previous kept one being replaced.
pub const MOVED_ASIDE_SUFFIX: &str = ".moved-aside";

const KEPT_TAG: &str = "kept\t";
/// The form written before the tab separator; still read.
const KEPT_TAG_OLD: &str = "kept ";
const SUPERSEDED_TAG: &str = "superseded\t";

fn moved_aside_marker(dir: &Path) -> Option<PathBuf> {
    let name = dir.file_name()?.to_string_lossy().into_owned();
    Some(dir.with_file_name(format!("{name}{MOVED_ASIDE_SUFFIX}")))
}

/// The prefix every recorded name has: `<index dir name>.old-`.
fn old_prefix(dir: &Path) -> Option<String> {
    Some(format!("{}.old-", dir.file_name()?.to_string_lossy()))
}

/// What the marker records.
#[derive(Debug, Default, PartialEq, Eq)]
struct Marker {
    /// Names removed after the next publish.
    remove: Vec<String>,
    /// The name kept for the operator, if any.
    kept: Option<String>,
    /// Previous kept names being replaced: removed before the index moves
    /// (a kept rebuild), else after the next publish.
    superseded: Vec<String>,
}

/// Parse a marker. A line is tagged only when what follows its tag is a
/// recorded name (`prefix`), so an index directory whose own name starts
/// like a tag (`kept x`) never misparses: its bare names start with the
/// prefix itself.
fn parse_marker(text: &str, prefix: &str) -> Marker {
    let mut m = Marker::default();
    for l in text.lines().filter(|l| !l.is_empty()) {
        let tagged = |tag: &str| l.strip_prefix(tag).filter(|r| r.starts_with(prefix));
        if let Some(k) = tagged(KEPT_TAG).or_else(|| tagged(KEPT_TAG_OLD)) {
            m.kept = Some(k.to_owned());
        } else if let Some(k) = tagged(SUPERSEDED_TAG) {
            m.superseded.push(k.to_owned());
        } else {
            m.remove.push(l.to_owned());
        }
    }
    m
}

fn read_marker(marker: &Path, prefix: &str) -> Marker {
    std::fs::read_to_string(marker).map_or_else(|_| Marker::default(), |t| parse_marker(&t, prefix))
}

fn marker_text(m: &Marker) -> String {
    let mut text = String::new();
    for n in &m.remove {
        text.push_str(n);
        text.push('\n');
    }
    for n in &m.superseded {
        text.push_str(SUPERSEDED_TAG);
        text.push_str(n);
        text.push('\n');
    }
    if let Some(k) = &m.kept {
        text.push_str(KEPT_TAG);
        text.push_str(k);
        text.push('\n');
    }
    text
}

/// Write the marker durably (temp file, fsync, rename, fsync the parent);
/// an empty one is removed.
fn write_marker(marker: &Path, m: &Marker) -> Result<()> {
    if m.remove.is_empty() && m.kept.is_none() && m.superseded.is_empty() {
        return match std::fs::remove_file(marker) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("removing {}", marker.display()))
            }
            _ => Ok(()),
        };
    }
    let mut tmp = marker.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let text = marker_text(m);
    let f = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, marker)?;
        if let Some(p) = marker.parent() {
            std::fs::File::open(p)?.sync_all()?;
        }
        Ok(())
    })();
    f.with_context(|| format!("writing {}", marker.display()))
}

/// The path of a name the marker records, if it is one this daemon writes
/// (the `<dir>.old-` prefix, no separator) and exists; never a symlink's
/// target.
fn recorded_path(dir: &Path, n: &str) -> Option<(PathBuf, std::fs::Metadata)> {
    let parent = dir.parent()?;
    let prefix = format!("{}.old-", dir.file_name()?.to_string_lossy());
    if !n.starts_with(&prefix) || n.contains(['/', '\\']) || n.contains("..") {
        return None;
    }
    let p = parent.join(n);
    let meta = std::fs::symlink_metadata(&p).ok()?;
    Some((p, meta))
}

fn remove_path(p: &Path, meta: &std::fs::Metadata) -> std::io::Result<()> {
    if meta.is_dir() {
        std::fs::remove_dir_all(p)
    } else {
        std::fs::remove_file(p)
    }
}

/// What [`Indexer::move_aside`] did.
#[derive(Debug)]
pub struct MovedAside {
    /// Where the index directory went.
    pub to: PathBuf,
    /// With `keep`: the previous kept directory this one replaced (removed
    /// before the move; a failed removal refuses the move instead).
    pub replaced: Option<PathBuf>,
}

/// Whether `e` is the index's refusal of an index another release or
/// builder wrote ([`lanternfish_index::refusal::NeedsRebuild`], R67): matched
/// by type, never by text, so every refusal site is caught and no other
/// error that mentions a rebuild is (`refusal.rs` has the split between
/// such a refusal and damage, which stays fatal). The daemon reads no
/// format bytes itself.
pub fn is_format_mismatch(e: &anyhow::Error) -> bool {
    lanternfish_index::refusal::needs_rebuild(e).is_some()
}

/// A [`Indexer::move_aside`] fault (test seam): `Err` at a step.
pub type MoveFault = dyn Fn(&'static str) -> Result<()> + Send + Sync;

/// Free-space probe (injected in tests).
pub type FreeSpace = dyn Fn(&Path) -> Option<u64> + Send + Sync;

/// The index writer of one directory. Not `Sync`: one thread runs it.
pub struct Indexer {
    pub cfg: IndexerConfig,
    cache: TreeCache,
    tried: Tried,
    free: Box<FreeSpace>,
    started: Instant,
    last_compact: Option<Instant>,
    last_update: Option<Duration>,
    last_full_build: Option<Duration>,
    /// The nav re-enable slot's anchor: daemon start, or the end of the
    /// first build. Never moved by a run a ref change triggered, so the
    /// slots are environmental (nav design §18.6).
    nav_anchor: Instant,
    /// The next re-enable slot after a slot attempt left nav off (`None`:
    /// `nav_anchor + min_interval`).
    nav_next_slot: Option<Instant>,
    /// The last run saw nav enabled and the generation nav-unavailable.
    nav_pending: bool,
    /// The last update re-read docs that failed their checksum, or the
    /// serve role's scrub found one ([`Indexer::note_corrupt_content`]);
    /// cleared by a compaction ([`CompactReason::CorruptContent`]).
    corrupt_seen: bool,
    /// The rules the current base was built under, by base directory
    /// (read once per base, not every run).
    base_rules: Option<(String, lanternfish_core::SkipRules)>,
    /// The serve role's failure count at the last
    /// [`Indexer::note_serve_failures`].
    serve_failures_seen: u64,
    /// Failed repair compactions in a row (`CorruptContent` or
    /// `UncheckedBase`); reset by a successful compaction.
    repair_failures: u32,
    /// No repair compaction before this (backoff after a failure). The
    /// need (`corrupt_seen`) is kept, never forgotten.
    repair_retry_at: Option<Instant>,
    /// The last repair-deferred reason logged (logged again only when it
    /// changes).
    repair_deferred: Option<&'static str>,
    /// Compactions in a row that a repository over a limit stopped, and no
    /// other one before this.
    over_limit_failures: u32,
    over_limit_until: Option<Instant>,
    /// Failed content-rules rebuilds in a row; reset when the served
    /// rules match the configured ones again.
    rules_failures: u32,
    /// No content-rules rebuild before this (backoff after a failure).
    rules_retry_at: Option<Instant>,
    /// Why the content-rules rebuild is deferred now (`disk_headroom`,
    /// `backoff_after_failure` or `lock_busy`), or `None`: operator signal (/readyz
    /// `content_rules`), logged once per change (review M2).
    rules_deferred: Option<&'static str>,
    /// A slot compaction ran at the served manifest while a newer one was
    /// desired: the loop must run again for the update.
    rerun: bool,
    /// Repos isolated by the last run (operator signal).
    pub last_isolated: Vec<Isolated>,
    /// Test seam ([`Indexer::set_move_aside_fault`]).
    move_fault: Option<Box<MoveFault>>,
    /// `(repo_id, refs)` of the manifest the last run left served (its
    /// own on `Published`, `CURRENT`'s on `Unchanged`); empty before the
    /// first such run.
    pub last_served: Vec<(String, usize)>,
    /// Phase hook, for logs and kill tests: called with `"build"`,
    /// `"update"` or `"compact"` right before that write starts.
    pub on_phase: Option<Box<dyn Fn(&'static str) + Send>>,
}

impl std::fmt::Debug for Indexer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Indexer")
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

impl Indexer {
    pub fn new(cfg: IndexerConfig) -> Self {
        Self::with_free_space(cfg, Box::new(free_bytes))
    }

    /// Free bytes on the index volume now, as the disk floor measures them.
    pub fn free_now(&self) -> Option<u64> {
        (self.free)(&self.cfg.index_dir)
    }

    pub fn with_free_space(cfg: IndexerConfig, free: Box<FreeSpace>) -> Self {
        let started = Instant::now();
        Indexer {
            cfg,
            cache: TreeCache::default(),
            tried: Tried::default(),
            free,
            started,
            last_compact: None,
            last_update: None,
            last_full_build: None,
            nav_anchor: started,
            nav_next_slot: None,
            nav_pending: false,
            corrupt_seen: false,
            base_rules: None,
            serve_failures_seen: 0,
            repair_failures: 0,
            repair_retry_at: None,
            repair_deferred: None,
            over_limit_failures: 0,
            over_limit_until: None,
            rules_failures: 0,
            rules_retry_at: None,
            rules_deferred: None,
            rerun: false,
            last_isolated: Vec::new(),
            move_fault: None,
            last_served: Vec::new(),
            on_phase: None,
        }
    }

    fn phase(&self, p: &'static str) {
        if let Some(f) = &self.on_phase {
            f(p);
        }
    }

    /// The manifest the index should answer for now.
    pub fn desired(&mut self, store: &Store) -> Result<(Desired, Option<SnapshotRecord>)> {
        let view = store.index_view().context("reading the store")?;
        let (d, cur, _) = self.desired_and_served(&view, &LeftOut::default(), false)?;
        Ok((d, cur))
    }

    /// [`Indexer::desired`], with the served generation's manifest copy
    /// (`None` without a generation, or for one written before copies);
    /// `full`: for a full build ([`desired_for`]).
    fn desired_and_served(
        &mut self,
        view: &StoreView,
        left_out: &LeftOut,
        full: bool,
    ) -> Result<(Desired, Option<SnapshotRecord>, Option<Manifest>)> {
        let dir = &self.cfg.index_dir;
        let cur = snapshot::read_record(dir)?;
        let served = match &cur {
            Some(rec) => snapshot::read_manifest_copy(dir, rec)?,
            None => None,
        };
        let d = desired_for(
            view,
            &self.cfg.mirrors_root,
            served.as_ref(),
            &mut self.cache,
            left_out,
            full,
        );
        Ok((d, cur, served))
    }

    /// One run (design §3.4): build M; nothing to do when `CURRENT`
    /// answers for it; else check the disk floor, update (or build the
    /// first generation), and compact when the policy says so.
    ///
    /// Nav turns on (the `NavUnavailable` compaction, a provenance change)
    /// only in a run that starts at or after a re-enable slot
    /// ([`Indexer::nav_reenable_at`]), whose time no ref change moves. A
    /// slot run compacts the served manifest and publishes no update, so
    /// neither the flip nor its time depends on whether a hidden change
    /// was pending (nav design §18.6). Outside a slot, a compaction of a
    /// nav-unavailable generation builds no nav.
    ///
    /// Content git cannot read within its limits isolates its repository
    /// and the run starts over, so one repository never stops the indexing
    /// of the others. Changes that do not fit an overlay start over as a
    /// full build, or, while none is due, without the repository that has
    /// the most of them.
    ///
    /// **It ends.** An attempt that fails starts another one only if it
    /// leaves out more of some repository ([`Out`], four steps for each of
    /// the repositories the run read from the store), or if it asks for a
    /// full build, which it does again only after such a step. Any other
    /// failure ends the run.
    pub fn run_once(&mut self, store: &Store) -> Result<RunOutcome> {
        self.run_with(store, None)
    }

    /// [`Indexer::run_once`] with `[scip]` on: whatever the run publishes has the
    /// request that waits in `scip`, or carries the rows over. Nothing about
    /// precise data fails the run or is waited for. A run that has nothing else
    /// to do makes an update for the request alone.
    pub fn run_with(&mut self, store: &Store, scip: Option<&Hand<'_>>) -> Result<RunOutcome> {
        let waiting = scip.and_then(Hand::waiting);
        let done = self.run_all(store, scip);
        if let Some(scip) = scip {
            // Whatever became of the run: there can be a generation from before,
            // which the worker looks at, and what is withdrawn of it waits for no
            // run that succeeds.
            let rec = snapshot::read_record(&self.cfg.index_dir);
            let serves = matches!(rec, Ok(Some(_)));
            scip.run_ended(waiting, serves);
        }
        done
    }

    fn run_all(&mut self, store: &Store, scip: Option<&Hand<'_>>) -> Result<RunOutcome> {
        let mut run = Run {
            view: store.index_view().context("reading the store")?,
            left_out: LeftOut::default(),
            rebuild_for: None,
        };
        let done = loop {
            match self.attempt(&run, scip) {
                Err(e) if self.goes_on(&mut run, &e)? => {}
                done => break done,
            }
        };
        self.tell_over_limit();
        done
    }

    /// Keep [`OVER_LIMIT_FILE`] as the last run left it. It is a hint for
    /// callers, so a failure to write it fails no run: the next one tries
    /// again.
    fn tell_over_limit(&self) {
        let dir = &self.cfg.index_dir;
        let over = |c: &HoldCause| matches!(c, HoldCause::GitLimit | HoldCause::BuildTime);
        let now = self.last_isolated.iter().filter(|i| over(&i.cause));
        let now: BTreeSet<RepoKey> = now.map(|i| i.key.clone()).collect();
        if !dir.is_dir() || read_over_limit(dir).is_ok_and(|was| was == now) {
            return;
        }
        if let Err(e) = write_over_limit(dir, &now) {
            crate::log::event(
                crate::config::LogLevel::Warn,
                "index",
                "over_limit_file_failed",
                &[("error", serde_json::Value::from(format!("{e:#}")))],
            );
        }
    }

    /// Whether another attempt of `run` can do better than the last, which
    /// failed with `e`: what it does otherwise is in `run`.
    fn goes_on(&mut self, run: &mut Run, e: &anyhow::Error) -> Result<bool> {
        let tried = std::mem::take(&mut self.tried);
        if let Some(o) = overlay_full(e) {
            let changed = tried.manifest.iter().find(|r| r.repo_id == o.repo_id);
            let Some(entry) = changed else {
                return Ok(false);
            };
            // A full build would leave out this repository.
            let slow = self.cache.slow_for(&entry.mirror_path);
            let wait = match slow {
                Some(wait) => Some(wait),
                None => self.rebuild_wait()?,
            };
            let Some(wait) = wait else {
                run.rebuild_for = Some(entry.mirror_path.clone());
                return Ok(!tried.full);
            };
            self.cache.refuse(
                Refused::Entry(entry.mirror_path.clone(), root_trees(entry)),
                Refusal {
                    cause: HoldCause::WaitsForRebuild,
                    until: Instant::now() + wait,
                    served_too: false,
                },
            );
            let cause = HoldCause::WaitsForRebuild;
            return Ok(run.left_out.add(&entry.mirror_path, Out::Updates, cause));
        }
        self.isolate_over_limit(run, &tried, e)
    }

    /// How long a full build of a changed manifest has to wait: `None` when
    /// it may run now. The gates of a compaction, whatever the overlay.
    fn rebuild_wait(&self) -> Result<Option<Duration>> {
        let dir = &self.cfg.index_dir;
        let since = self.last_compact.unwrap_or(self.started).elapsed();
        let left = self.cfg.compact.min_interval.saturating_sub(since);
        if !left.is_zero() {
            return Ok(Some(left));
        }
        let rec = snapshot::read_record(dir)?.context("CURRENT disappeared")?;
        let need = (base_bytes(dir, &rec) as f64 * self.cfg.compact.headroom) as u64;
        let need = self.cfg.disk_floor_bytes.saturating_add(need);
        let room = (self.free)(dir).is_some_and(|f| f >= need);
        Ok((!room).then_some(self.cfg.resync))
    }

    /// If `e` is a git child stopped at a limit, or a repository over its
    /// bounds, refuse what was read: true when the next attempt leaves out
    /// more of it than the last did.
    fn isolate_over_limit(
        &mut self,
        run: &mut Run,
        tried: &Tried,
        e: &anyhow::Error,
    ) -> Result<bool> {
        let Some((dir, kind)) = git_limit(e) else {
            return Ok(false);
        };
        let Some(entry) = tried.manifest.iter().find(|r| r.mirror_path == dir) else {
            // Content only the failed step read.
            return Ok(false);
        };
        let full = tried.full;
        let trees = root_trees(entry);
        let served = tried.served.iter().find(|r| r.repo_id == entry.repo_id);
        let served = served.map(root_trees).unwrap_or_default();
        let served_too = trees == served;
        let out = match (served_too, full) {
            (false, _) => Out::New,
            (true, true) => Out::FullBuilds,
            (true, false) => Out::All,
        };
        // A full build made for this repository alone is not needed when
        // it cannot take the change: what is served stays.
        if run.rebuild_for.as_ref() == Some(&dir) {
            run.rebuild_for = None;
        }
        if kind == LimitKind::BuildTime {
            self.too_slow(entry, (!full).then_some(out));
            return Ok(run.left_out.add(&dir, out, HoldCause::BuildTime));
        }
        // One tree over its limit is enough to isolate the repository,
        // whichever refs come and go beside it. The new ones first: what
        // was indexed before could be listed. All of them together being
        // too large says nothing about one.
        let over = if kind == LimitKind::Size {
            None
        } else {
            let git = GitRepo::open(&dir)?;
            let until = Instant::now() + FIND_TREE;
            let mut order: Vec<&String> = trees.iter().collect();
            order.sort_by_key(|t| served.binary_search(t).is_ok());
            order
                .into_iter()
                .take_while(|_| Instant::now() < until)
                .find(|t| {
                    matches!(
                        git.check_listing(t),
                        Err(lanternfish_core::Error::GitLimit { .. })
                    )
                })
        };
        let refusal = Refusal {
            cause: HoldCause::GitLimit,
            until: Instant::now() + TreeCache::REFUSED_FOR,
            served_too: !full && served_too,
        };
        let what = match over {
            Some(t) => Refused::Tree(dir.clone(), t.clone()),
            None => Refused::Entry(dir.clone(), trees),
        };
        self.cache.refuse(what, refusal);
        Ok(run.left_out.add(&dir, out, HoldCause::GitLimit))
    }

    /// `repo` took longer than one repository may ([`Slow`]): leave it
    /// alone for a while, and name it for the operator.
    fn too_slow(&mut self, repo: &RepoEntry, update: Option<Out>) {
        let (times, wait) = self.cache.took_too_long(&repo.mirror_path, update);
        crate::log::event(
            crate::config::LogLevel::Warn,
            "index",
            "repo_build_time",
            &[
                ("repo", serde_json::Value::from(repo.repo_id.as_str())),
                (
                    "limit_s",
                    serde_json::Value::from(self.cfg.limits.build_time.as_secs()),
                ),
                ("failures", serde_json::Value::from(times)),
                ("retry_in_s", serde_json::Value::from(wait.as_secs())),
            ],
        );
    }

    /// The bounds of a build or an update.
    fn opts(&self) -> BuildOpts {
        BuildOpts {
            memory_budget: self.cfg.memory_budget,
            limits: self.cfg.limits,
        }
    }

    /// One attempt of [`Indexer::run_once`].
    fn attempt(&mut self, run: &Run, scip: Option<&Hand<'_>>) -> Result<RunOutcome> {
        let started = Instant::now();
        let rebuild = run.rebuild_for.is_some();
        self.rerun = false;
        let dir = self.cfg.index_dir.clone();
        let cur = snapshot::read_record(&dir)?;
        // Configured rules other than the served base's: a full rebuild
        // (never an update, which cannot mix rules). The served generation
        // keeps answering under its own rules until the new one publishes.
        let rules_changed = match &cur {
            Some(rec) => self.base_rules(&dir, rec)?.clone() != self.cfg.rules,
            None => false,
        };
        // The rules rebuild writes a whole new base next to the served
        // one: the same disk-headroom gate and failure backoff as a repair
        // compaction (review M2). While it is deferred the run goes on as
        // an ordinary one under the base's own rules (an update never
        // mixes rules), so content stays fresh; /readyz says why.
        let rules_defer = match (&cur, rules_changed) {
            (Some(rec), true) => self.rules_rebuild_gate(&dir, rec),
            _ => {
                self.rules_settled();
                None
            }
        };
        let run_rules = match (&cur, rules_defer) {
            (Some(rec), Some(_)) => self.base_rules(&dir, rec)?.clone(),
            _ => self.cfg.rules.clone(),
        };
        // A due rules rebuild comes before a nav re-enable slot (review
        // L3): it builds nav too, and it must publish as a content-rules
        // rebuild (its event, its failure handling), never as a nav slot
        // compaction under the new rules.
        let rules_due = rules_changed && rules_defer.is_none();
        let full = cur.is_none() || rules_due || rebuild;
        let (d, cur, served) = self.desired_and_served(&run.view, &run.left_out, full)?;
        self.last_isolated = d.isolated.clone();
        self.tried = Tried {
            full,
            manifest: d.manifest.repos.clone(),
            served: served.iter().flat_map(|m| m.repos.clone()).collect(),
        };
        let m = d.manifest;
        m.validate().context("desired manifest")?;
        let fp = manifest_fingerprint(&m);
        // Unchanged only when the served manifest copy is the desired
        // manifest exactly. The fingerprint covers repo ids, refs and
        // trees, not mirror paths, default branches, hosts or clone URLs:
        // after the data directory moves (or is restored at another
        // path) the served mirror paths no longer bind (visibility binds
        // by exact path, E3), and a default-branch change moves the
        // served default ref. A generation without a copy is republished
        // with one. Either way the update reuses the base (and the
        // overlay's docs), never a full rebuild.
        let same_content = cur.as_ref().is_some_and(|r| r.manifest_fingerprint == fp);
        let unchanged = same_content && served.as_ref() == Some(&m);
        let held = d.isolated.iter().filter(|i| i.held).count();
        let withheld = d.isolated.len() - held;
        let unchanged_outcome = |rec: &SnapshotRecord| RunOutcome::Unchanged {
            generation: rec.generation,
            held,
        };
        // An I/O error reading the nav files fails the run (it is retried),
        // never reads as "unavailable" (nav LOW finding 6).
        self.nav_pending = match &cur {
            Some(_) => self.nav_unavailable(&dir)?,
            None => false,
        };
        let slot = self.nav_pending && started >= self.nav_slot() && !rules_due && !rebuild;
        // A repair compaction is due even when nothing changed: a base
        // without per-document checksums (an index from before format
        // 7/8, compacted once after the upgrade), or a doc that failed its
        // checksum in the last update. The policy's interval and headroom
        // gates still apply.
        let repair = if cur.is_some() && unchanged && !slot && !rebuild {
            self.compaction(&dir, &m)?.filter(|r| {
                matches!(
                    r,
                    CompactReason::UncheckedBase | CompactReason::CorruptContent
                )
            })
        } else {
            None
        };
        if let Some(rec) = &cur
            && unchanged
            && !slot
            && !rebuild
            && repair.is_none()
            && (!rules_changed || rules_defer.is_some())
        {
            self.last_served = served_of(&m);
            let waiting = scip.filter(|scip| scip.waiting().is_some());
            let made = waiting.and_then(|scip| {
                let free = (self.free)(&dir);
                self.publish_scip(&m, &run_rules, scip, free)
            });
            if let Some(generation) = made {
                return Ok(RunOutcome::Published {
                    generation,
                    kind: RunKind::Updated,
                    refs: m.ref_count(),
                    held,
                    withheld,
                    elapsed: started.elapsed(),
                });
            }
            return Ok(unchanged_outcome(rec));
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let free = (self.free)(&dir);
        if free.is_none_or(|f| f < self.cfg.disk_floor_bytes) {
            // `m` waits for room. What only takes precise data away does not: it
            // is published with what is served, and the outcome is the same.
            if let Some(scip) = scip.filter(|scip| scip.waiting().is_some()) {
                let served = served.context("the served manifest is not known");
                let rules = cur.as_ref().context("there is no generation");
                let rules = rules.and_then(|rec| self.base_rules(&dir, rec).cloned());
                match served.and_then(|served| Ok((served, rules?))) {
                    Ok((served, rules)) => drop(self.publish_scip(&served, &rules, scip, free)),
                    Err(e) => crate::scip::not_published(&e),
                }
            }
            return Ok(RunOutcome::DiskFloor { free_bytes: free });
        }
        if slot {
            let rec = cur.as_ref().context("CURRENT disappeared")?;
            // What a slot run leaves served: the served manifest (it is
            // compacted, or nothing is written). Read before the
            // compaction removes its copy. With a rerun pending it is not
            // yet the desired one (`take_rerun`).
            //
            // With the served fingerprint (only mirror paths or other
            // fields outside it differ, which no ref change moves) the
            // slot compacts the desired manifest instead: the served
            // copy's mirror paths may be stale (a moved data directory),
            // and its walk would fail there.
            let fresh = same_content.then_some(&m);
            let left = if same_content { None } else { served.clone() };
            if let Some(out) =
                self.nav_reenable(&dir, rec, fresh, started, (held, withheld), scip)?
            {
                if !same_content && matches!(out, RunOutcome::Published { .. }) {
                    self.rerun = true;
                }
                self.last_served = served_of(left.as_ref().unwrap_or(&m));
                return Ok(out);
            }
            // The headroom gate refused the re-enable: an ordinary run.
            if unchanged {
                self.last_served = served_of(&m);
                return Ok(unchanged_outcome(rec));
            }
        }
        let kind = if rules_due {
            let served = self
                .base_rules
                .as_ref()
                .map(|(_, r)| r.max_file_size)
                .unwrap_or_default();
            crate::log::event(
                crate::config::LogLevel::Warn,
                "index",
                "content_rules_rebuild",
                &[
                    ("served_max_content_bytes", serde_json::Value::from(served)),
                    (
                        "configured_max_content_bytes",
                        serde_json::Value::from(self.cfg.rules.max_file_size),
                    ),
                    (
                        "note",
                        serde_json::Value::from(
                            "full rebuild under the configured content rules; the current \
                             generation keeps serving under its own until it publishes",
                        ),
                    ),
                ],
            );
            self.phase("rebuild");
            let t = Instant::now();
            let mut engine = SpikeEngine::legacy_d2()
                .with_rules(self.cfg.rules.clone())
                .with_limits(self.cfg.limits);
            if let Some(n) = &self.cfg.nav {
                engine = engine.with_nav(n.clone());
            }
            // `rebuild`, not `index`: it takes the publish lock itself
            // around clean, publish and GC (this run holds no lease), so a
            // reader resolving `CURRENT` meanwhile never has a segment it
            // is about to pin collected under it (review M1).
            let made = Hand::publish(scip, &m, |request| {
                engine.rebuild_with_scip(&m, &dir, request)
            });
            if let Err(e) = made {
                if is_nav_infra(&e) {
                    return Ok(RunOutcome::NavInfra {
                        error: format!("{e:#}"),
                    });
                }
                // Nothing was published. The run fails (reported and
                // retried by the loop, at most 5 min apart).
                if is_lock_busy(&e) {
                    // A lock held by someone else (a reader resolving
                    // `CURRENT`, another writer) is transient, not a
                    // fault of the rebuild: no escalating backoff, so
                    // readers cannot defer it for long. The next run
                    // tries again.
                    self.rules_lock_busy();
                } else if git_limit(&e).is_none() {
                    // (One repository over a limit is left out, and the
                    // rebuild goes on at once.)
                    // A real failure backs off, so the next runs are
                    // ordinary updates under the served rules meanwhile,
                    // never a rebuild attempt every round.
                    self.rules_failed(&e);
                }
                return Err(e);
            }
            self.last_full_build = Some(t.elapsed());
            self.built_in_full(&m);
            self.last_compact = Some(Instant::now());
            self.corrupt_seen = false;
            self.nav_pending = self.nav_unavailable(&dir)?;
            self.rules_settled();
            RunKind::Compacted(CompactReason::ContentRules)
        } else if let Some(reason) = repair {
            let nav = if self.nav_pending {
                None
            } else {
                self.cfg.nav.as_ref()
            };
            self.phase("compact");
            let t = Instant::now();
            let made = Hand::publish(scip, &m, |request| {
                update::compact_with_scip(&dir, &m, &run_rules, &self.opts(), nav, request)
            });
            if let Err(e) = made {
                if is_nav_infra(&e) {
                    return Ok(RunOutcome::NavInfra {
                        error: format!("{e:#}"),
                    });
                }
                // Nothing else was due: the served generation stays, the
                // repair backs off (it is not retried every round).
                self.repair_failed(reason, &m, &e);
                let rec = cur.as_ref().context("CURRENT disappeared")?;
                self.last_served = served_of(&m);
                return Ok(unchanged_outcome(rec));
            }
            self.last_full_build = Some(t.elapsed());
            self.built_in_full(&m);
            self.last_compact = Some(Instant::now());
            self.corrupt_seen = false;
            self.repair_succeeded();
            RunKind::Compacted(reason)
        } else if cur.is_none() {
            // The first generation: an in-place build under the
            // directory's exclusive data-root lease (as `lanternfish
            // index` takes it). A kill leaves no CURRENT, so nothing is
            // served and the next start builds again.
            let _lease =
                lanternfish_core::Lease::exclusive(&dir, "lanternfish-daemon: first build")
                    .context("index directory lease")?;
            self.phase("build");
            let t = Instant::now();
            // With nav, a pool that cannot start publishes this first
            // generation without nav (nav design §5); a re-enable slot
            // turns it on later.
            let mut engine = SpikeEngine::legacy_d2()
                .with_rules(self.cfg.rules.clone())
                .with_limits(self.cfg.limits);
            if let Some(n) = &self.cfg.nav {
                engine = engine.with_nav(n.clone());
            }
            Hand::publish(scip, &m, |request| {
                engine.index_with_scip(&m, &dir, request)
            })?;
            self.last_full_build = Some(t.elapsed());
            self.built_in_full(&m);
            self.last_compact = Some(Instant::now());
            self.nav_anchor = Instant::now();
            self.nav_next_slot = None;
            // A pool that could not start leaves it nav-unavailable: the
            // first slot is scheduled from this run.
            self.nav_pending = self.nav_unavailable(&dir)?;
            RunKind::Built
        } else if rebuild {
            // As an update's: a change never turns nav on.
            let mut engine = SpikeEngine::legacy_d2()
                .with_rules(run_rules)
                .with_limits(self.cfg.limits);
            if let Some(n) = self.cfg.nav.as_ref().filter(|_| !self.nav_pending) {
                engine = engine.with_nav(n.clone());
            }
            self.phase("rebuild");
            let t = Instant::now();
            Hand::publish(scip, &m, |request| {
                engine.rebuild_with_scip(&m, &dir, request)
            })?;
            self.last_full_build = Some(t.elapsed());
            self.built_in_full(&m);
            self.last_compact = Some(Instant::now());
            self.corrupt_seen = false;
            self.repair_succeeded();
            self.nav_pending = self.nav_unavailable(&dir)?;
            RunKind::Compacted(CompactReason::OverlayFull)
        } else {
            // Outside a slot a nav-unavailable generation stays so: its
            // update builds no nav (§6.5 C3) and its compaction is given
            // none, so a compaction a hidden change triggered cannot turn
            // nav on.
            let nav_owned = if self.nav_pending {
                None
            } else {
                self.cfg.nav.clone()
            };
            let nav = nav_owned.as_ref();
            // A nav pool failure on a nav generation publishes nothing and
            // is reported like the disk floor, retried next cycle (nav
            // design §5, O20(a)).
            let infra = |e: anyhow::Error| {
                if is_nav_infra(&e) {
                    Ok(RunOutcome::NavInfra {
                        error: format!("{e:#}"),
                    })
                } else {
                    Err(e)
                }
            };
            self.phase("update");
            let t = Instant::now();
            if let Err(e) = self.update(&dir, &m, &run_rules, nav, scip, true) {
                return infra(e);
            }
            self.last_update = Some(t.elapsed());
            match self.compaction(&dir, &m)? {
                Some(reason) => {
                    self.phase("compact");
                    let t = Instant::now();
                    let made = Hand::publish(scip, &m, |request| {
                        update::compact_with_scip(&dir, &m, &run_rules, &self.opts(), nav, request)
                    });
                    match made {
                        Ok(_) => {
                            self.last_full_build = Some(t.elapsed());
                            self.built_in_full(&m);
                            self.last_compact = Some(Instant::now());
                            self.corrupt_seen = false;
                            self.repair_succeeded();
                            RunKind::Compacted(reason)
                        }
                        // The update is published; a failed repair backs
                        // off instead of failing every later run.
                        Err(e)
                            if !is_nav_infra(&e)
                                && matches!(
                                    reason,
                                    CompactReason::CorruptContent | CompactReason::UncheckedBase
                                ) =>
                        {
                            self.repair_failed(reason, &m, &e);
                            RunKind::Updated
                        }
                        // The update holds the same content and is served.
                        // A full build cannot read one of the repositories:
                        // no reason to drop it while none is needed.
                        Err(e) if git_limit(&e).is_some() => {
                            self.compaction_over_limit(reason, &m, &e);
                            RunKind::Updated
                        }
                        Err(e) => return infra(e),
                    }
                }
                None => RunKind::Updated,
            }
        };
        let rec = snapshot::read_record(&dir)?.context("CURRENT missing after publish")?;
        ensure!(
            rec.manifest_fingerprint == fp,
            "CURRENT answers for another manifest after publish (a second index writer?)"
        );
        self.last_served = served_of(&m);
        Ok(RunOutcome::Published {
            generation: rec.generation,
            kind,
            refs: m.ref_count(),
            held,
            withheld,
            elapsed: started.elapsed(),
        })
    }

    /// The update of the generation in `dir` to `m`. Without `has_room` it adds no
    /// precise data.
    fn update(
        &mut self,
        dir: &Path,
        m: &Manifest,
        rules: &lanternfish_core::SkipRules,
        nav: Option<&NavBuild>,
        scip: Option<&Hand<'_>>,
        has_room: bool,
    ) -> Result<()> {
        let update = |request: Option<Request<'_>>| {
            update::update_with_scip(dir, m, rules, &self.opts(), nav, request)?
                .context("CURRENT disappeared during the update")
        };
        let st = match scip.filter(|_| !has_room) {
            Some(scip) => scip.publish_below_the_floor(m, update),
            None => Hand::publish(scip, m, update),
        }?;
        let reread = st.extra.get("corrupt_docs_reread");
        if reread.and_then(|v| v.as_u64()).is_some_and(|n| n > 0) {
            self.corrupt_seen = true;
        }
        Ok(())
    }

    /// Publish the request that waits by an update to `m`, which is
    /// what is served. The generation it made; none when none was. It leaves no
    /// mark on the run: a failure of this alone is the worker's to repeat, and
    /// what is wrong with the index the next run that has something to do finds
    /// too. Its time and its overlay say nothing about the next compaction.
    ///
    /// While less than the disk floor is `free` it is published without the rows
    /// that it would add. What it removes makes room, and a row that is withdrawn
    /// does not wait for that. One that would only add, or of which that is not
    /// known, is refused: it waits still, and [`Hand::run_ended`] hands it back.
    /// So is one whose overlay may not fit ([`overlay_room`]): it would fill the
    /// volume and fail.
    fn publish_scip(
        &mut self,
        m: &Manifest,
        rules: &lanternfish_core::SkipRules,
        scip: &Hand<'_>,
        free: Option<u64>,
    ) -> Option<u64> {
        let dir = self.cfg.index_dir.clone();
        let nav = self.cfg.nav.clone().filter(|_| !self.nav_pending);
        let has_room = free.is_some_and(|f| f >= self.cfg.disk_floor_bytes);
        let fits = match has_room {
            true => Ok(()),
            false => self.fits_below_the_floor(scip, free),
        };
        let made = match fits {
            Ok(()) => {
                self.phase("update");
                self.update(&dir, m, rules, nav.as_ref(), Some(scip), has_room)
            }
            Err(e) => {
                scip.refused_below_the_floor();
                Err(e)
            }
        };
        let made = made.and_then(|()| snapshot::read_record(&dir)?.context("CURRENT is missing"));
        made.map(|rec| rec.generation)
            .map_err(|e| crate::scip::not_published(&e))
            .ok()
    }

    /// Whether the request that waits is to be published below the disk floor; an
    /// error is why not.
    fn fits_below_the_floor(&self, scip: &Hand<'_>, free: Option<u64>) -> Result<()> {
        ensure!(scip.takes_away(), "the disk floor");
        let dir = &self.cfg.index_dir;
        let rec = snapshot::read_record(dir)?.context("there is no generation")?;
        let needed = overlay_room(dir, &rec).context("the size of the served overlay")?;
        let free = free.context("the disk floor: how much is free is not known")?;
        ensure!(
            free >= needed,
            "the disk floor: no room for another overlay ({free} bytes free, {needed} needed)"
        );
        Ok(())
    }

    /// The re-enable at a slot (nav design §18.6): `None` when the
    /// headroom gate refuses it (the run goes on as an ordinary one);
    /// `NavInfra` when the pool cannot start (nothing is written); else
    /// the compaction of the served manifest, with nav. Either way that
    /// leaves nav off, the next slot is set one period on, counted from
    /// this slot.
    fn nav_reenable(
        &mut self,
        dir: &Path,
        rec: &SnapshotRecord,
        fresh: Option<&Manifest>,
        started: Instant,
        (held, withheld): (usize, usize),
        scip: Option<&Hand<'_>>,
    ) -> Result<Option<RunOutcome>> {
        let slot = self.nav_slot();
        let nav = self.cfg.nav.clone().context("nav re-enable without nav")?;
        let mut x = self.compact_inputs(dir)?.context("CURRENT disappeared")?;
        // Only the headroom gate: `min_interval` is the slot's own spacing,
        // and a ratio compaction a hidden change triggered must not move
        // the flip.
        x.since_compact = Duration::MAX;
        x.nav_unavailable = true;
        let Some(reason) = should_compact(&self.cfg.compact, &x) else {
            self.nav_next_slot = Some(next_slot(slot, self.cfg.resync, Instant::now()));
            return Ok(None);
        };
        // The re-enable rebuilds the whole base only to turn nav on: with
        // a pool that cannot start it would publish a nav-less base again.
        if let Err(e) = lanternfish_nav::probe(&nav.backend, &nav.limits) {
            self.nav_next_slot = Some(next_slot(slot, self.cfg.resync, Instant::now()));
            return Ok(Some(RunOutcome::NavInfra {
                error: format!("nav re-enable compaction: {e}"),
            }));
        }
        // The served manifest, not the desired one: a pending update would
        // put its own (hidden-dependent) duration before the flip. `fresh`
        // is the desired manifest when it has the served fingerprint (the
        // same refs and trees; see `run_once`).
        let served = match fresh {
            Some(m) => {
                ensure!(
                    manifest_fingerprint(m) == rec.manifest_fingerprint,
                    "nav re-enable: the manifest given is not the served one"
                );
                m.clone()
            }
            None => snapshot::read_manifest_copy(dir, rec)?.with_context(|| {
                format!(
                    "generation {} has no manifest copy; the nav re-enable compacts the served \
                     manifest",
                    rec.generation
                )
            })?,
        };
        self.phase("compact");
        let t = Instant::now();
        // The base's own rules while a content-rules rebuild is deferred
        // (`run_once` decided it this run): a slot bypasses neither the
        // backoff nor the headroom verdict.
        let rules = if self.rules_deferred.is_some() {
            self.base_rules(dir, rec)?.clone()
        } else {
            self.cfg.rules.clone()
        };
        let r = Hand::publish(scip, &served, |request| {
            update::compact_with_scip(dir, &served, &rules, &self.opts(), Some(&nav), request)
        });
        // A compaction that published without nav (a respawn failed, N-R7)
        // waits a full min_interval; a failed one a resync period.
        self.nav_next_slot = Some(match &r {
            Ok(_) => next_slot(slot, self.cfg.compact.min_interval, Instant::now()),
            Err(_) => next_slot(slot, self.cfg.resync, Instant::now()),
        });
        if let Err(e) = r {
            if is_nav_infra(&e) {
                return Ok(Some(RunOutcome::NavInfra {
                    error: format!("{e:#}"),
                }));
            }
            // The served generation stays, without nav.
            if git_limit(&e).is_some() {
                let wait = self.compaction_over_limit(reason, &served, &e);
                self.nav_next_slot = Some(next_slot(slot, wait, Instant::now()));
                return Ok(None);
            }
            return Err(e);
        }
        self.last_full_build = Some(t.elapsed());
        self.built_in_full(&served);
        self.last_compact = Some(Instant::now());
        self.nav_pending = self.nav_unavailable(dir)?;
        let now = snapshot::read_record(dir)?.context("CURRENT missing after publish")?;
        ensure!(
            now.manifest_fingerprint == rec.manifest_fingerprint,
            "CURRENT answers for another manifest after publish (a second index writer?)"
        );
        Ok(Some(RunOutcome::Published {
            generation: now.generation,
            kind: RunKind::Compacted(reason),
            refs: served.ref_count(),
            held,
            withheld,
            elapsed: started.elapsed(),
        }))
    }

    /// The current re-enable slot: `nav_anchor + min_interval`, or the
    /// one a slot attempt set.
    fn nav_slot(&self) -> Instant {
        self.nav_next_slot
            .unwrap_or(self.nav_anchor + self.cfg.compact.min_interval)
    }

    /// When the loop must run next for the nav re-enable (`None` unless
    /// the last run saw nav enabled and the generation nav-unavailable).
    /// The loop wakes at this time by itself (`Wake::schedule`), so the
    /// first run at or after it is the slot run, not one a ref change
    /// happened to trigger later.
    pub fn nav_reenable_at(&self) -> Option<Instant> {
        self.nav_pending.then(|| self.nav_slot())
    }

    /// Whether the last run compacted the served manifest at a slot while
    /// a newer manifest is desired: the loop must run again at once.
    pub fn take_rerun(&mut self) -> bool {
        std::mem::take(&mut self.rerun)
    }
    /// Open the current generation as the server does (`Ok` when there is
    /// none). An upgrade that changed the index format fails here with the
    /// index's "rebuild the index" error even when the manifest is
    /// unchanged and no run would open it (TM-G14).
    /// A doc of the served generation failed its checksum (the serve
    /// role's background scrub found it): the next run compacts
    /// ([`CompactReason::CorruptContent`]), which rebuilds every segment
    /// from the mirrors.
    pub fn note_corrupt_content(&mut self) {
        self.corrupt_seen = true;
    }

    /// The serve role's count of docs that failed verification (by read or
    /// scrub, `SegmentCache::verify_totals().failures()`), read before each
    /// run: when it rose since the last call, note it
    /// ([`Indexer::note_corrupt_content`]) and return true.
    pub fn note_serve_failures(&mut self, failures_total: u64) -> bool {
        if failures_total > self.serve_failures_seen {
            self.serve_failures_seen = failures_total;
            self.note_corrupt_content();
            return true;
        }
        false
    }

    pub fn probe_current(&self) -> Result<()> {
        let dir = &self.cfg.index_dir;
        if let Some(rec) = snapshot::read_record(dir)? {
            drop(lanternfish_index::Snapshot::open(
                dir,
                Some(&rec.manifest_fingerprint),
            )?);
        }
        Ok(())
    }

    /// Move the index directory aside (`<dir>.old-<unix ms>`, same
    /// filesystem) so the next run builds a fresh first generation
    /// (`deploy.md` §7.3). Refused when the free space cannot hold a second
    /// copy above the disk floor; nothing is moved or removed then.
    ///
    /// The exact name moved to is recorded first in the marker file beside
    /// the index ([`MOVED_ASIDE_SUFFIX`]). Unless `keep`,
    /// [`Indexer::remove_moved_aside`] removes it after the next publish
    /// (also after a crash in between). With `keep` it is recorded as the
    /// one kept directory, which the daemon never removes after a publish;
    /// it replaces (removes) the previous kept directory the marker
    /// records, whose space counts as free for the check. Order: record
    /// (the new kept name, the previous one superseded), remove the
    /// previous one (a failure refuses the move, never below the floor),
    /// move; no crash point loses both copies. A directory the marker does
    /// not record (an operator's own) is never touched.
    pub fn move_aside(&mut self, keep: bool) -> Result<MovedAside> {
        let dir = self.cfg.index_dir.clone();
        let marker = moved_aside_marker(&dir).context("index_dir has no file name")?;
        let prefix = old_prefix(&dir).context("index_dir has no file name")?;
        let mut m = read_marker(&marker, &prefix);
        // A kept rebuild replaces the previous kept directory, and any a
        // failed or interrupted replacement left (`superseded`). They are
        // removed before the move, so their space counts as free; one that
        // cannot be removed refuses the move (never below the floor).
        let mut old: Vec<String> = Vec::new();
        if keep {
            old.extend(m.superseded.iter().cloned());
            old.extend(m.kept.iter().cloned());
            old.retain(|n| recorded_path(&dir, n).is_some());
            old.sort_unstable();
            old.dedup();
        }
        let used = dir_bytes(&dir);
        let reclaim: u64 = old
            .iter()
            .filter_map(|n| recorded_path(&dir, n))
            .map(|(p, _)| dir_bytes(&p))
            .sum();
        let free = (self.free)(&dir).map(|f| f.saturating_add(reclaim));
        let need = self.cfg.disk_floor_bytes.saturating_add(used);
        ensure!(
            free.is_some_and(|f| f >= need),
            "index format mismatch: rebuilding needs room for a second copy of the index \
             ({used} bytes) above the disk floor ({} bytes), but {} bytes are free; free space, \
             or stop the daemon, delete {} and start it again",
            self.cfg.disk_floor_bytes,
            free.map_or_else(|| "unknown".to_string(), |f| f.to_string()),
            dir.display()
        );
        let name = dir
            .file_name()
            .context("index_dir has no file name")?
            .to_string_lossy()
            .into_owned();
        let to_name = format!("{name}.old-{}", UnixMillis::now().0);
        let to = dir.with_file_name(&to_name);
        // 1. Record first (fsynced): the new kept name, and the old ones
        //    as superseded. From here on a crash leaves a record that
        //    names what to keep and what to drop; the old copies are
        //    still on disk, and the index directory is still in place.
        if keep {
            m.superseded = old.clone();
            m.kept = Some(to_name.clone());
        } else {
            m.remove.push(to_name.clone());
        }
        write_marker(&marker, &m)?;
        self.move_fault("recorded")?;
        // 2. Remove the superseded ones. A failure refuses the move: the
        //    record still lists them as superseded (true on disk), the
        //    index directory is not moved, and the next attempt retries.
        let mut replaced = None;
        for n in &old {
            let Some((p, meta)) = recorded_path(&dir, n) else {
                continue;
            };
            self.move_fault("remove")
                .and_then(|()| remove_path(&p, &meta).map_err(anyhow::Error::from))
                .with_context(|| {
                    format!(
                        "index format mismatch: the previous kept index directory {} could \
                         not be removed, so the rebuild would land below the disk floor; \
                         remove it, or free space",
                        p.display()
                    )
                })?;
            replaced = Some(p);
        }
        self.move_fault("removed")?;
        if !m.superseded.is_empty() {
            m.superseded.clear();
            write_marker(&marker, &m)?;
        }
        self.move_fault("cleared")?;
        // 3. Move. A crash before this leaves a kept name that does not
        //    exist (skipped), and the index directory in place.
        std::fs::rename(&dir, &to)
            .with_context(|| format!("moving {} to {}", dir.display(), to.display()))?;
        Ok(MovedAside { to, replaced })
    }

    /// Test seam: fail [`Indexer::move_aside`] at `step` (`recorded`,
    /// `remove` (in place of a removal), `removed`, `cleared`), as a crash
    /// or an I/O error there would.
    pub fn set_move_aside_fault(&mut self, f: Option<Box<MoveFault>>) {
        self.move_fault = f;
    }

    fn move_fault(&self, step: &'static str) -> Result<()> {
        match &self.move_fault {
            Some(f) => f(step),
            None => Ok(()),
        }
    }

    /// Delete the directories [`Indexer::move_aside`] recorded for removal
    /// (after a publish: the old directories of a rebuild, including one a
    /// crash left behind), and only those: a `<dir>.old-*` an operator
    /// made, and the one kept for the operator, stay. The marker keeps the
    /// names whose removal failed, and the kept one.
    pub fn remove_moved_aside(&self) -> Vec<(PathBuf, Option<String>)> {
        let dir = &self.cfg.index_dir;
        let Some(marker) = moved_aside_marker(dir) else {
            return Vec::new();
        };
        let Some(prefix) = old_prefix(dir) else {
            return Vec::new();
        };
        let mut m = read_marker(&marker, &prefix);
        // Superseded kept copies a refused or interrupted replacement left
        // go with the ordinary ones.
        m.remove.append(&mut m.superseded);
        if m.remove.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut failed = Vec::new();
        for n in std::mem::take(&mut m.remove) {
            let Some((p, meta)) = recorded_path(dir, &n) else {
                continue;
            };
            let r = remove_path(&p, &meta);
            if r.is_err() {
                failed.push(n);
            }
            out.push((p, r.err().map(|e| e.to_string())));
        }
        m.remove = failed;
        if let Err(e) = write_marker(&marker, &m) {
            out.push((marker, Some(format!("{e:#}"))));
        }
        out
    }

    /// The compaction of an ordinary run (not a re-enable slot): the ratio
    /// reasons only. `NavUnavailable` fires at a slot alone, so a run a
    /// hidden change triggered never turns nav on (nav design §18.6).
    fn compaction(&mut self, dir: &Path, m: &Manifest) -> Result<Option<CompactReason>> {
        let Some(mut x) = self.compact_inputs(dir)? else {
            return Ok(None);
        };
        x.nav_unavailable = false;
        let needs_repair = x.corrupt_seen || x.unchecked_base;
        let backing_off = self.repair_retry_at.is_some_and(|t| Instant::now() < t);
        if backing_off {
            // Backing off after a failed repair: other reasons still run.
            x.corrupt_seen = false;
            x.unchecked_base = false;
            if needs_repair {
                self.note_repair_deferred("backoff_after_failure", &x);
            }
        }
        let repair = x.corrupt_seen || x.unchecked_base;
        let over_limit = self.over_limit_until.is_some_and(|t| Instant::now() < t);
        // It would read a repository again that just took too long.
        let slow = !repair
            && m.repos
                .iter()
                .any(|r| self.cache.slow(&r.mirror_path).is_some());
        let r = should_compact(&self.cfg.compact, &x).filter(|_| repair || !over_limit && !slow);
        if needs_repair
            && !backing_off
            && r.is_none()
            && x.since_compact >= self.cfg.compact.min_interval
        {
            // Past the interval, so only the disk-headroom gate refused it.
            self.note_repair_deferred("disk_headroom", &x);
        }
        Ok(r)
    }

    /// Warn (once per reason) that a needed repair compaction is deferred.
    fn note_repair_deferred(&mut self, why: &'static str, x: &CompactInputs) {
        if self.repair_deferred == Some(why) {
            return;
        }
        self.repair_deferred = Some(why);
        let need = x
            .floor_bytes
            .saturating_add((x.base_bytes as f64 * self.cfg.compact.headroom) as u64);
        crate::log::event(
            crate::config::LogLevel::Warn,
            "index",
            "repair_compaction_deferred",
            &[
                ("why", serde_json::Value::from(why)),
                (
                    "reason",
                    serde_json::Value::from(if self.corrupt_seen {
                        "corrupt_content"
                    } else {
                        "unchecked_base"
                    }),
                ),
                ("free_bytes", serde_json::Value::from(x.free_bytes)),
                ("needed_bytes", serde_json::Value::from(need)),
                (
                    "retry_in_s",
                    serde_json::Value::from(
                        self.repair_retry_at
                            .map(|t| t.saturating_duration_since(Instant::now()).as_secs()),
                    ),
                ),
            ],
        );
    }

    /// A repair compaction failed: back off (doubling from
    /// `max(min_interval, 60 s)`, at most 24 h), keep the need, warn.
    fn repair_failed(&mut self, reason: CompactReason, m: &Manifest, e: &anyhow::Error) {
        if let Some((dir, LimitKind::BuildTime)) = git_limit(e)
            && let Some(r) = m.repos.iter().find(|r| r.mirror_path == dir)
        {
            self.too_slow(r, None);
        }
        self.repair_failures = self.repair_failures.saturating_add(1);
        let base = self.cfg.compact.min_interval.max(Duration::from_secs(60));
        let delay = growing(base, self.repair_failures);
        self.repair_retry_at = Some(Instant::now() + delay);
        self.repair_deferred = None;
        crate::log::event(
            crate::config::LogLevel::Warn,
            "index",
            "repair_compaction_failed",
            &[
                ("reason", serde_json::Value::from(reason.as_str())),
                ("error", serde_json::Value::from(format!("{e:#}"))),
                ("failures", serde_json::Value::from(self.repair_failures)),
                ("retry_in_s", serde_json::Value::from(delay.as_secs())),
            ],
        );
    }

    fn repair_succeeded(&mut self) {
        self.repair_failures = 0;
        self.repair_retry_at = None;
        self.repair_deferred = None;
    }

    /// A compaction of `m` could not read a repository within its limits:
    /// the served generation stays. How long until the next one, which
    /// would read that repository again.
    fn compaction_over_limit(
        &mut self,
        reason: CompactReason,
        m: &Manifest,
        e: &anyhow::Error,
    ) -> Duration {
        let limit = git_limit(e);
        let repo = limit
            .as_ref()
            .and_then(|(dir, _)| m.repos.iter().find(|r| r.mirror_path == *dir));
        if let (Some(r), Some((_, LimitKind::BuildTime))) = (repo, &limit) {
            self.too_slow(r, None);
        }
        self.last_compact = Some(Instant::now());
        self.over_limit_failures = self.over_limit_failures.saturating_add(1);
        let base = self.cfg.compact.min_interval.max(Duration::from_secs(60));
        let delay = growing(base, self.over_limit_failures);
        self.over_limit_until = Some(Instant::now() + delay);
        crate::log::event(
            crate::config::LogLevel::Warn,
            "index",
            "compaction_over_limit",
            &[
                ("reason", serde_json::Value::from(reason.as_str())),
                (
                    "repo",
                    serde_json::Value::from(repo.map(|r| r.repo_id.as_str())),
                ),
                ("error", serde_json::Value::from(format!("{e:#}"))),
                (
                    "failures",
                    serde_json::Value::from(self.over_limit_failures),
                ),
                ("retry_in_s", serde_json::Value::from(delay.as_secs())),
            ],
        );
        delay
    }

    /// Compactions in a row that could not read a repository within its
    /// limits (operator).
    pub fn compactions_over_limit(&self) -> u32 {
        self.over_limit_failures
    }

    /// A full build of `m` was published.
    fn built_in_full(&mut self, m: &Manifest) {
        self.cache.built(&m.repos);
        self.over_limit_failures = 0;
        self.over_limit_until = None;
    }

    /// Failed repair compactions in a row, and whether one is backing off
    /// (operator and tests).
    pub fn repair_backoff(&self) -> (u32, bool) {
        (
            self.repair_failures,
            self.repair_retry_at.is_some_and(|t| Instant::now() < t),
        )
    }

    /// Why a content-rules rebuild is deferred (`None`: it may run now).
    /// Logs `content_rules_rebuild_deferred` once per reason.
    fn rules_rebuild_gate(&mut self, dir: &Path, rec: &SnapshotRecord) -> Option<&'static str> {
        let base = base_bytes(dir, rec);
        let need = self
            .cfg
            .disk_floor_bytes
            .saturating_add((base as f64 * self.cfg.compact.headroom) as u64);
        let free = (self.free)(dir);
        let why = if self.rules_retry_at.is_some_and(|t| Instant::now() < t) {
            "backoff_after_failure"
        } else if free.is_none_or(|f| f < need) {
            "disk_headroom"
        } else {
            self.rules_deferred = None;
            return None;
        };
        if self.rules_deferred != Some(why) {
            self.rules_deferred = Some(why);
            crate::log::event(
                crate::config::LogLevel::Warn,
                "index",
                "content_rules_rebuild_deferred",
                &[
                    ("why", serde_json::Value::from(why)),
                    ("free_bytes", serde_json::Value::from(free)),
                    ("needed_bytes", serde_json::Value::from(need)),
                    (
                        "retry_in_s",
                        serde_json::Value::from(
                            self.rules_retry_at
                                .map(|t| t.saturating_duration_since(Instant::now()).as_secs()),
                        ),
                    ),
                    (
                        "note",
                        serde_json::Value::from(
                            "the served generation keeps answering, and updating, under its \
                             own content rules until the rebuild runs",
                        ),
                    ),
                ],
            );
        }
        Some(why)
    }

    /// A content-rules rebuild failed: back off as a repair compaction
    /// does (doubling from `max(min_interval, 60 s)`, at most 24 h), warn.
    fn rules_failed(&mut self, e: &anyhow::Error) {
        self.rules_failures = self.rules_failures.saturating_add(1);
        let base = self.cfg.compact.min_interval.max(Duration::from_secs(60));
        let delay = growing(base, self.rules_failures);
        self.rules_retry_at = Some(Instant::now() + delay);
        self.rules_deferred = None;
        crate::log::event(
            crate::config::LogLevel::Warn,
            "index",
            "content_rules_rebuild_failed",
            &[
                ("error", serde_json::Value::from(format!("{e:#}"))),
                ("failures", serde_json::Value::from(self.rules_failures)),
                ("retry_in_s", serde_json::Value::from(delay.as_secs())),
            ],
        );
    }

    /// A content-rules rebuild could not take its lock: transient. No
    /// backoff and no failure count; the next run retries. Reported as
    /// `lock_busy` until then, logged once in a row.
    fn rules_lock_busy(&mut self) {
        self.rules_retry_at = None;
        if self.rules_deferred != Some("lock_busy") {
            self.rules_deferred = Some("lock_busy");
            crate::log::event(
                crate::config::LogLevel::Warn,
                "index",
                "content_rules_rebuild_deferred",
                &[
                    ("why", serde_json::Value::from("lock_busy")),
                    (
                        "note",
                        serde_json::Value::from(
                            "a reader or another writer held the index lock; nothing was \
                             published and the next run retries",
                        ),
                    ),
                ],
            );
        }
    }

    /// The served rules match the configured ones (or nothing is served).
    fn rules_settled(&mut self) {
        self.rules_failures = 0;
        self.rules_retry_at = None;
        self.rules_deferred = None;
    }

    /// Why the content-rules rebuild is deferred, if it is (operator).
    pub fn rules_rebuild_deferred(&self) -> Option<&'static str> {
        self.rules_deferred
    }

    /// The rules the base of `rec` was built under (cached per base).
    fn base_rules(
        &mut self,
        dir: &Path,
        rec: &SnapshotRecord,
    ) -> Result<&lanternfish_core::SkipRules> {
        if self
            .base_rules
            .as_ref()
            .is_none_or(|(d, _)| *d != rec.base.dir)
        {
            let base = lanternfish_index::Index::open(&dir.join(&rec.base.dir), None)
                .context("reading the base's content rules")?;
            self.base_rules = Some((rec.base.dir.clone(), base.content_rules().clone()));
        }
        Ok(&self.base_rules.as_ref().expect("set above").1)
    }

    /// Nav is enabled and the generation in `dir` is nav-unavailable under
    /// the configured scheme (`false` without a generation). An I/O error
    /// reading the nav files is an error, never "unavailable".
    fn nav_unavailable(&self, dir: &Path) -> Result<bool> {
        let Some(n) = &self.cfg.nav else {
            return Ok(false);
        };
        let Some(rec) = snapshot::read_record(dir)? else {
            return Ok(false);
        };
        let snap = lanternfish_index::Snapshot::open(dir, Some(&rec.manifest_fingerprint))?;
        let available = NavView::open(snap.as_generation(), n.scheme())?.available();
        Ok(!available)
    }

    /// What the compaction policy sees for the generation in `dir` (`None`
    /// without a generation, or without an overlay when nav is off). Nav
    /// files are never counted in the byte inputs (nav design §7.6).
    pub fn compact_inputs(&self, dir: &Path) -> Result<Option<CompactInputs>> {
        let Some(rec) = snapshot::read_record(dir)? else {
            return Ok(None);
        };
        let snap = lanternfish_index::Snapshot::open(dir, Some(&rec.manifest_fingerprint))?;
        let unchecked_base = !snap.base().has_doc_sums();
        if rec.overlay.is_none() && self.cfg.nav.is_none() && !unchecked_base && !self.corrupt_seen
        {
            return Ok(None);
        }
        // An I/O error reading the nav files fails the run (it is retried),
        // never reads as "unavailable" (nav LOW finding 6).
        let nav_unavailable = match &self.cfg.nav {
            Some(n) => !NavView::open(snap.as_generation(), n.scheme())?.available(),
            None => false,
        };
        let ov = rec.overlay.as_ref();
        let x = CompactInputs {
            base_docs: u64::from(snap.base().n_docs()),
            overlay_docs: ov.map_or(0, |o| u64::from(o.docs)),
            base_bytes: base_bytes(dir, &rec),
            overlay_bytes: ov.map_or(0, |o| dir_bytes(&dir.join(&o.dir))),
            last_update: self.last_update,
            last_full_build: self.last_full_build,
            since_compact: self.last_compact.unwrap_or(self.started).elapsed(),
            free_bytes: (self.free)(dir),
            floor_bytes: self.cfg.disk_floor_bytes,
            nav_unavailable,
            unchecked_base,
            corrupt_seen: self.corrupt_seen,
        };
        drop(snap);
        Ok(Some(x))
    }
}

/// The first `slot + k × period` (k ≥ 1) after `now`: the next re-enable
/// slot, counted from the slot, never from the run that saw it (a run's
/// start can follow a ref change). A zero period gives `now`.
pub fn next_slot(slot: Instant, period: Duration, now: Instant) -> Instant {
    if period.is_zero() {
        return now;
    }
    let behind = now.saturating_duration_since(slot);
    let k = (behind.as_nanos() / period.as_nanos()) as u32 + 1;
    slot + period.saturating_mul(k)
}

// ------------------------------------------------------------- wake-ups

/// The decision of the loop's trigger, a pure function (design §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Run,
    WaitUntil(Instant),
}

/// The loop's wake-up state.
#[derive(Debug, Clone, Copy)]
pub struct WakeState {
    /// The first wake-up not yet covered by a run.
    pub first: Option<Instant>,
    /// The latest wake-up.
    pub last: Option<Instant>,
    /// The last run's start.
    pub last_run: Option<Instant>,
    /// No run before this (failure backoff).
    pub backoff_until: Option<Instant>,
    /// A run the index writer asked for at this time (the nav re-enable
    /// slot), whatever else wakes the loop.
    pub scheduled: Option<Instant>,
    pub stop: bool,
}

/// When the next run is due.
pub fn trigger(st: &WakeState, now: Instant, cfg: &IndexerConfig) -> Trigger {
    let resync_at = st.last_run.map_or(now, |t| t + cfg.resync);
    let mut due = resync_at;
    if let (Some(first), Some(last)) = (st.first, st.last) {
        due = due.min((last + cfg.debounce).min(first + cfg.max_delay));
    }
    if let Some(s) = st.scheduled {
        due = due.min(s);
    }
    if let Some(b) = st.backoff_until {
        due = due.max(b);
    }
    if now >= due {
        Trigger::Run
    } else {
        Trigger::WaitUntil(due)
    }
}

/// The wake-up seam: the outbox sinks (design §3.2, E2). Every `deliver`
/// sets the dirty mark and returns `Ok` at once, so a failing index never
/// holds back permission rows queued behind ref rows in the outbox.
#[derive(Debug)]
pub struct Wake {
    st: Mutex<WakeState>,
    cv: Condvar,
    /// Set by [`Wake::stop`], for work beside the loop.
    stop: Arc<AtomicBool>,
}

impl Default for Wake {
    fn default() -> Self {
        Wake {
            st: Mutex::new(WakeState {
                first: None,
                last: None,
                last_run: None,
                backoff_until: None,
                scheduled: None,
                stop: false,
            }),
            cv: Condvar::new(),
            stop: Arc::default(),
        }
    }
}

impl Wake {
    /// Mark the index dirty.
    pub fn signal(&self) {
        let now = Instant::now();
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        st.first.get_or_insert(now);
        st.last = Some(now);
        self.cv.notify_all();
    }

    /// Ask for a run at `at` (replaces the previous request; `None`
    /// clears it). The loop sets it after every run from
    /// [`Indexer::nav_reenable_at`].
    pub fn schedule(&self, at: Option<Instant>) {
        self.st.lock().unwrap_or_else(|e| e.into_inner()).scheduled = at;
        self.cv.notify_all();
    }

    /// Ask the loop to stop after its current step.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.st.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        self.cv.notify_all();
    }

    /// Set once the loop is to stop.
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    pub fn stopped(&self) -> bool {
        self.st.lock().unwrap_or_else(|e| e.into_inner()).stop
    }

    /// Block until a run is due (`true`) or the loop must stop (`false`).
    /// On `true` the dirty mark is taken: wake-ups after this point mark
    /// the next run.
    pub fn wait_due(&self, cfg: &IndexerConfig) -> bool {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.stop {
                return false;
            }
            let now = Instant::now();
            match trigger(&st, now, cfg) {
                Trigger::Run => {
                    st.first = None;
                    st.last = None;
                    st.last_run = Some(now);
                    st.backoff_until = None;
                    st.scheduled = None;
                    return true;
                }
                Trigger::WaitUntil(t) => {
                    st = self
                        .cv
                        .wait_timeout(st, t.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
        }
    }

    /// After a run that found the index lock busy (not a failure): mark
    /// dirty again and run once more after [`LOCK_BUSY_RETRY`], a fixed
    /// delay that never grows.
    pub fn retry_soon(&self) {
        self.failed(LOCK_BUSY_RETRY);
    }

    /// After a failed run: mark dirty again and back off.
    pub fn failed(&self, backoff: Duration) {
        let now = Instant::now();
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        st.first.get_or_insert(now);
        st.last.get_or_insert(now);
        st.backoff_until = Some(now + backoff);
    }
}

impl RefChangeSink for Wake {
    fn deliver(&self, batch: &[RefChange]) -> Result<()> {
        if !batch.is_empty() {
            self.signal();
        }
        Ok(())
    }
}

impl RepoEventSink for Wake {
    fn deliver(&self, batch: &[RepoEvent]) -> Result<()> {
        if !batch.is_empty() {
            self.signal();
        }
        Ok(())
    }
}

/// Visibility reads `acl_epoch` from the store per request (§4.3), so an
/// ACL delta needs no action here; it is acknowledged at once.
impl AclSink for Wake {
    fn publish(&self, _delta: &AclDelta) -> Result<()> {
        Ok(())
    }
}

/// The fixed delay before the run after one that found the index lock
/// busy ([`Wake::retry_soon`]) [T].
pub const LOCK_BUSY_RETRY: Duration = Duration::from_secs(5);

/// Exponential failure backoff: 5 s doubling to at most 160 s (`failures`
/// counts consecutive failed or skipped runs) **[T]**.
pub fn backoff(failures: u32) -> Duration {
    let s = 5u64.saturating_mul(1u64 << failures.min(6).saturating_sub(1));
    Duration::from_secs(s.min(300))
}

#[cfg(test)]
mod marker_tests {
    use super::*;

    /// R67 (third design review): kept and superseded lines are told
    /// apart from bare names by a tab, and only when a recorded name
    /// follows, so an index directory named like a tag (`kept x`) never
    /// misparses; the old `kept ` form is still read.
    #[test]
    fn an_index_named_like_a_tag_round_trips() {
        for name in ["index", "kept x", "kept", "superseded\tx", "kept\tx"] {
            let prefix = format!("{name}.old-");
            let m = Marker {
                remove: vec![format!("{prefix}1"), format!("{prefix}2")],
                kept: Some(format!("{prefix}3")),
                superseded: vec![format!("{prefix}4")],
            };
            assert_eq!(parse_marker(&marker_text(&m), &prefix), m, "{name:?}");
            // A marker of only bare names stays bare names.
            let bare = Marker {
                remove: vec![format!("{prefix}5")],
                ..Marker::default()
            };
            assert_eq!(parse_marker(&marker_text(&bare), &prefix), bare, "{name:?}");
        }
        // The old separator is still read.
        let m = parse_marker("index.old-1\nkept index.old-2\n", "index.old-");
        assert_eq!(m.remove, ["index.old-1"]);
        assert_eq!(m.kept.as_deref(), Some("index.old-2"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_core::Engine;

    fn entry(tree: &str) -> RepoEntry {
        RepoEntry {
            repo_id: "a/a".into(),
            host: "h".into(),
            clone_url: "u".into(),
            mirror_path: "/m".into(),
            hash_algo: lanternfish_core::HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: vec![RefEntry {
                name: "refs/heads/main".into(),
                commit: tree.into(),
                root_tree: tree.into(),
            }],
        }
    }

    /// A repository that took too long is left alone for an hour, then two,
    /// up to a day, whatever its content; a full build that took it ends
    /// that.
    #[test]
    fn a_slow_repository_waits_longer_each_time() {
        let mut c = TreeCache::default();
        let e = entry("1");
        let hour = Duration::from_secs(3600);
        for hours in [1, 2, 4, 8, 16, 24, 24] {
            let (_, wait) = c.took_too_long(&e.mirror_path, None);
            assert_eq!(wait, hours * hour);
            assert_eq!(
                c.cause(&entry("2"), true, true),
                Some(&HoldCause::BuildTime)
            );
            let left = c.slow_for(&e.mirror_path).unwrap();
            assert!(left <= wait && left > wait - hour / 2);
            // Its time is over: tried again, and the count goes on.
            c.slow.get_mut(&e.mirror_path).unwrap().until = Instant::now();
            assert_eq!(c.cause(&e, true, true), None);
            assert_eq!(c.slow_for(&e.mirror_path), None);
            assert!(c.holds(&e, true));
        }
        c.built(std::slice::from_ref(&e));
        assert_eq!(c.took_too_long(&e.mirror_path, None).1, hour);
    }

    /// Updates take what a full build has no time for, unless nothing of it
    /// is served (it would need a full build soon) or they had none either.
    #[test]
    fn who_leaves_a_slow_repository_alone() {
        let e = entry("1");
        let slow = Some(&HoldCause::BuildTime);
        // `update`; new content in an update, served and not; held in one.
        for (update, served, unserved, held) in [
            (None, None, slow, true),
            (Some(Out::New), slow, slow, true),
            (Some(Out::All), slow, slow, false),
        ] {
            let mut c = TreeCache::default();
            c.took_too_long(&e.mirror_path, update);
            assert_eq!(c.cause(&e, false, true), served, "{update:?}");
            assert_eq!(c.cause(&e, false, false), unserved, "{update:?}");
            assert_eq!(c.holds(&e, false), held, "{update:?}");
            assert_eq!(c.cause(&e, true, true), slow);
            assert!(!c.holds(&e, true));
        }
    }

    /// Each step leaves out more, so there are few of them.
    #[test]
    fn a_run_never_leaves_out_the_same_again() {
        let mut l = LeftOut::default();
        let m = Path::new("/m");
        let holds = |l: &LeftOut| [l.holds(m, false), l.holds(m, true)];
        assert_eq!(l.cause(m, false), None);
        for (out, held) in [
            (Out::Updates, [true, true]),
            (Out::New, [true, true]),
            (Out::FullBuilds, [true, false]),
            (Out::All, [false, false]),
        ] {
            assert!(l.add(m, out, HoldCause::GitLimit));
            assert!(!l.add(m, out, HoldCause::BuildTime));
            assert!(!l.add(m, Out::Updates, HoldCause::BuildTime));
            assert_eq!(holds(&l), held, "{out:?}");
            assert_eq!(l.cause(m, false), Some(&HoldCause::GitLimit));
            assert_eq!(l.cause(m, true).is_some(), out > Out::Updates);
        }
    }

    /// A full build takes what an overlay had no room for.
    #[test]
    fn a_wait_for_a_full_build_ends_with_one() {
        let e = entry("1");
        let mut c = TreeCache::default();
        c.refuse(
            Refused::Entry(e.mirror_path.clone(), root_trees(&e)),
            Refusal {
                cause: HoldCause::WaitsForRebuild,
                until: Instant::now() + Duration::from_secs(60),
                served_too: false,
            },
        );
        assert_eq!(c.cause(&e, false, true), Some(&HoldCause::WaitsForRebuild));
        assert_eq!(c.cause(&e, true, true), None);
        assert_eq!(c.cause(&entry("2"), false, true), None);
        assert!(c.holds(&e, true) && c.holds(&e, false));
    }

    /// The waits and bounds a release has.
    #[test]
    fn release_values() {
        let s = Duration::from_secs;
        assert_eq!(TreeCache::MAX, 1_048_576);
        assert_eq!(TreeCache::REFUSED_FOR, s(6 * 3600));
        assert_eq!(TreeCache::SLOW_FOR, s(3600));
        assert_eq!(LONGEST_WAIT, s(24 * 3600));
        assert_eq!(FIND_TREE, s(60));
        assert_eq!(LOCK_BUSY_RETRY, s(5));
        let waits = [0, 1, 2, 3, 6, 60].map(|n| backoff(n).as_secs());
        assert_eq!(waits, [5, 5, 10, 20, 160, 160]);
        let waits = [0, 1, 2, 5, 6, u32::MAX].map(|n| growing(s(3600), n).as_secs() / 3600);
        assert_eq!(waits, [1, 1, 2, 16, 24, 24]);
        let c = IndexerConfig::from_config(&Config::parse(CONFIG).unwrap());
        assert_eq!(c.limits, IndexLimits::default());
        assert_eq!(c.disk_floor_bytes, 70 << 30);
        assert_eq!((c.debounce, c.max_delay, c.resync), (s(2), s(10), s(300)));
        let want = CompactPolicy {
            overlay_doc_ratio: 0.05,
            overlay_byte_ratio: 0.10,
            update_cost_ratio: 0.25,
            min_interval: s(3600),
            headroom: 1.2,
        };
        assert_eq!(c.compact, want);
    }

    const CONFIG: &str = r#"
data_dir = "/nonexistent"
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "/nonexistent"
"#;

    /// An indexer over an index of nothing in `dir`, with `free` bytes free.
    fn indexer(dir: &Path, free: u64) -> Indexer {
        let mut c = IndexerConfig::from_config(&Config::parse(CONFIG).unwrap());
        c.index_dir = dir.join("index");
        c.disk_floor_bytes = 0;
        let empty = Manifest {
            format_version: MANIFEST_FORMAT_VERSION,
            tier: TIER.into(),
            repos: Vec::new(),
        };
        SpikeEngine::legacy_d2()
            .index(&empty, &c.index_dir)
            .unwrap();
        Indexer::with_free_space(c, Box::new(move |_| Some(free)))
    }

    /// When a full build may run: the interval since the last one, and room
    /// for a second base above the floor.
    #[test]
    fn a_full_build_waits_for_its_interval_and_for_disk_space() {
        let d = tempfile::tempdir().unwrap();
        let mut ix = indexer(d.path(), u64::MAX);
        let hour = Duration::from_secs(3600);
        let left = ix.rebuild_wait().unwrap().unwrap();
        assert!(left <= hour && left > hour / 2, "{left:?}");
        ix.cfg.compact.min_interval = Duration::ZERO;
        assert_eq!(ix.rebuild_wait().unwrap(), None);
        ix.last_compact = Some(Instant::now());
        ix.cfg.compact.min_interval = hour * 2;
        assert!(ix.rebuild_wait().unwrap().unwrap() > hour);

        ix.cfg.compact.min_interval = Duration::ZERO;
        let rec = snapshot::read_record(&ix.cfg.index_dir).unwrap().unwrap();
        let base = base_bytes(&ix.cfg.index_dir, &rec);
        assert!(base > 0);
        let need = (base as f64 * 1.2) as u64;
        for (floor, free, due) in [
            (0, need, true),
            (0, need - 1, false),
            (1000, need + 1000, true),
            (1000, need + 999, false),
        ] {
            ix.cfg.disk_floor_bytes = floor;
            ix.free = Box::new(move |_| Some(free));
            let want = (!due).then_some(ix.cfg.resync);
            assert_eq!(ix.rebuild_wait().unwrap(), want, "{floor} {free}");
        }
        ix.free = Box::new(|_| None);
        assert_eq!(ix.rebuild_wait().unwrap(), Some(ix.cfg.resync));
    }

    fn run() -> Run {
        Run {
            view: Vec::new(),
            left_out: LeftOut::default(),
            rebuild_for: None,
        }
    }

    /// How long `e` is refused, about.
    fn refused_for(ix: &Indexer, e: &RepoEntry) -> Option<Duration> {
        let r = ix.cache.refusal(e)?;
        Some(r.until.saturating_duration_since(Instant::now()))
    }

    fn about(got: Option<Duration>, want: Duration) -> bool {
        got.is_some_and(|g| g <= want && g + Duration::from_secs(60) > want)
    }

    /// What is left out after a limit: what is new, if anything is; else
    /// what is served, from full builds only if one failed on it.
    #[test]
    fn what_a_limit_leaves_out() {
        let d = tempfile::tempdir().unwrap();
        let (new, old) = (entry("2"), entry("1"));
        for kind in [LimitKind::Size, LimitKind::BuildTime] {
            for (tried, full, out, served_too) in [
                (&new, false, Out::New, false),
                (&new, true, Out::New, false),
                (&old, true, Out::FullBuilds, false),
                (&old, false, Out::All, true),
            ] {
                let at = format!("{kind:?} {full} {out:?}");
                let mut ix = indexer(&d.path().join(&at), u64::MAX);
                let mut run = run();
                run.rebuild_for = Some(new.mirror_path.clone());
                let fails = |ix: &mut Indexer, run: &mut Run| {
                    ix.tried = Tried {
                        full,
                        manifest: vec![tried.clone()],
                        served: vec![old.clone()],
                    };
                    let e = lanternfish_core::Error::GitLimit {
                        git_dir: Some(tried.mirror_path.clone()),
                        kind,
                    };
                    ix.goes_on(run, &e.into()).unwrap()
                };
                assert!(fails(&mut ix, &mut run), "{at}");
                assert_eq!(run.rebuild_for, None, "{at}");
                let (got, cause) = &run.left_out.0[&new.mirror_path].clone();
                assert_eq!(*got, out, "{at}");
                // The same again ends the run.
                assert!(!fails(&mut ix, &mut run), "{at}");
                // The next run holds what is served unless it failed on it.
                assert_eq!(ix.cache.holds(&old, false), !served_too, "{at}");
                if kind == LimitKind::BuildTime {
                    assert_eq!(*cause, HoldCause::BuildTime);
                    let left = ix.cache.slow_for(&new.mirror_path);
                    assert!(about(left, TreeCache::SLOW_FOR * 2), "{at}: {left:?}");
                    assert!(refused_for(&ix, tried).is_none());
                } else {
                    assert_eq!(*cause, HoldCause::GitLimit);
                    assert!(about(refused_for(&ix, tried), TreeCache::REFUSED_FOR));
                    assert_eq!(ix.cache.cause(tried, true, true), Some(cause));
                    assert!(ix.cache.slow_for(&new.mirror_path).is_none());
                }
            }
        }
    }

    /// Changes with no room in an overlay: a full build when one is due and
    /// can take the repository, else they wait until then.
    #[test]
    fn what_a_full_overlay_leaves_out() {
        let d = tempfile::tempdir().unwrap();
        let e = entry("2");
        let full = |ix: &mut Indexer, run: &mut Run, repo: &str| {
            ix.tried = Tried {
                full: false,
                manifest: vec![e.clone()],
                served: Vec::new(),
            };
            let o = lanternfish_index::limits::OverlayFull {
                repo_id: repo.into(),
            };
            ix.goes_on(run, &o.into()).unwrap()
        };
        let hour = Duration::from_secs(3600);
        let mut ix = indexer(d.path(), u64::MAX);
        let mut r = run();
        assert!(full(&mut ix, &mut r, "a/a"));
        assert_eq!(r.rebuild_for, None);
        assert!(about(refused_for(&ix, &e), hour));
        assert_eq!(r.left_out.0[&e.mirror_path].0, Out::Updates);
        assert!(!full(&mut ix, &mut r, "a/a"), "the same again");
        assert!(!full(&mut ix, &mut run(), "a/other"), "not in the run");

        ix.cfg.compact.min_interval = Duration::ZERO;
        let mut r = run();
        assert!(full(&mut ix, &mut r, "a/a"));
        assert_eq!(r.rebuild_for.as_ref(), Some(&e.mirror_path));
        assert!(r.left_out.0.is_empty());

        ix.cache.took_too_long(&e.mirror_path, None);
        ix.cache.took_too_long(&e.mirror_path, None);
        let mut r = run();
        assert!(full(&mut ix, &mut r, "a/a"));
        assert_eq!(r.rebuild_for, None);
        assert!(about(refused_for(&ix, &e), hour * 2));
    }

    /// Compactions that a repository over a limit stops come further and
    /// further apart.
    #[test]
    fn a_compaction_over_a_limit_waits_longer_each_time() {
        let d = tempfile::tempdir().unwrap();
        let mut ix = indexer(d.path(), u64::MAX);
        let e = entry("1");
        let m = Manifest {
            format_version: MANIFEST_FORMAT_VERSION,
            tier: TIER.into(),
            repos: vec![e.clone()],
        };
        let over = |kind| -> anyhow::Error {
            lanternfish_core::Error::GitLimit {
                git_dir: Some(e.mirror_path.clone()),
                kind,
            }
            .into()
        };
        let mut fails =
            |kind| ix.compaction_over_limit(CompactReason::OverlayDocs, &m, &over(kind));
        for hours in [1, 2, 4, 8, 16, 24, 24] {
            assert_eq!(fails(LimitKind::Size), Duration::from_secs(hours * 3600));
        }
        assert_eq!(ix.cache.slow_for(&e.mirror_path), None);
        assert_eq!(ix.compactions_over_limit(), 7);
        ix.built_in_full(&m);
        assert_eq!(
            (ix.compactions_over_limit(), ix.over_limit_until),
            (0, None)
        );
        ix.cfg.compact.min_interval = Duration::ZERO;
        let wait =
            ix.compaction_over_limit(CompactReason::OverlayDocs, &m, &over(LimitKind::BuildTime));
        assert_eq!(wait, Duration::from_secs(60));
        assert!(ix.cache.slow_for(&e.mirror_path).is_some());
        ix.built_in_full(&m);
        assert_eq!(ix.cache.slow_for(&e.mirror_path), None);
    }

    /// The names for the serve role are as the last run left them.
    #[test]
    fn the_file_for_the_serve_role_names_who_is_over_a_limit() {
        let d = tempfile::tempdir().unwrap();
        let mut ix = indexer(d.path(), u64::MAX);
        let dir = ix.cfg.index_dir.clone();
        let key = |n: &str| {
            RepoKey::new(
                lanternfish_scm::model::HostId::new("h").unwrap(),
                lanternfish_scm::model::HostRepoId::new(n).unwrap(),
            )
        };
        assert_eq!(read_over_limit(&dir).unwrap(), BTreeSet::new());
        let isolated = |n: &str, cause: HoldCause| Isolated {
            key: key(n),
            repo_id: n.into(),
            cause,
            held: true,
        };
        ix.last_isolated = vec![
            isolated("1", HoldCause::GitLimit),
            isolated("2", HoldCause::BuildTime),
            isolated("3", HoldCause::WaitsForRebuild),
            isolated("4", HoldCause::MirrorUnbound),
        ];
        ix.tell_over_limit();
        let want: BTreeSet<_> = [key("1"), key("2")].into();
        assert_eq!(read_over_limit(&dir).unwrap(), want);
        // Unreadable: written again.
        std::fs::write(dir.join(OVER_LIMIT_FILE), "{").unwrap();
        assert!(read_over_limit(&dir).is_err());
        ix.tell_over_limit();
        assert_eq!(read_over_limit(&dir).unwrap(), want);
        ix.last_isolated.clear();
        ix.tell_over_limit();
        assert_eq!(read_over_limit(&dir).unwrap(), BTreeSet::new());
        // No index, nothing to say beside it.
        std::fs::remove_dir_all(&dir).unwrap();
        ix.tell_over_limit();
        assert!(!dir.exists());
    }

    /// What is served is held by updates although a full build could not
    /// read it, and left out where the run itself would fail on it.
    #[test]
    fn refused_content_is_held_only_by_runs_that_do_not_read_it() {
        let e = RepoEntry {
            repo_id: "a/a".into(),
            host: "h".into(),
            clone_url: "u".into(),
            mirror_path: "/m".into(),
            hash_algo: lanternfish_core::HashAlgo::Sha1,
            default_branch: "refs/heads/main".into(),
            refs: Vec::new(),
        };
        let mut c = TreeCache::default();
        assert!(c.holds(&e, false) && c.holds(&e, true));
        for (served_too, update_holds) in [(false, true), (true, false)] {
            c.refuse(
                Refused::Entry(e.mirror_path.clone(), Vec::new()),
                Refusal {
                    cause: HoldCause::GitLimit,
                    until: Instant::now() + Duration::from_secs(60),
                    served_too,
                },
            );
            assert_eq!(c.holds(&e, false), update_holds);
            assert!(!c.holds(&e, true));
        }
    }
}

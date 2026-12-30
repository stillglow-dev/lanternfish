//! `[scip]`: precise navigation data in the daemon. A [`Worker`] beside the
//! index role looks through the index store every [`PASS_EVERY`], and the index
//! role publishes what it comes to. **Nothing reads the tables yet**: no tool,
//! no answer, no status and no metric depends on anything here.
//!
//! Without a `[scip]` store none of this exists: no thread, no staging directory
//! and no file. Nothing cleans up either when the store is taken out of the
//! configuration: the tables that were written stay in their segments until those
//! are replaced, and the staging directory stays.
//!
//! # What a future reader must do
//!
//! - **Check that the store is configured before it opens any table.** One that is
//!   there says nothing of that, and none is to be read while it is not.
//! - **Decide by the same `refs` rule as the index role** ([`Refs`]) whether the ref
//!   that it answers for is eligible. A row does not say by which ref it came.
//!
//! # What is eligible
//!
//! It is decided in [`eligible`] and nowhere else: each ref of the served
//! manifest that `[scip] refs` takes, with its commit and the listing that the
//! served generation has for it. When that cannot be found out in full, the pass
//! is left out ([`Skipped`]): a list that is empty or cut short because of an
//! error would withdraw what it lacks.
//!
//! One thing is wrong with a commit alone: its tree has a path twice, which git
//! lets through when it is told not to look (`fsck_objects`, `fsck_skip`). Such a
//! commit has no listing, so nothing can be prepared for it. It stops no other,
//! and a row that it has stays ([`Kept`]). It has one only from other content
//! rules, as a listing is a function of the tree and the rules; the listing of
//! that row is known to the process that saw it, and to none after a restart.
//!
//! # How passes and publishes are ordered
//!
//! - **The index role is the only writer of its index directory, and the worker
//!   the only one who stages there.** Both are of the process that holds
//!   `data_dir/.lock-index` exclusively for its whole life
//!   ([`crate::restore::lock_role`]). A pass takes neither the writer lock nor the
//!   publish lock, but for the moment in which it pins the generation it reads,
//!   as any reader does.
//! - The worker puts the request of a pass into the [`Hand`] and **waits for what
//!   became of it before it begins another pass**. So there is one request at a
//!   time, no publish of an older one is running when a pass returns, and the
//!   preparer knows of each publish before a later request is made.
//! - The index role takes the request into the next update it makes, once. An
//!   update that finds nothing else to do is made for it alone. One that
//!   publishes nothing says so, and the request is gone: the next pass makes it
//!   anew from what the store has then.
//! - **Every other update carries the rows over** ([`Publisher::carry_over`]):
//!   those of the newest request that was published or, before the first one of
//!   this process, those of the table that serves. It is made for each segment
//!   that is written, a compaction right after an update included. No update
//!   goes without one or the other, so none drops a served row. What goes is the
//!   row of a commit that no eligible ref of the new manifest has any more.
//!
//! An update never waits for a pass or for the store, and no failure here is one
//! of the update.
//!
//! # Known limit: rows are kept until a pass says otherwise
//!
//! Before the first pass of a process, and while passes are skipped, every update
//! carries every row over, but for those of the commits that this process knows to
//! have been eligible and that are not any more. A process that has just started
//! knows of none: the row of a ref that was deleted, or that `refs` does not take
//! any more, stays until its first pass is published, and what was withdrawn in the
//! store stays until a pass has seen that. Nothing bounds how long passes can be
//! skipped. The operator sees it by `scip_pass_skipped`, once for each pass that is,
//! with the reason; of the time before the first pass nothing is said.
//!
//! # When
//!
//! Updates that are made for precise data alone are [`PUBLISH_EVERY`] apart, but
//! for one that takes a row away, which does not wait for that.
//!
//! Below the disk floor a request is published **without the rows that it would
//! add** ([`Request::leave_out_additions`]): what it withdraws, gives up and
//! sweeps goes through. A commit whose index has changed loses its old row then.
//! What is left out stays staged, and a repair is due: the preparer still holds
//! the file, so its next pass asks for it again without preparing it anew.
//!
//! - **While a push waits for room too**: the request is published with the
//!   manifest that is served, so what is served does not change, and the run still
//!   ends with [`RunOutcome::DiskFloor`](crate::indexer::RunOutcome::DiskFloor).
//! - **A request that is not published is handed back** to the worker, and the
//!   next pass makes it anew: one that would only add rows, one of which that
//!   cannot be told as the table cannot be read, and one whose update failed.
//! - Such an update writes an overlay as any other does. It takes that much of
//!   what is left below the floor, until the one before is collected.
//!
//! Files are staged only while there is room for one build above the floor. That
//! room is an estimate: 1.2 times the base without its sidecars, which are the
//! navigation file, the table and the prepared files ([`build_room`]).
//!
//! A segment that had to be published with precise data off, or without a row
//! that was asked for, is repaired after [`REPAIR_FIRST`], then after twice as
//! long each time, up to [`REPAIR_MOST`]. Until then only what takes a row away
//! is published.
//!
//! # Who is told
//!
//! The operator's log alone, through [`tell`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::{BlobKey, Manifest, SkipRules};
use lanternfish_index::generation::{Generation, SegmentCache};
use lanternfish_index::scip::Listing;
use lanternfish_index::scip::preparer::{Eligible, Kept, RequestId, Served, StorePreparer};
use lanternfish_index::scip::publish::{Published, Publisher, Request, Wants};
use lanternfish_index::scip::table::{LogKind, OperatorOnly};
use lanternfish_index::snapshot::{SnapshotRecord, read_record};
use lanternfish_nav::scip_store::DirStore;
use lanternfish_scm::policy::Glob;
use roaring::RoaringBitmap;
use serde_json::Value;

use crate::config::{Config, LogLevel};
use crate::indexer::{IndexerConfig, Wake, build_room};
use crate::log;

/// The time from the start of one pass to the next **[T]**.
pub const PASS_EVERY: Duration = Duration::from_secs(5 * 60);
/// The least time between two updates that only add precise data **[T]**.
pub const PUBLISH_EVERY: Duration = Duration::from_secs(5 * 60);
/// The delay of the first repair **[T]**; twice as long after each that was in
/// vain.
pub const REPAIR_FIRST: Duration = Duration::from_secs(60);
/// The longest delay of a repair **[T]**.
pub const REPAIR_MOST: Duration = Duration::from_secs(60 * 60);
/// The refs whose files are listed together.
const LISTED_TOGETHER: usize = 32;

/// The delay of a repair after so many failures in a row.
fn repair_delay(failures: u32) -> Duration {
    REPAIR_FIRST
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(REPAIR_MOST)
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

// ------------------------------------------------------------- settings

/// `[scip]` with a store.
#[derive(Debug, Clone)]
pub struct Settings {
    pub store: PathBuf,
    pub refs: Refs,
    pub index_dir: PathBuf,
    /// The bytes that stay free on the index volume.
    pub floor: u64,
    /// The room for one build above that, as a multiple of the base's size without
    /// its sidecars: an estimate.
    pub headroom: f64,
}

impl Settings {
    /// None when SCIP is off.
    pub fn from_config(cfg: &Config, icfg: &IndexerConfig) -> Result<Option<Settings>> {
        let Some(scip) = &cfg.scip else {
            return Ok(None);
        };
        let refs = Refs(scip.ref_globs()?);
        Ok(scip.store.clone().map(|store| Settings {
            store,
            refs,
            index_dir: cfg.index_dir(),
            floor: icfg.disk_floor_bytes,
            headroom: icfg.compact.headroom,
        }))
    }
}

/// `[scip] refs`: none for each repository's default branch.
#[derive(Debug, Clone, Default)]
pub struct Refs(Option<Vec<Glob>>);

impl Refs {
    fn takes(&self, name: &str, default_branch: &str) -> bool {
        match &self.0 {
            None => name == default_branch,
            Some(globs) => globs.iter().any(|g| g.matches(name)),
        }
    }

    /// The (repository, commit, root tree, ref) of `m` that it takes.
    fn of<'m>(&self, m: &'m Manifest) -> Vec<[&'m str; 4]> {
        let mut of = Vec::new();
        for repo in &m.repos {
            let taken = repo
                .refs
                .iter()
                .filter(|r| self.takes(&r.name, &repo.default_branch));
            of.extend(taken.map(|r| [&*repo.repo_id, &*r.commit, &*r.root_tree, &*r.name]));
        }
        of
    }
}

// ----------------------------------------------------------------- hand

/// What the worker and the index role hand each other.
pub struct Hand<'p> {
    publisher: &'p Publisher,
    st: Mutex<State<'p>>,
    cv: Condvar,
    /// The daemon stops.
    stop: Arc<AtomicBool>,
}

#[derive(Default)]
struct State<'p> {
    /// The request of the last pass, until an update takes it.
    request: Option<(RequestId, Request<'p>)>,
    /// What became of it: none in it when it was not published.
    result: Option<Option<Published>>,
    refs: Refs,
    /// The commits that may have a row, as far as the worker has said.
    known: Vec<Eligible>,
    /// An update could not carry every row over.
    is_lossy: bool,
    /// There is a generation.
    serves: bool,
}

impl std::fmt::Debug for Hand<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hand").finish_non_exhaustive()
    }
}

/// Why [`Hand::wait`] came back.
enum Woken {
    /// It is time.
    Due,
    /// An update lost rows.
    Lossy,
    Stopped,
}

impl<'p> Hand<'p> {
    pub fn new(publisher: &'p Publisher) -> Hand<'p> {
        Hand::stopped_by(publisher, Arc::default())
    }

    /// One whose worker ends once `stop` is set. A worker that waits sees that
    /// at [`stop`](Self::stop) only.
    pub fn stopped_by(publisher: &'p Publisher, stop: Arc<AtomicBool>) -> Hand<'p> {
        Hand {
            publisher,
            st: Mutex::default(),
            cv: Condvar::new(),
            stop,
        }
    }

    /// End the worker, in the middle of a pass too.
    pub fn stop(&self) {
        // Under the lock, so that one that is about to wait does not miss it.
        let _st = lock(&self.st);
        self.stop.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }

    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    // ---- the index role's side

    /// The request that waits for an update.
    pub(crate) fn waiting(&self) -> Option<RequestId> {
        lock(&self.st).request.as_ref().map(|(id, _)| *id)
    }

    /// There is no room: have the request that waits add no row
    /// ([`Request::leave_out_additions`]). Whether it is to be published then.
    pub(crate) fn only_takes_away(&self) -> bool {
        let mut st = lock(&self.st);
        let request = st.request.as_mut().map(|(_, request)| request);
        request.is_some_and(|r| r.leave_out_additions() && r.wants() != Wants::Nothing)
    }

    /// Let `publish` make a generation of `m`, with the request that waits or,
    /// without one, the rows as they are. Without a hand there is no request. What
    /// it gives is of the generation alone.
    pub(crate) fn publish<T>(
        hand: Option<&Hand<'p>>,
        m: &Manifest,
        publish: impl FnOnce(Option<Request<'_>>) -> Result<(T, Published)>,
    ) -> Result<T> {
        let Some(hand) = hand else {
            return publish(None).map(|(made, _)| made);
        };
        let (id, request) = hand.take(m);
        let (made, published) = match publish(Some(request)) {
            Ok((made, published)) => (Ok(made), Some(published)),
            Err(e) => (Err(e), None),
        };
        match (id, published) {
            (Some(_), published) => hand.answer(published),
            (None, Some(published)) => {
                tell(published.events, &mut HashSet::new());
                if published.repair.is_some() {
                    lock(&hand.st).is_lossy = true;
                    hand.cv.notify_all();
                }
            }
            (None, None) => {}
        }
        made
    }

    fn take(&self, m: &Manifest) -> (Option<RequestId>, Request<'p>) {
        let mut st = lock(&self.st);
        // What an eligible ref had and none has in `m`.
        let refs = st.refs.of(m).into_iter();
        let now: HashSet<_> = refs.map(|[repo, commit, ..]| (repo, commit)).collect();
        let gone = |e: &&Eligible| !now.contains(&(&*e.repo, &*e.commit));
        let (id, request) = match st.request.take() {
            Some((id, request)) => (Some(id), request),
            None => (None, self.publisher.carry_over()),
        };
        (id, request.without(st.known.iter().filter(gone)))
    }

    fn answer(&self, result: Option<Published>) {
        lock(&self.st).result = Some(result);
        self.cv.notify_all();
    }

    /// A run of the index role ended. `waiting` is the request that waited when
    /// it began: if it waits still, the run could not publish. `serves`: there is
    /// a generation.
    pub(crate) fn run_ended(&self, waiting: Option<RequestId>, serves: bool) {
        let mut st = lock(&self.st);
        st.serves |= serves;
        let is_it = |id: RequestId| st.request.as_ref().is_some_and(|(of, _)| *of == id);
        if waiting.is_some_and(is_it) {
            st.request = None;
            st.result = Some(None);
        }
        self.cv.notify_all();
    }

    // ---- the worker's side

    /// The commits that a pass is about.
    fn know(&self, eligible: &[Eligible], refs: &Refs) {
        let mut st = lock(&self.st);
        st.refs = refs.clone();
        // Those of passes before may have a row still.
        st.known.extend_from_slice(eligible);
        let mut seen = HashSet::new();
        st.known
            .retain(|e| seen.insert((e.repo.clone(), e.commit.clone(), e.listing)));
    }

    /// How many commits may have a row, as far as is known (tests).
    #[cfg(feature = "test-seams")]
    pub fn known_for_test(&self) -> usize {
        lock(&self.st).known.len()
    }

    /// Only these have a row.
    fn know_only(&self, eligible: &[Eligible]) {
        lock(&self.st).known = eligible.to_vec();
    }

    fn offer(&self, id: RequestId, request: Request<'p>) {
        let mut st = lock(&self.st);
        st.result = None;
        st.request = Some((id, request));
    }

    /// What became of the request; none when the daemon stops first.
    fn wait_result(&self) -> Option<Option<Published>> {
        let mut st = lock(&self.st);
        loop {
            if let Some(result) = st.result.take() {
                return Some(result);
            }
            if self.is_stopped() {
                return None;
            }
            st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Wait until `until`, and for a generation before all.
    fn wait(&self, until: Instant) -> Woken {
        let mut st = lock(&self.st);
        loop {
            if self.is_stopped() {
                return Woken::Stopped;
            }
            let left = until.saturating_duration_since(Instant::now());
            if !st.serves {
                st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
            } else if std::mem::take(&mut st.is_lossy) {
                return Woken::Lossy;
            } else if left.is_zero() {
                return Woken::Due;
            } else {
                let woken = self.cv.wait_timeout(st, left);
                st = woken.unwrap_or_else(PoisonError::into_inner).0;
            }
        }
    }
}

// ------------------------------------------------------------- eligible

/// The served generation, pinned: its segments stay while it is open.
fn open(dir: &std::path::Path) -> Result<Generation> {
    Generation::open_current(dir, &SegmentCache::new()).context("opening the served generation")
}

/// What a listing's identity depends on: repository, commit and root tree.
type ListingOf = [String; 3];

/// The identities of the listings that were made, under these content rules. A
/// listing is a function of the tree and the rules.
#[derive(Default)]
struct Identities {
    rules: Option<SkipRules>,
    /// None for a commit that has no listing.
    of: HashMap<ListingOf, Option<[u8; 32]>>,
    /// The last ones under other rules.
    before: HashMap<ListingOf, [u8; 32]>,
}

/// In the place of the identity of a commit that never had a listing: no row is
/// of it.
const NO_LISTING: [u8; 32] = [0; 32];

const TWICE: &str = "a path is there twice in its tree";

/// Each served ref that `refs` takes, with its commit and the identity of its
/// listing; and those that have none. An error is of all of it: no part is given.
fn eligible(
    g: &Generation,
    refs: &Refs,
    known: &mut Identities,
    stop: &AtomicBool,
) -> Result<(Vec<Eligible>, Vec<Kept>)> {
    let m = g
        .manifest()
        .context("the served generation has no manifest")?;
    if known.rules.as_ref() != Some(g.content_rules()) {
        let old = known.of.drain();
        let old = old.filter_map(|(key, identity)| Some((key, identity?)));
        known.before.extend(old);
        known.rules = Some(g.content_rules().clone());
    }
    let taken = refs.of(m);
    let key = |[repo, commit, tree, _]: [&str; 4]| [repo, commit, tree].map(String::from);
    let live = live_refs(g);
    let mut left = BTreeMap::new();
    for of in &taken {
        let at = live.get(&(of[0], of[3])).copied();
        let at = at.with_context(|| format!("{:?} of {:?} is not served", of[3], of[0]))?;
        if !known.of.contains_key(&key(*of)) {
            left.insert(key(*of), at);
        }
    }
    let left: Vec<_> = left.into_iter().collect();
    for some in left.chunks(LISTED_TOGETHER) {
        let at: Vec<u32> = some.iter().map(|(_, at)| *at).collect();
        for ((key, _), files) in some.iter().zip(files_of(g, &at, stop)?) {
            let identity = listing_of(g, &files)?.map(|listing| *listing.identity());
            known.of.insert(key.clone(), identity);
        }
    }
    let used: HashSet<ListingOf> = taken.iter().map(|of| key(*of)).collect();
    known.of.retain(|key, _| used.contains(key));
    known.before.retain(|key, _| used.contains(key));
    let (mut eligible, mut kept) = (Vec::new(), BTreeMap::new());
    for of in &taken {
        let key = key(*of);
        let identity = known.of[&key];
        let last = known.before.get(&key).copied().unwrap_or(NO_LISTING);
        let commit = Eligible {
            repo: of[0].into(),
            commit: of[1].into(),
            listing: identity.unwrap_or(last),
            ref_name: of[3].into(),
        };
        if identity.is_some() {
            eligible.push(commit);
        } else {
            // Once for all its refs.
            let why = TWICE.into();
            kept.insert(key, Kept { of: commit, why });
        }
    }
    Ok((eligible, kept.into_values().collect()))
}

/// The live refs by repository and name.
fn live_refs(g: &Generation) -> HashMap<(&str, &str), u32> {
    let each = g.live_refs().iter().zip(0..);
    each.map(|(r, at)| ((&*r.repo, &*r.name), at)).collect()
}

/// The files of each of the live refs `at`, as (path, document). A path that a
/// ref has twice is there twice.
fn files_of(g: &Generation, at: &[u32], stop: &AtomicBool) -> Result<Vec<Vec<(u32, u32)>>> {
    let place: HashMap<u32, usize> = at.iter().copied().zip(0..).collect();
    let mut files = vec![Vec::new(); at.len()];
    let (mut expander, mut found) = (g.expander()?, Vec::new());
    for doc in g.docs_of_refs(&at.iter().copied().collect::<RoaringBitmap>())? {
        ensure!(!stop.load(Ordering::Relaxed), STOPPING);
        found.clear();
        expander.occurrences_as_listed(doc, &mut found)?;
        for (r, path) in &found {
            if let Some(n) = place.get(r) {
                files[*n].push((*path, doc));
            }
        }
    }
    Ok(files)
}

/// None when a path is there twice.
fn listing_of(g: &Generation, files: &[(u32, u32)]) -> Result<Option<Listing>> {
    let each = files.iter().map(|(path, doc)| {
        let key: BlobKey = g.blob_key(*doc)?.parse()?;
        Ok((g.path(*path)?.to_string(), key))
    });
    Ok(Listing::new(each.collect::<Result<Vec<_>>>()?))
}

const STOPPING: &str = "the daemon stops";

/// The files of the served commits, from the generation.
///
/// A generation that is open is pinned: when an update replaces it meanwhile, its
/// segments stay on the disk. A pass can take hours, as each read of the store
/// may take a minute. So the generation is not held for the pass: what is
/// eligible is found out before the store is read, and then it is closed. It is
/// opened anew for each commit that is prepared, when its manifest was read, and
/// closed when that commit is done with. **It is held for the reads of one
/// commit's indexes at most**, each of which has its deadline (a minute, and a
/// second for each MiB); one that is late ends the commit.
///
/// The cost is one open for each commit that is prepared, and none for one whose
/// file is of what the store has. An open reads the metadata of the whole base:
/// about 4 ms for an index of 5,000 files and 14 ms for one of 20,000 (a release
/// build on a Linux virtual machine, with the files in the page cache). One open
/// for several commits would be held while the store is read for each of them.
struct Files<'a> {
    dir: &'a std::path::Path,
    open: Option<Generation>,
    /// The documents of the commit that was listed last.
    docs: HashMap<BlobKey, u32>,
    stop: &'a AtomicBool,
}

impl Files<'_> {
    fn check(&self) -> Result<()> {
        ensure!(!self.stop.load(Ordering::Relaxed), STOPPING);
        Ok(())
    }
}

impl Served for Files<'_> {
    type Blob = Cursor<Vec<u8>>;

    fn listing(&mut self, of: &Eligible) -> Result<Listing> {
        self.check()?;
        let g = self.open.insert(open(self.dir)?);
        let at = live_refs(g).get(&(&*of.repo, &*of.ref_name)).copied();
        let at = at.context("its ref is not served any more")?;
        let files = files_of(g, &[at], self.stop)?.pop().unwrap_or_default();
        self.docs.clear();
        for (_, doc) in &files {
            self.docs.insert(g.blob_key(*doc)?.parse()?, *doc);
        }
        listing_of(g, &files)?.context(TWICE)
    }

    fn blob(&mut self, _: &Eligible, id: &BlobKey) -> Result<Self::Blob> {
        self.check()?;
        match (&self.open, self.docs.get(id)) {
            (Some(g), Some(doc)) => Ok(Cursor::new(g.content(*doc)?.to_vec())),
            _ => bail!("a file that was not listed"),
        }
    }

    fn done(&mut self) {
        self.open = None;
        self.docs.clear();
    }
}

// --------------------------------------------------------------- worker

/// Why there is nothing to publish of a pass.
type Skipped = String;

/// What a pass has to know of the served generation.
#[derive(Clone)]
struct Looked {
    /// The generation it is of.
    of: SnapshotRecord,
    eligible: Vec<Eligible>,
    /// Those that cannot be prepared.
    kept: Vec<Kept>,
    /// The room for one build ([`build_room`]). It is that of the base, which
    /// does not change, so it is read once for a generation.
    room: u64,
}

/// What the index store has for the served commits, looked through again and
/// again. One for a [`Hand`].
pub struct Worker<'h, 'p> {
    settings: Settings,
    hand: &'h Hand<'p>,
    preparer: StorePreparer<'p>,
    /// What the last generation that was looked at came to.
    last: Option<Looked>,
    identities: Identities,
    /// The request that was handed over, and the commits it is of.
    asked: Option<(RequestId, Vec<Eligible>)>,
    next_pass: Option<Instant>,
    last_publish: Option<Instant>,
    /// Publishes in a row that want a repair, and when the next one is due.
    failures: u32,
    repair_at: Option<Instant>,
    /// What the last pass told of commits.
    told: HashSet<Told>,
}

impl std::fmt::Debug for Worker<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker").finish_non_exhaustive()
    }
}

impl<'h, 'p> Worker<'h, 'p> {
    pub fn new(settings: Settings, hand: &'h Hand<'p>) -> Worker<'h, 'p> {
        let store = DirStore::new(&settings.store);
        let mut preparer = StorePreparer::new(store, hand.publisher, settings.floor);
        preparer.stop_when(hand.stop.clone());
        Worker {
            settings,
            hand,
            preparer,
            last: None,
            identities: Identities::default(),
            asked: None,
            next_pass: None,
            last_publish: None,
            failures: 0,
            repair_at: None,
            told: HashSet::new(),
        }
    }

    /// The preparer, for its test seams (tests).
    #[cfg(feature = "test-seams")]
    pub fn preparer_for_test(&mut self) -> &mut StorePreparer<'p> {
        &mut self.preparer
    }

    /// When the next pass is due; at once before the first.
    pub fn next_pass(&self) -> Option<Instant> {
        self.next_pass
    }

    /// One pass, at `now`. Whether its request was handed over: then an update is
    /// to be made, and [`settle`](Self::settle) comes before another pass.
    pub fn prepare(&mut self, now: Instant) -> bool {
        if std::mem::take(&mut lock(&self.hand.st).is_lossy) {
            self.repair_after(now);
        }
        self.next_pass = Some(now + PASS_EVERY);
        match self.pass(now) {
            Ok(asks) => asks,
            Err(_) if self.hand.is_stopped() => false,
            Err(why) => {
                let reason = [("reason", Value::from(why))];
                log::event(LogLevel::Warn, "index", "scip_pass_skipped", &reason);
                false
            }
        }
    }

    fn pass(&mut self, now: Instant) -> Result<bool, Skipped> {
        let looked = self.look()?;
        let (eligible, kept) = (&looked.eligible, &looked.kept);
        let kept_too = kept.iter().map(|kept| &kept.of);
        let all: Vec<_> = eligible.iter().chain(kept_too).cloned().collect();
        self.hand.know(&all, &self.settings.refs);
        // Staging must leave the index role what it needs: at the plain floor the
        // next update would go below it, and every one after that be refused.
        self.preparer
            .set_floor(self.settings.floor.saturating_add(looked.room));
        let mut files = Files {
            dir: &self.settings.index_dir,
            open: None,
            docs: HashMap::new(),
            stop: &self.hand.stop,
        };
        let pass = self.preparer.pass_keeping(eligible, kept, &mut files);
        if self.hand.is_stopped() {
            return Err(STOPPING.into());
        }
        let mut told = HashSet::new();
        std::mem::swap(&mut told, &mut self.told);
        self.told = tell(pass.events, &mut told);
        let request = pass.request.ok_or("the serving table cannot be read")?;
        match request.wants() {
            Wants::Nothing => {
                // Whatever was lost is there again. And each row that serves is of
                // a commit of this pass: those of passes before are done with, or
                // they would add up for as long as nothing is published.
                self.hand.know_only(&all);
                (self.failures, self.repair_at) = (0, None);
                return Ok(false);
            }
            Wants::Removal => {}
            Wants::Rows | Wants::Cleanup => {
                let publish_at = self.last_publish.map(|at| at + PUBLISH_EVERY);
                let due = self.repair_at.or(publish_at);
                if let Some(due) = due.filter(|due| now < *due) {
                    self.next_pass = self.next_pass.min(Some(due));
                    return Err("its publish is not due yet".into());
                }
            }
        }
        self.hand.offer(pass.id, request);
        self.asked = Some((pass.id, all));
        Ok(true)
    }

    /// What there is to know of the served generation, which is open only here.
    fn look(&mut self) -> Result<Looked, Skipped> {
        let failed = |e: anyhow::Error| format!("the eligible refs are not known: {e:#}");
        let rec = read_record(&self.settings.index_dir).map_err(failed)?;
        let rec = rec.ok_or("there is no generation yet")?;
        if let Some(last) = self.last.as_ref().filter(|last| last.of == rec) {
            return Ok(last.clone());
        }
        let Settings {
            index_dir, refs, ..
        } = &self.settings;
        let g = open(index_dir).map_err(failed)?;
        let found = eligible(&g, refs, &mut self.identities, &self.hand.stop);
        let (eligible, kept) = found.map_err(failed)?;
        // Another may have replaced `rec`: then all is of that one. It is pinned,
        // so its base is there in full.
        let of = g.record().unwrap_or(&rec).clone();
        let room = build_room(index_dir, &of, self.settings.headroom);
        let looked = Looked {
            of,
            eligible,
            kept,
            room,
        };
        self.last = Some(looked.clone());
        Ok(looked)
    }

    /// Take what became of the request that was handed over, at `now` or, without
    /// one, when that is known. It waits for that; nothing is done when the daemon
    /// stops first.
    pub fn settle(&mut self, now: Option<Instant>) {
        let Some((id, eligible)) = self.asked.take() else {
            return;
        };
        let Some(result) = self.hand.wait_result() else {
            return;
        };
        let now = now.unwrap_or_else(Instant::now);
        let Some(published) = result else {
            // Why is told where it failed.
            self.repair_after(now);
            return;
        };
        self.preparer.after_publish(id, &published);
        self.hand.know_only(&eligible);
        self.last_publish = Some(now);
        let is_unclean = |e: &OperatorOnly| e.clone().for_log().kind == LogKind::Staging;
        let is_whole = published.repair.is_none() && !published.events.iter().any(is_unclean);
        tell(published.events, &mut HashSet::new());
        if is_whole {
            (self.failures, self.repair_at) = (0, None);
            self.next_pass = self.next_pass.max(Some(now + PUBLISH_EVERY));
        } else {
            self.repair_after(now);
        }
    }

    /// Something was lost: have the next pass repair it. One that is due already
    /// is not put off.
    fn repair_after(&mut self, now: Instant) {
        if self.repair_at.is_some_and(|at| now < at) {
            return;
        }
        self.failures = self.failures.saturating_add(1);
        let at = now + repair_delay(self.failures);
        self.repair_at = Some(at);
        self.next_pass = Some(self.next_pass.map_or(at, |next| next.min(at)));
    }

    /// Pass after pass until the daemon stops.
    fn run(&mut self, wake: &Wake) {
        loop {
            match self.hand.wait(self.next_pass.unwrap_or_else(Instant::now)) {
                Woken::Stopped => return,
                Woken::Lossy => {
                    self.repair_after(Instant::now());
                    continue;
                }
                Woken::Due => {}
            }
            if self.prepare(Instant::now()) {
                wake.signal();
                self.settle(None);
            }
        }
    }
}

/// The worker's thread, until the daemon stops. The index role goes on without it
/// if it fails, with the rows as they are, and it begins anew after a while.
pub(crate) fn run_loop(settings: &Settings, hand: &Hand<'_>, wake: &Wake) {
    let mut failures = 0;
    while !hand.is_stopped() {
        let run = || Worker::new(settings.clone(), hand).run(wake);
        if catch_unwind(AssertUnwindSafe(run)).is_ok() {
            return;
        }
        failures += 1;
        log::event(
            LogLevel::Error,
            "index",
            "scip_pass_skipped",
            &[("reason", Value::from("the worker panicked"))],
        );
        lock(&hand.st).request = None;
        let until = Instant::now() + repair_delay(failures);
        while !matches!(hand.wait(until), Woken::Due | Woken::Stopped) {}
    }
}

// ------------------------------------------------------------------ log

/// What was told of a commit: event, repository, commit and reason.
type Told = (&'static str, String, String, String);

/// Write what the library has for the operator to the log: **the one place where
/// its values are opened**. What is in `before` was told already and is not told
/// again. What it told of commits.
fn tell(events: Vec<OperatorOnly>, before: &mut HashSet<Told>) -> HashSet<Told> {
    let mut told = HashSet::new();
    for event in events {
        let record = event.for_log();
        let (level, name) = match record.kind {
            LogKind::Staged if record.file().is_some() => (LogLevel::Info, "scip_prepared"),
            LogKind::Staged | LogKind::NotPrepared if !record.lines().is_empty() => {
                (LogLevel::Warn, "scip_refused")
            }
            LogKind::StoreUnavailable => (LogLevel::Warn, "scip_store_unavailable"),
            _ => (LogLevel::Warn, "scip_not_written"),
        };
        let kind = ("kind", Value::from(record.kind.as_str()));
        let file = record.file().map(String::from);
        if record.lines().is_empty() {
            let mut fields = vec![kind, ("reason", Value::from(record.text()))];
            fields.extend(file.map(|file| ("file", Value::from(file))));
            log::event(level, "index", name, &fields);
            continue;
        }
        for line in record.lines() {
            let of = (
                name,
                line.repo.clone(),
                line.commit.clone(),
                line.why.clone(),
            );
            if !before.contains(&of) {
                let indexes = (!line.indexes.is_empty()).then(|| line.indexes.join(", "));
                let fields = [
                    ("repository", Value::from(&*line.repo)),
                    ("commit", Value::from(&*line.commit)),
                    ("file", Value::from(file.clone().or(indexes))),
                    ("reason", Value::from(&*line.why)),
                    kind.clone(),
                ];
                log::event(level, "index", name, &fields);
            }
            told.insert(of);
        }
    }
    told
}

/// What [`Publisher::start`] had to say.
pub(crate) fn tell_start(event: Option<OperatorOnly>) {
    tell(event.into_iter().collect(), &mut HashSet::new());
}

/// An update that was made for precise data alone failed.
pub(crate) fn not_published(e: &anyhow::Error) {
    let reason = [("reason", Value::from(format!("no update: {e:#}")))];
    log::event(LogLevel::Warn, "index", "scip_not_written", &reason);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repair_waits_longer_each_time() {
        let minutes = [1, 2, 3, 4, 5, 6, 7, 8, 40].map(|n| repair_delay(n).as_secs() / 60);
        assert_eq!(minutes, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }
}

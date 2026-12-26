//! Trees and blobs outside today's catalog (design §5.4).
//!
//! The spike catalog holds only indexed (searchable) files, so "not in the
//! catalog" is not "does not exist": binary, oversized, LFS-pointer,
//! symlink and submodule entries are path-only. [`TreeSource`] lists a
//! visible ref's pinned root tree from the bare mirror instead, through the
//! hardened `lanternfish_core::git` helpers only, and reads blobs and
//! commit ancestry there too.
//!
//! **Only object ids reach git argv** (tree, blob and commit hex that the
//! caller canonicalized or the snapshot pinned), never a caller's path or
//! ref string, and never `rev:path` syntax.
//!
//! **Verdicts are cache-independent.** A listing is classified as a whole
//! on first use, keyed by `(hash algo, tree OID, rules fingerprint)`.
//! Every entry's verdict is a function of the tree's content (plus the catalog, itself a function
//! of the content for a fixed builder): the snapshot's `SkipRules` with an
//! 8 KiB probe where metadata does not settle it, skipped when the catalog
//! already holds the file, under a fixed per-tree probe cap
//! ([`PROBE_CAP`]) rather than the request's budget. Entries past the cap
//! are deterministically `unclassified`. So the answer for a tree OID is
//! the same whether or not another principal listed it first.
//!
//! **Memory is bounded** ([`Room`]): a tree is untrusted, and its own size
//! does not say how long its listing is. A listing within the bounds of the
//! index role ([`lanternfish_core::git::MAX_LISTING_ENTRIES`]) is taken as
//! git writes it, and all listings in memory, cached, in use or being made,
//! share one bound. A listing that finds no room or no time is
//! [`NotListed`], which tools disclose for its ref, never a short listing.
//!
//! **Merge-list item:** the catalog should record path-only entries with
//! their verdict; this module then becomes a catalog view and the mirror
//! reads go away.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::git::child::{self, ChildLimits, LimitKind};
use lanternfish_core::git::{BlobReader, GitRepo, TreeEntry};
use lanternfish_core::{EntryMode, HashAlgo, SkipReason, SkipRules, Verdict};

use crate::admission::CancelToken;
use crate::snapshot::RepoInfo;

/// Content probes per tree listing [T]. Entries that need one past this
/// cap are `unclassified` (counted in `skipped[]`, never dropped).
pub const PROBE_CAP: usize = 4096;

/// Most cached listings before the cache is cleared [T].
const LISTING_CACHE_ENTRIES: usize = 256;
/// Room is taken in pieces of this size.
const ROOM_STEP: usize = 4 << 20;
/// Most trees remembered as too large to list.
const OVER_ENTRIES: usize = 4096;
/// Bytes of an entry beside its path and the items' own array: an object id
/// and what the allocator adds to the two.
const ENTRY_BYTES: usize = 80;

/// What listings may take, all requests together.
#[derive(Debug, Clone, Copy)]
struct Bounds {
    /// Bytes of all listings in memory.
    bytes: usize,
    /// Bytes ([`TreeListing::weight`]) of cached listings before the cache
    /// is cleared: more than the largest single one takes.
    cached: usize,
    /// Bytes one listing may take while others are being made. For more it
    /// waits its turn, so that two large ones never wait for each other's.
    small: usize,
    /// How long one listing may take, content probes included.
    time: Duration,
    /// How long of that it may wait for room.
    wait: Duration,
}

/// The server's bounds [T]. The largest listing the index role lets through
/// takes 700 MiB here, one of 500,000 files about 150 MiB.
const BOUNDS: Bounds = Bounds {
    bytes: 1536 << 20,
    cached: 768 << 20,
    small: 160 << 20,
    time: Duration::from_secs(60),
    wait: Duration::from_secs(30),
};

/// What a tree entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ItemKind {
    /// A regular or executable file.
    File,
    /// A directory.
    Dir,
    /// A symlink (path only, D16).
    Symlink,
    /// A gitlink (not followed, D16).
    Submodule,
    /// Any other mode.
    Other,
}

impl ItemKind {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            ItemKind::File => "file",
            ItemKind::Dir => "dir",
            ItemKind::Symlink => "symlink",
            ItemKind::Submodule => "submodule",
            ItemKind::Other => "other",
        }
    }
}

/// Whether an entry's content is searchable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemVerdict {
    /// Content-searchable (or a directory: not applicable).
    Searchable,
    /// Path only; the wire reason (`file_too_large`, `binary`,
    /// `lfs_pointer`, `symlink`, `submodule`, `unsupported_mode`,
    /// `unclassified`).
    PathOnly(&'static str),
}

impl ItemVerdict {
    /// The reason, if path-only.
    pub fn reason(self) -> Option<&'static str> {
        match self {
            ItemVerdict::Searchable => None,
            ItemVerdict::PathOnly(r) => Some(r),
        }
    }
}

/// The wire name of a skip reason (`too_large` is `file_too_large` in the
/// frozen `skipped[]` set; `excluded`, a `never_index_content` glob, is
/// `excluded_by_config`: the wire never names the pattern).
pub fn reason_name(r: SkipReason) -> &'static str {
    match r {
        SkipReason::TooLarge => "file_too_large",
        SkipReason::Excluded => "excluded_by_config",
        other => other.as_str(),
    }
}

/// The verdict of a fully classified entry.
pub fn verdict_of(v: Verdict) -> ItemVerdict {
    match v.reason() {
        None => ItemVerdict::Searchable,
        Some(r) => ItemVerdict::PathOnly(reason_name(r)),
    }
}

/// One entry of a recursive listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeItem {
    /// Path from the root, UTF-8, `/`-separated.
    pub path: String,
    /// Kind.
    pub kind: ItemKind,
    /// Object id (blob, tree, or the gitlink's commit).
    pub oid: String,
    /// Blob size; `None` for trees and gitlinks.
    pub size: Option<u64>,
    /// Searchable or why not.
    pub verdict: ItemVerdict,
}

/// A whole tree, classified. Items are sorted by path, bytewise.
#[derive(Debug, Clone, Default)]
pub struct TreeListing {
    /// Every entry with a UTF-8 path, directories included.
    pub items: Vec<TreeItem>,
    /// Entries (any kind) whose path is not UTF-8, as raw bytes. They
    /// cannot be named in JSON, so tools count them in `skipped[]`.
    pub non_utf8: Vec<Vec<u8>>,
    /// The same entries with their kind and object id, sorted: enough to
    /// tell whether one holds a given object (`where_else`) without naming
    /// it.
    pub non_utf8_ids: Vec<(Vec<u8>, ItemKind, String)>,
    /// R107: the regular and executable files among them, `(oid, size)`
    /// sorted: their content is never indexed, so `search_code` reads
    /// them to tell whether one would match (never naming it).
    pub non_utf8_blobs: Vec<(String, Option<u64>)>,
    /// Its place in the [`Room`], given back when it is dropped.
    held: Held,
}

impl TreeListing {
    /// About the bytes it takes in memory.
    fn weight(&self) -> usize {
        let raw = std::mem::size_of::<(Vec<u8>, ItemKind, String)>() + 2 * ENTRY_BYTES;
        self.items.capacity() * std::mem::size_of::<TreeItem>()
            + self
                .items
                .iter()
                .map(|i| i.path.len() + ENTRY_BYTES)
                .sum::<usize>()
            // Each is held twice, and once more as a blob.
            + self
                .non_utf8
                .iter()
                .map(|p| 2 * (p.len() + raw))
                .sum::<usize>()
    }

    /// The item at exactly `path`.
    pub fn get(&self, path: &str) -> Option<&TreeItem> {
        self.items
            .binary_search_by(|i| i.path.as_bytes().cmp(path.as_bytes()))
            .ok()
            .map(|i| &self.items[i])
    }
}

/// A tree that was not listed: it is over a bound of a listing, or there
/// was no room or no time for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the tree was not listed ({0})")]
pub struct NotListed(pub &'static str);

/// Whether `e` says that a tree was not listed for its size or the time it
/// takes, rather than that the mirror could not be read.
pub fn not_listed(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.is::<NotListed>()
            || matches!(
                c.downcast_ref(),
                Some(lanternfish_core::Error::GitLimit { .. })
            )
    })
}

/// Whether `e` depends on the tree alone.
fn over_any_bound(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref(),
            Some(lanternfish_core::Error::GitLimit {
                kind: LimitKind::Output,
                ..
            })
        )
    })
}

/// The memory all listings share.
#[derive(Debug)]
struct Room {
    most: usize,
    used: Mutex<usize>,
    freed: Condvar,
}

/// Bytes of a [`Room`], given back on drop. A clone holds none: only tests
/// clone a listing.
#[derive(Debug, Default)]
struct Held(Option<(Arc<Room>, usize)>);

impl Clone for Held {
    fn clone(&self) -> Self {
        Held(None)
    }
}

impl Held {
    /// Change the bytes held; a wait for more ends with `until`.
    fn resize(&mut self, bytes: usize, until: Instant) -> Result<(), NotListed> {
        let Some((room, held)) = &mut self.0 else {
            return Ok(());
        };
        let mut used = lock(&room.used);
        while bytes > *held && *used - *held + bytes > room.most {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(NotListed("memory"));
            }
            used = wait(&room.freed, used, left);
        }
        *used = *used - *held + bytes;
        *held = bytes;
        room.freed.notify_all();
        Ok(())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some((room, held)) = self.0.take() {
            *lock(&room.used) -= held;
            room.freed.notify_all();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Counts and maps of whole values: a panic elsewhere leaves them right.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn wait<'a, T>(c: &Condvar, g: MutexGuard<'a, T>, time: Duration) -> MutexGuard<'a, T> {
    c.wait_timeout(g, time).unwrap_or_else(|e| e.into_inner()).0
}

/// Where trees, blobs and ancestry come from (design §5.1).
pub trait TreeSource: Send + Sync + fmt::Debug {
    /// The classified listing of the tree `tree` in `repo`, under `rules`
    /// (the snapshot's own, [`crate::snapshot::IndexSnapshot::content_rules`]).
    /// `indexed(path)` says whether the snapshot's catalog holds that
    /// path's content (then no probe is needed). Implementations cache by
    /// `(algo, tree, rules fingerprint)`. An error for which [`not_listed`]
    /// holds says that this tree is too much to list, now or at all.
    fn list(
        &self,
        repo: &RepoInfo,
        tree: &str,
        rules: &SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> Result<Arc<TreeListing>>;
    /// The listing of `tree`, if there is one already: nothing is made or
    /// waited for.
    fn listed(&self, repo: &RepoInfo, tree: &str, rules: &SkipRules) -> Option<Arc<TreeListing>> {
        let _ = (repo, tree, rules);
        None
    }
    /// The item at `path` alone, as [`TreeSource::list`] has it, but that
    /// an `unclassified` one is classified here. An error for which
    /// [`not_listed`] holds says that only the listing has it.
    fn find(
        &self,
        repo: &RepoInfo,
        tree: &str,
        path: &str,
        rules: &SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> Result<Option<TreeItem>> {
        let _ = (repo, tree, path, rules, indexed);
        Err(NotListed("no other way to read it").into())
    }
    /// A blob by id (`None` if missing).
    fn read_blob(&self, repo: &RepoInfo, oid: &str) -> Result<Option<Vec<u8>>>;
    /// For each of `tips` (commits of visible refs of `repo`), whether
    /// `commit` is an ancestor of (or equal to) it; `None` when that was not
    /// settled in time or memory, or `cancel` stopped it. An id that is not
    /// a commit reachable from a tip (absent, hidden, or a tag, tree or
    /// blob: never peeled) answers the same for every tip. Object existence
    /// is never a visibility criterion (§4.3): for such an id the work, any
    /// stop included, depends on the tips alone. A git failure is an error,
    /// never `false`.
    fn contains(
        &self,
        repo: &RepoInfo,
        commit: &str,
        tips: &[&str],
        cancel: &CancelToken,
    ) -> Result<Vec<Option<bool>>>;
}

/// [`TreeSource`] over the bare mirrors, with hardened git.
#[derive(Debug)]
pub struct MirrorTrees {
    bounds: Bounds,
    repos: Mutex<HashMap<PathBuf, GitRepo>>,
    listings: Mutex<Listings>,
    /// Signalled when a listing is no longer being made.
    made: Condvar,
    room: Arc<Room>,
    /// Held by the one listing that may grow past [`SMALL_LISTING_BYTES`].
    large: Mutex<bool>,
    large_done: Condvar,
}

/// `(algo, tree, rules fingerprint)`.
type Key = (HashAlgo, String, String);

/// The cached listings, their weight, and the ones being made.
#[derive(Debug, Default)]
struct Listings {
    done: HashMap<Key, Arc<TreeListing>>,
    weight: usize,
    making: HashSet<Key>,
    /// Trees over a bound of any listing, whoever asks and when.
    over: HashSet<Key>,
}

impl Listings {
    fn put(&mut self, key: Key, l: Arc<TreeListing>, most: usize) {
        let w = l.weight();
        if self.done.len() >= LISTING_CACHE_ENTRIES || self.weight + w > most {
            self.clear();
        }
        if w <= most {
            self.weight += w;
            if let Some(old) = self.done.insert(key, l) {
                self.weight -= old.weight();
            }
        }
    }

    fn clear(&mut self) {
        self.done.clear();
        self.weight = 0;
    }
}

/// Marks a listing as being made until it is dropped.
struct Making<'a>(&'a MirrorTrees, Key);

impl Drop for Making<'_> {
    fn drop(&mut self) {
        lock(&self.0.listings).making.remove(&self.1);
        self.0.made.notify_all();
    }
}

/// The turn of the one large listing.
struct Large<'a>(&'a MirrorTrees);

impl Drop for Large<'_> {
    fn drop(&mut self) {
        *lock(&self.0.large) = false;
        self.0.large_done.notify_one();
    }
}

/// The room of a listing while it is made.
struct Growing<'a> {
    trees: &'a MirrorTrees,
    held: Held,
    /// Bytes held, and bytes needed so far.
    has: usize,
    needs: usize,
    large: Option<Large<'a>>,
    /// The end of any wait.
    until: Instant,
}

impl<'a> Growing<'a> {
    fn new(trees: &'a MirrorTrees, until: Instant) -> Self {
        Growing {
            trees,
            held: Held(Some((trees.room.clone(), 0))),
            has: 0,
            needs: 0,
            large: None,
            until,
        }
    }

    fn need(&mut self, more: usize) -> Result<(), NotListed> {
        self.needs += more;
        if self.needs <= self.has {
            return Ok(());
        }
        let want = self.needs + ROOM_STEP;
        if want > self.trees.bounds.small && self.large.is_none() {
            let mut busy = lock(&self.trees.large);
            while *busy {
                let left = self.until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(NotListed("memory"));
                }
                busy = wait(&self.trees.large_done, busy, left);
            }
            *busy = true;
            self.large = Some(Large(self.trees));
        }
        // What nobody uses makes room first.
        if self.held.resize(want, Instant::now()).is_err() {
            lock(&self.trees.listings).clear();
            self.held.resize(want, self.until)?;
        }
        self.has = want;
        Ok(())
    }
}

fn is_hex_oid(s: &str, algo: HashAlgo) -> bool {
    s.len() == algo.hex_len() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn kind_of(mode: EntryMode) -> ItemKind {
    match mode {
        EntryMode::Regular | EntryMode::Executable => ItemKind::File,
        EntryMode::Tree => ItemKind::Dir,
        EntryMode::Symlink => ItemKind::Symlink,
        EntryMode::Gitlink => ItemKind::Submodule,
        EntryMode::Other(_) => ItemKind::Other,
    }
}

impl Default for MirrorTrees {
    fn default() -> Self {
        Self::new()
    }
}

impl MirrorTrees {
    /// An empty source.
    pub fn new() -> Self {
        Self::within(BOUNDS)
    }

    fn within(bounds: Bounds) -> Self {
        MirrorTrees {
            bounds,
            repos: Mutex::default(),
            listings: Mutex::default(),
            made: Condvar::new(),
            room: Arc::new(Room {
                most: bounds.bytes,
                used: Mutex::default(),
                freed: Condvar::new(),
            }),
            large: Mutex::default(),
            large_done: Condvar::new(),
        }
    }

    fn repo(&self, info: &RepoInfo) -> Result<GitRepo> {
        let mut m = self.repos.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = m.get(&info.mirror) {
            return Ok(r.clone());
        }
        let r = GitRepo::open_with(&info.mirror, ChildLimits::REQUEST)?;
        ensure!(r.hash_algo() == info.algo, "mirror hash algo mismatch");
        m.insert(info.mirror.clone(), r.clone());
        Ok(r)
    }

    /// List and classify `tree`, as git writes the listing.
    fn make(
        &self,
        repo: &GitRepo,
        tree: &str,
        rules: &SkipRules,
        indexed: &dyn Fn(&str) -> bool,
        started: Instant,
    ) -> Result<TreeListing> {
        let mut out = TreeListing::default();
        let mut room = Growing::new(self, started + self.bounds.wait);
        let mut probes = 0usize;
        let mut reader = None;
        // An error that is not of git's listing.
        let mut failed = None;
        let listed = repo.ls_tree_each(tree, true, |e| {
            let r = room
                .need(entry_cost(&e))
                .map_err(anyhow::Error::from)
                .and_then(|()| {
                    if started.elapsed() > self.bounds.time {
                        return Err(NotListed("time").into());
                    }
                    classify(&mut out, repo, e, rules, indexed, &mut probes, &mut reader)
                });
            Ok(r.map_err(|e| failed = Some(e)).is_ok())
        });
        if let Some(e) = failed {
            return Err(e);
        }
        listed?;
        out.items
            .sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
        out.non_utf8.sort();
        out.non_utf8_ids.sort();
        out.non_utf8_blobs.sort();
        out.items.shrink_to_fit();
        let mut held = std::mem::take(&mut room.held);
        // Less than was counted, but for a few bytes.
        held.resize(out.weight().min(room.has), started)?;
        out.held = held;
        Ok(out)
    }
}

/// Bytes `e` adds to a listing: its item, twice for the array's growth.
fn entry_cost(e: &TreeEntry) -> usize {
    let item = 2 * std::mem::size_of::<TreeItem>() + ENTRY_BYTES + e.path.len();
    if std::str::from_utf8(&e.path).is_ok() {
        item
    } else {
        2 * item
    }
}

fn classify(
    out: &mut TreeListing,
    repo: &GitRepo,
    e: TreeEntry,
    rules: &SkipRules,
    indexed: &dyn Fn(&str) -> bool,
    probes: &mut usize,
    reader: &mut Option<BlobReader>,
) -> Result<()> {
    let path = match String::from_utf8(e.path) {
        Ok(p) => p,
        Err(raw) => {
            let raw = raw.into_bytes();
            if matches!(e.mode, EntryMode::Regular | EntryMode::Executable) {
                out.non_utf8_blobs.push((e.oid.clone(), e.size));
            }
            out.non_utf8_ids.push((raw.clone(), kind_of(e.mode), e.oid));
            out.non_utf8.push(raw);
            return Ok(());
        }
    };
    let kind = kind_of(e.mode);
    let verdict = if kind == ItemKind::Dir {
        ItemVerdict::Searchable
    } else {
        match rules.pre_classify(e.mode, e.size.unwrap_or(0), path.as_bytes()) {
            Some(v) => verdict_of(v),
            None if indexed(&path) => ItemVerdict::Searchable,
            None if *probes >= PROBE_CAP => ItemVerdict::PathOnly("unclassified"),
            None => {
                *probes += 1;
                probe(repo, reader, rules, e.mode, e.size, &path, &e.oid)?
            }
        }
    };
    out.items.push(TreeItem {
        path,
        kind,
        oid: e.oid,
        size: if kind == ItemKind::Dir { None } else { e.size },
        verdict,
    });
    Ok(())
}

/// The verdict of a file from its first bytes: what classification needs,
/// never the whole blob, which can be up to the content cap.
fn probe(
    repo: &GitRepo,
    reader: &mut Option<BlobReader>,
    rules: &SkipRules,
    mode: EntryMode,
    size: Option<u64>,
    path: &str,
    oid: &str,
) -> Result<ItemVerdict> {
    let r = match reader {
        Some(r) => r,
        None => reader.insert(repo.blob_reader()?),
    };
    let (read, prefix) = r
        .read_prefix(oid, rules.content_probe_len())?
        .with_context(|| format!("blob {oid} missing"))?;
    let size = size.unwrap_or(read);
    Ok(verdict_of(rules.classify(
        mode,
        size,
        path.as_bytes(),
        &prefix,
    )))
}

impl TreeSource for MirrorTrees {
    fn list(
        &self,
        info: &RepoInfo,
        tree: &str,
        rules: &SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> Result<Arc<TreeListing>> {
        ensure!(is_hex_oid(tree, info.algo), "bad tree id");
        let started = Instant::now();
        let key = (info.algo, tree.to_string(), rules.fingerprint());
        let mut c = lock(&self.listings);
        let making = loop {
            if let Some(l) = c.done.get(&key) {
                return Ok(l.clone());
            }
            if c.over.contains(&key) {
                return Err(NotListed("size").into());
            }
            // One request makes it, the others wait for it.
            if c.making.insert(key.clone()) {
                break Making(self, key.clone());
            }
            let left = self.bounds.time.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(NotListed("time").into());
            }
            c = wait(&self.made, c, left);
        };
        drop(c);
        let repo = self.repo(info)?;
        let made = self.make(&repo, tree, rules, indexed, started);
        let mut c = lock(&self.listings);
        let listing = match made {
            Ok(l) => Arc::new(l),
            Err(e) => {
                if over_any_bound(&e) {
                    if c.over.len() >= OVER_ENTRIES {
                        c.over.clear();
                    }
                    c.over.insert(key);
                }
                drop(c);
                return Err(e);
            }
        };
        c.put(key, listing.clone(), self.bounds.cached);
        drop(c);
        drop(making);
        Ok(listing)
    }

    fn listed(&self, info: &RepoInfo, tree: &str, rules: &SkipRules) -> Option<Arc<TreeListing>> {
        let key = (info.algo, tree.to_string(), rules.fingerprint());
        lock(&self.listings).done.get(&key).cloned()
    }

    /// Reads the directories on the way down, and nothing beside them.
    fn find(
        &self,
        info: &RepoInfo,
        tree: &str,
        path: &str,
        rules: &SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> Result<Option<TreeItem>> {
        ensure!(is_hex_oid(tree, info.algo), "bad tree id");
        let repo = self.repo(info)?;
        let mut reader = Some(repo.blob_reader()?);
        let Some((mode, oid)) = reader
            .as_mut()
            .expect("reader")
            .find_in_tree(tree, path.as_bytes())?
        else {
            return Ok(None);
        };
        let kind = kind_of(mode);
        let size = match kind {
            ItemKind::Dir | ItemKind::Submodule => None,
            _ => {
                let r = reader.as_mut().expect("reader");
                let (size, _) = r
                    .read_prefix(&oid, 0)?
                    .with_context(|| format!("blob {oid} missing"))?;
                Some(size)
            }
        };
        let verdict = match kind {
            ItemKind::Dir => ItemVerdict::Searchable,
            _ => match rules.pre_classify(mode, size.unwrap_or(0), path.as_bytes()) {
                Some(v) => verdict_of(v),
                None if indexed(path) => ItemVerdict::Searchable,
                None => probe(&repo, &mut reader, rules, mode, size, path, &oid)?,
            },
        };
        Ok(Some(TreeItem {
            path: path.to_owned(),
            kind,
            oid,
            size,
            verdict,
        }))
    }

    fn read_blob(&self, info: &RepoInfo, oid: &str) -> Result<Option<Vec<u8>>> {
        ensure!(is_hex_oid(oid, info.algo), "bad blob id");
        Ok(self.repo(info)?.blob_reader()?.read(oid)?)
    }

    /// Git is not asked about `commit` before it was seen in a walk from
    /// the tips: a walk from it, or a look at its type, would tell a hidden
    /// commit from an absent one by its time and by being stopped.
    fn contains(
        &self,
        info: &RepoInfo,
        commit: &str,
        tips: &[&str],
        cancel: &CancelToken,
    ) -> Result<Vec<Option<bool>>> {
        ensure!(
            is_hex_oid(commit, info.algo) && tips.iter().all(|t| is_hex_oid(t, info.algo)),
            "bad commit id"
        );
        reach(&self.repo(info)?, commit, tips, cancel, ANCESTRY)
    }
}

/// Limits of one [`TreeSource::contains`]: the time is for all of it.
const ANCESTRY: ChildLimits = ChildLimits {
    memory: ChildLimits::INDEX.memory,
    time: Duration::from_secs(60),
};

fn reach(
    repo: &GitRepo,
    commit: &str,
    tips: &[&str],
    cancel: &CancelToken,
    limits: ChildLimits,
) -> Result<Vec<Option<bool>>> {
    let started = Instant::now();
    let found = walk_finds(repo, commit, tips, cancel, limits)?;
    if found != Some(true) {
        return Ok(vec![found; tips.len()]);
    }
    // It is a commit the caller can see. Which tips have it may be asked.
    let mut out = Vec::with_capacity(tips.len());
    for tip in tips {
        let left = limits.time.saturating_sub(started.elapsed());
        out.push(if left.is_zero() || cancel.check().is_some() {
            None
        } else {
            is_ancestor(
                repo,
                commit,
                tip,
                ChildLimits {
                    time: left,
                    ..limits
                },
            )?
        });
    }
    Ok(out)
}

/// Whether `commit` is among the commits reachable from `tips`; `None` if
/// the walk was stopped before it was found.
fn walk_finds(
    repo: &GitRepo,
    commit: &str,
    tips: &[&str],
    cancel: &CancelToken,
    limits: ChildLimits,
) -> Result<Option<bool>> {
    if tips.is_empty() {
        return Ok(Some(false));
    }
    let mut cmd = repo.command();
    cmd.args(["rev-list", "--stdin"]);
    lists(&mut cmd, commit, tips, cancel, limits)
}

/// Whether `cmd`, given `tips`, writes a line `commit`.
fn lists(
    cmd: &mut Command,
    commit: &str,
    tips: &[&str],
    cancel: &CancelToken,
    limits: ChildLimits,
) -> Result<Option<bool>> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    let child = child::GitChild::spawn(cmd, limits)?;
    let mut stdin = child.take_stdin().context("git has no stdin")?;
    let input: String = tips.iter().flat_map(|t| [t, "\n"]).collect();
    // Not joined: git reads all of it first, or fails, and then its exit
    // status says so.
    std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let mut lines = BufReader::new(child.take_stdout().context("git has no stdout")?);
    let mut line = Vec::new();
    let mut n = 0u32;
    loop {
        line.clear();
        if lines.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.strip_suffix(b"\n") == Some(commit.as_bytes()) {
            return Ok(Some(true));
        }
        n = n.wrapping_add(1);
        if n % 1024 == 0 && cancel.check().is_some() {
            return Ok(None);
        }
    }
    match child.finish() {
        Ok((st, _)) if st.success() => Ok(Some(false)),
        // Never "not found": that would be a silent false negative.
        Ok((st, _)) => bail!("git rev-list failed ({st})"),
        Err(e) => stopped(e).map(|()| None),
    }
}

/// `Ok` for a git child stopped at a limit, which is logged.
fn stopped(e: lanternfish_core::Error) -> Result<()> {
    if matches!(e, lanternfish_core::Error::GitLimit { .. }) {
        crate::oplog::internal_cause("trees.contains", crate::oplog::Cause::kind("git_limit"));
        return Ok(());
    }
    Err(e.into())
}

/// Whether `commit` is an ancestor of (or equal to) `tip`; both are commits
/// the caller can see. `None`: git was stopped at a limit.
fn is_ancestor(
    repo: &GitRepo,
    commit: &str,
    tip: &str,
    limits: ChildLimits,
) -> Result<Option<bool>> {
    let mut cmd = repo.command();
    cmd.args(["merge-base", "--is-ancestor", commit, tip]);
    let st = match child::output(&mut cmd, None, limits, 1 << 10) {
        Ok(o) => o.status,
        Err(e) => return stopped(e).map(|()| None),
    };
    match st.code() {
        Some(0) => Ok(Some(true)),
        Some(1) => Ok(Some(false)),
        // 128 and signals are failures, never "not contained".
        _ => bail!("git merge-base failed ({st})"),
    }
}

#[cfg(test)]
mod tests {
    use lanternfish_core::git::git_cmd;

    use super::*;

    struct Fx {
        _d: tempfile::TempDir,
        info: RepoInfo,
    }

    impl Fx {
        fn new() -> Self {
            let d = tempfile::tempdir().unwrap();
            let mirror = d.path().join("r.git");
            let info = RepoInfo {
                id: "r".into(),
                mirror,
                algo: HashAlgo::Sha1,
                default_ref: None,
                refs: Vec::new(),
            };
            let fx = Fx { _d: d, info };
            fx.git(&["init", "-q", "--bare"], b"");
            fx
        }

        fn git(&self, args: &[&str], input: &[u8]) -> String {
            let mut c = git_cmd(&self.info.mirror)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            c.stdin.take().unwrap().write_all(input).unwrap();
            let out = c.wait_with_output().unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        /// `n` files whose names start with `word`, binary where `binary` says so.
        fn tree(&self, word: &str, n: usize, binary: bool) -> String {
            let content: &[u8] = if binary { b"\0\x01" } else { b"text\n" };
            let b = self.git(&["hash-object", "-w", "--stdin"], content);
            let list: String = (0..n)
                .map(|i| format!("100644 blob {b}\t{word}{i:06}\n"))
                .collect();
            self.git(&["mktree"], list.as_bytes())
        }

        fn list(&self, t: &MirrorTrees, tree: &str) -> Result<Arc<TreeListing>> {
            let rules = SkipRules::LEGACY_D2;
            t.list(&self.info, tree, &rules, &|_| false)
        }
    }

    fn used(t: &MirrorTrees) -> usize {
        *lock(&t.room.used)
    }

    /// Bounds for listings of `n` such files at once, and `cached` kept.
    fn bounds(n: usize, cached: usize) -> Bounds {
        let one = 2 * std::mem::size_of::<TreeItem>() + ENTRY_BYTES + 10;
        Bounds {
            bytes: n * one + ROOM_STEP + 1,
            cached: cached * one,
            small: ROOM_STEP,
            time: Duration::from_secs(60),
            wait: Duration::from_millis(200),
        }
    }

    #[test]
    fn listings_in_memory_share_one_bound_and_give_it_back() {
        let fx = Fx::new();
        let n = 40_000;
        let [a, b, c] = ["a", "b", "c"].map(|w| fx.tree(w, n, false));
        let t = MirrorTrees::within(bounds(n, n));
        let la = fx.list(&t, &a).unwrap();
        assert_eq!(la.items.len(), n);
        assert_eq!(used(&t), la.weight());
        // Held by a request, so its room is not to be had: said, not waited
        // for without end, and nothing of the attempt stays.
        let before = Instant::now();
        let e = fx.list(&t, &b).unwrap_err();
        assert!(not_listed(&e), "{e:#}");
        assert!(before.elapsed() >= Duration::from_millis(150));
        // The refusal emptied the cache, not the request's hands.
        assert_eq!(used(&t), la.weight());
        drop(la);
        assert_eq!(used(&t), 0);
        // Only cached: makes room for the next.
        assert_eq!(fx.list(&t, &b).unwrap().items.len(), n);
        assert_eq!(fx.list(&t, &c).unwrap().items.len(), n);
        assert_eq!(lock(&t.listings).done.len(), 1);
        assert!(!*lock(&t.large));
        assert!(lock(&t.listings).making.is_empty());
    }

    #[test]
    fn the_cache_is_bounded_by_weight() {
        let fx = Fx::new();
        let t = MirrorTrees::within(bounds(10_000, 1_000));
        for i in 0..8 {
            fx.list(&t, &fx.tree(&format!("w{i}"), 400, false)).unwrap();
            let c = lock(&t.listings);
            let sum: usize = c.done.values().map(|l| l.weight()).sum();
            assert_eq!(c.weight, sum);
            assert!(sum > 0 && sum <= t.bounds.cached);
        }
        // One over the bound by itself is given and not kept.
        let big = fx.tree("big", 5_000, false);
        assert_eq!(fx.list(&t, &big).unwrap().items.len(), 5_000);
        assert_eq!(used(&t), lock(&t.listings).weight);
    }

    #[test]
    fn requests_for_one_tree_at_once_make_it_once() {
        let fx = Fx::new();
        let n = 40_000;
        let tree = fx.tree("a", n, false);
        // No room for two.
        let t = MirrorTrees::within(bounds(n, n));
        std::thread::scope(|s| {
            let all: Vec<_> = (0..8)
                .map(|_| s.spawn(|| fx.list(&t, &tree).unwrap()))
                .collect();
            let all: Vec<_> = all.into_iter().map(|h| h.join().unwrap()).collect();
            assert!(all.iter().all(|l| Arc::ptr_eq(l, &all[0])));
        });
    }

    #[test]
    fn a_listing_has_a_deadline_and_an_item_can_still_be_found() {
        let fx = Fx::new();
        let files = fx.tree("a", 100, true);
        let list = format!("040000 tree {files}\tdir\n");
        let tree = fx.git(&["mktree"], list.as_bytes());
        let mut b = bounds(1_000, 1_000);
        b.time = Duration::ZERO;
        let t = MirrorTrees::within(b);
        let e = fx.list(&t, &tree).unwrap_err();
        assert!(not_listed(&e), "{e:#}");
        assert_eq!(used(&t), 0);
        // Later, with time, it is listed: this is not remembered.
        assert!(lock(&t.listings).over.is_empty());

        let whole = fx.list(&MirrorTrees::new(), &tree).unwrap();
        let rules = SkipRules::LEGACY_D2;
        let find = |p: &str| t.find(&fx.info, &tree, p, &rules, &|_| false).unwrap();
        for i in &whole.items {
            assert_eq!(find(&i.path).as_ref(), Some(i));
        }
        assert_eq!(whole.items.len(), 101);
        for absent in ["dir/none", "none", "dir/a000001/x", "dir/a00000"] {
            assert_eq!(find(absent), None, "{absent}");
        }
    }

    /// Within the limits the answer is git's. Once stopped, nothing is
    /// answered "no", and an id that is not reachable from a tip answers the
    /// same whether it is hidden, absent, or not a commit.
    #[test]
    fn a_stopped_ancestry_walk_is_never_a_no_and_never_tells_ids_apart() {
        let fx = Fx::new();
        let tree = fx.tree("a", 1, false);
        let commit = |parent: Option<&str>, msg: &str| {
            let mut a = vec!["-c", "user.name=a", "-c", "user.email=a@x"];
            a.extend(["commit-tree", &tree, "-m", msg]);
            a.extend(parent.iter().flat_map(|p| ["-p", p]));
            fx.git(&a, b"")
        };
        let root = commit(None, "root");
        let left = commit(Some(&root), "left");
        let right = commit(Some(&root), "right");
        let hidden = commit(Some(&root), "hidden");
        let blob = fx.git(&["hash-object", "-w", "--stdin"], b"x");
        let tag = format!("object {root}\ntype commit\ntag t\ntagger T <t@x> 0 +0000\n\nx\n");
        let tag = fx.git(
            &["hash-object", "-t", "tag", "-w", "--stdin"],
            tag.as_bytes(),
        );
        let absent = "0123456789abcdef0123456789abcdef01234567".to_owned();
        let repo = GitRepo::open(&fx.info.mirror).unwrap();
        let tips = [left.as_str(), right.as_str()];
        let ask = |id: &str, cancel: &CancelToken, limits| reach(&repo, id, &tips, cancel, limits);

        let go = CancelToken::new();
        let answer = |id: &str| ask(id, &go, ANCESTRY).unwrap();
        assert_eq!(answer(&root), [Some(true); 2]);
        assert_eq!(answer(&left), [Some(true), Some(false)]);
        let others = [&hidden, &blob, &tag, &tree, &absent];
        for id in others {
            assert_eq!(answer(id), [Some(false); 2], "{id}");
        }

        let mut no_time = ANCESTRY;
        no_time.time = Duration::ZERO;
        let mut no_memory = ANCESTRY;
        no_memory.memory = 1 << 20;
        for limits in [no_time, no_memory] {
            // Git can be done before the clock is looked at.
            for id in others {
                let got = ask(id, &go, limits).unwrap();
                assert!(got == [None; 2] || got == [Some(false); 2], "{id}: {got:?}");
            }
        }
        // Stopped after the walk: the tips are not settled.
        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert_eq!(ask(&root, &cancelled, ANCESTRY).unwrap(), [None; 2]);

        // A walk that has not ended when it is stopped, by its limit or by
        // the caller: not found so far is not "no".
        let endless = |id: &str, cancel: &CancelToken, limits| {
            let mut c = Command::new("sh");
            c.args(["-c", "cat >/dev/null; exec yes \"$0\"", &right]);
            lists(&mut c, id, &tips, cancel, limits).unwrap()
        };
        let mut soon = ANCESTRY;
        soon.time = Duration::from_millis(200);
        assert_eq!(endless(&hidden, &go, soon), None);
        assert_eq!(endless(&hidden, &cancelled, ANCESTRY), None);
        assert_eq!(endless(&right, &go, soon), Some(true));
    }

    /// The values a release runs with. The other tests use small ones, so
    /// they pass whatever these are.
    #[test]
    fn the_bounds_of_a_release() {
        let b = BOUNDS;
        assert_eq!(
            (b.bytes, b.cached, b.small),
            (1536 << 20, 768 << 20, 160 << 20)
        );
        assert_eq!((b.time.as_secs(), b.wait.as_secs()), (60, 30));
        assert_eq!((LISTING_CACHE_ENTRIES, OVER_ENTRIES), (256, 4096));
        assert_eq!(PROBE_CAP, 4096);
        assert_eq!(ANCESTRY.time.as_secs(), 60);
        assert_eq!(ANCESTRY.memory, ChildLimits::INDEX.memory);
    }
}

//! How large the indexed refs of one repository are, before anything of
//! them is indexed.
//!
//! Trees share subtrees, and each ref can list other paths, so neither the
//! size of a repository nor the size of one listing says what an index of it
//! costs. [`measure`] walks
//! the tree objects of all refs together. A tree met again at the same path
//! is not walked again, so what refs share is counted once: hundreds of
//! refs of a large repository cost what they differ in, as they do in the
//! index. It stops at the first bound that is passed, with
//! [`Error::GitLimit`], and holds a few bytes per directory and path.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::child::LimitKind;
use super::{BlobReader, Bounded, GitRepo, MAX_LISTING_ENTRIES, MAX_LISTING_PATH_BYTES};
use crate::error::{Error, Result};
use crate::skip::EntryMode;

/// Raw tree objects kept to be read again, and the most the walk may hold
/// open from a root to where it is **[T]**.
pub(super) const TREE_BYTES: usize = 256 << 20;
/// Deepest directory walked: git's own bound (`core.maxTreeDepth`).
const MAX_DEPTH: usize = 2048;
/// Subdirectories asked for at once, each of at most this many bytes: a
/// round trip to git for each would take most of the time.
const AHEAD: usize = 64;
const AHEAD_BYTES: u64 = 1 << 20;

/// Bounds of the indexed refs of one repository **[T]**.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepoLimits {
    /// Entries of one ref's listing, directories included.
    pub listing_entries: u64,
    /// Path bytes of one ref's listing.
    pub listing_path_bytes: u64,
    /// Different paths over all refs, directories included.
    pub paths: u64,
    /// Bytes of those paths.
    pub path_bytes: u64,
    /// Different directories over all refs: the same content at two paths,
    /// or two contents at one path, are two.
    pub dirs: u64,
    /// Entries of those directories.
    pub dir_entries: u64,
    /// Entries of every ref's listing together: a full build lists each.
    pub listed: u64,
    /// How long the walk may take.
    pub time: Duration,
}

impl RepoLimits {
    /// What the index role takes. A listing is bounded as the server bounds
    /// it, so what is indexed can be listed. The others leave room for
    /// 500,000 files on 200 refs with half of all directories different
    /// from ref to ref: 5.4 million directories with 61 million entries,
    /// 110 million listed. The last also bounds how long a full build can
    /// take for one repository.
    pub const INDEX: RepoLimits = RepoLimits {
        listing_entries: MAX_LISTING_ENTRIES as u64,
        listing_path_bytes: MAX_LISTING_PATH_BYTES,
        paths: 4_000_000,
        path_bytes: 512 << 20,
        dirs: 16_000_000,
        dir_entries: 128_000_000,
        listed: 400_000_000,
        time: Duration::from_secs(1800),
    };
}

/// What [`measure`] counted, in the terms of [`RepoLimits`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepoSize {
    /// Different paths over all refs.
    pub paths: u64,
    /// Bytes of those paths.
    pub path_bytes: u64,
    /// Different directories.
    pub dirs: u64,
    /// Entries of those directories.
    pub dir_entries: u64,
    /// Entries of all listings together.
    pub listed: u64,
}

impl RepoSize {
    /// Whether all but [`RepoSize::listed`] is within `limits`.
    fn trees_within(&self, limits: &RepoLimits) -> bool {
        self.dirs <= limits.dirs
            && self.dir_entries <= limits.dir_entries
            && self.paths <= limits.paths
            && self.path_bytes <= limits.path_bytes
    }
}

/// Size of the listing below one tree.
#[derive(Debug, Clone, Copy, Default)]
struct Below {
    entries: u64,
    path_bytes: u64,
}

/// A directory being walked.
struct Dir {
    tree: u32,
    raw: Rc<[u8]>,
    at: usize,
    /// Up to where its subdirectories were read ahead.
    ahead: usize,
    /// Identifies the path.
    path: u64,
    /// Length of the path with its `/`, 0 for the root.
    prefix: u64,
    /// Length of its own name.
    name: u64,
    below: Below,
}

struct Walk<'a> {
    repo: &'a GitRepo,
    reader: BlobReader,
    limits: &'a RepoLimits,
    end: Instant,
    hash: RandomState,
    /// Object id to number; the size below it once it is known.
    ids: HashMap<Box<[u8]>, u32>,
    below: Vec<Option<Below>>,
    /// `(tree, path)` walked.
    placed: HashSet<(u32, u64)>,
    paths: HashSet<u64>,
    kept: HashMap<u32, Rc<[u8]>>,
    kept_bytes: usize,
    size: RepoSize,
}

/// Measure the trees `roots` (hex ids) of `repo` together:
/// [`Error::GitLimit`] when they pass one of `limits`.
pub fn measure(repo: &GitRepo, roots: &[&str], limits: &RepoLimits) -> Result<RepoSize> {
    Ok(measure_each(repo, roots, limits)?.0)
}

/// [`measure`], with the size of each root's own listing.
fn measure_each(
    repo: &GitRepo,
    roots: &[&str],
    limits: &RepoLimits,
) -> Result<(RepoSize, Vec<Below>)> {
    let mut w = Walk {
        repo,
        reader: repo.blob_reader()?,
        limits,
        end: Instant::now() + limits.time,
        hash: RandomState::new(),
        ids: HashMap::new(),
        below: Vec::new(),
        placed: HashSet::new(),
        paths: HashSet::new(),
        kept: HashMap::new(),
        kept_bytes: 0,
        size: RepoSize::default(),
    };
    let mut each = Vec::with_capacity(roots.len());
    for root in roots {
        let id = unhex(root).ok_or_else(|| Error::Invalid(format!("bad object id {root:?}")))?;
        let below = w.root(&id)?;
        w.size.listed = w.size.listed.saturating_add(below.entries);
        w.within(w.size.listed, limits.listed)?;
        each.push(below);
    }
    Ok((w.size, each))
}

/// The size of a repository as last measured, so that a push costs what it
/// changed. What is added to it is an upper bound: nothing is taken off for
/// what a push removes. When that bound passes a limit all is measured
/// again.
#[derive(Debug, Clone, Default)]
pub struct Measured {
    size: RepoSize,
    /// Per ref: its root tree and the size of its listing.
    refs: HashMap<String, (String, Below)>,
}

impl Measured {
    /// Measure `refs`, `(name, root tree)`, of `repo` ([`measure`]), from
    /// `last`, an earlier measure of the same repository.
    pub fn of(
        repo: &GitRepo,
        refs: &[(&str, &str)],
        limits: &RepoLimits,
        last: Option<Measured>,
    ) -> Result<Measured> {
        if let Some(last) = last
            // A tree that is gone since says nothing about this one.
            && let Ok(Some(m)) = last.grown(repo, refs, limits)
        {
            return Ok(m);
        }
        let roots: Vec<&str> = refs.iter().map(|r| r.1).collect();
        let (size, each) = measure_each(repo, &roots, limits)?;
        let refs = refs
            .iter()
            .zip(each)
            .map(|(r, b)| (r.0.to_owned(), (r.1.to_owned(), b)))
            .collect();
        Ok(Measured { size, refs })
    }

    /// What was measured.
    pub fn size(&self) -> RepoSize {
        self.size
    }

    /// `None`: the bound is over a limit, or nothing was measured.
    fn grown(
        self,
        repo: &GitRepo,
        refs: &[(&str, &str)],
        limits: &RepoLimits,
    ) -> Result<Option<Measured>> {
        let known: HashMap<&str, Below> =
            self.refs.values().map(|(t, b)| (t.as_str(), *b)).collect();
        // A ref that is new is most like the first one.
        let first = refs.iter().find_map(|r| self.refs.get(r.0));
        let Some(first) = first else {
            return Ok(None);
        };
        let mut size = RepoSize {
            listed: 0,
            ..self.size
        };
        // These can be lower ones than the last.
        if !size.trees_within(limits) {
            return Ok(None);
        }
        let mut reader = None;
        let mut new = HashMap::with_capacity(refs.len());
        for (name, root) in refs {
            let below = match known.get(root) {
                Some(b) => *b,
                None => {
                    let (old, below) = self.refs.get(*name).unwrap_or(first);
                    let reader = match &mut reader {
                        Some(r) => r,
                        None => reader.insert(repo.blob_reader()?),
                    };
                    let Some(more) = changed(reader, old, root, &mut size, limits)? else {
                        return Ok(None);
                    };
                    add(*below, 0, more)
                }
            };
            size.listed = size.listed.saturating_add(below.entries);
            if size.listed > limits.listed
                || below.entries > limits.listing_entries
                || below.path_bytes > limits.listing_path_bytes
            {
                return Ok(None);
            }
            new.insert((*name).to_owned(), ((*root).to_owned(), below));
        }
        Ok(Some(Measured { size, refs: new }))
    }
}

/// Count the directories of `new` that `old` does not have at the same
/// path, into `size`: `None` when that passes a limit. Returns what is in
/// them, at least what the listing grew by.
fn changed(
    reader: &mut BlobReader,
    old: &str,
    new: &str,
    size: &mut RepoSize,
    limits: &RepoLimits,
) -> Result<Option<Below>> {
    let mut more = Below::default();
    let mut todo = vec![(Some(old.to_owned()), new.to_owned(), 0u64, 0usize)];
    while let Some((old, new, prefix, depth)) = todo.pop() {
        let mut read = |id: &str| match reader.read_tree(id, TREE_BYTES as u64)? {
            Some(Bounded::Content(raw)) => Ok(Some(raw)),
            Some(Bounded::TooLarge(_)) => Ok(None),
            None => Err(Error::Git(format!("missing tree {id}"))),
        };
        let old_raw = match &old {
            Some(id) => read(id)?,
            None => Some(Vec::new()),
        };
        let (Some(old_raw), Some(raw)) = (old_raw, read(&new)?) else {
            return Ok(None);
        };
        let id_len = new.len() / 2;
        let malformed = || Error::Git(format!("malformed tree {new}"));
        let mut had = HashMap::new();
        let mut at = 0;
        while at < old_raw.len() {
            let (tree, name, id, next) = entry(&old_raw, at, id_len).ok_or_else(malformed)?;
            had.insert(name, (tree, id));
            at = next;
        }
        size.dirs += 1;
        let mut at = 0;
        while at < raw.len() {
            let (tree, name, id, next) = entry(&raw, at, id_len).ok_or_else(malformed)?;
            at = next;
            let len = prefix + name.len() as u64;
            size.dir_entries += 1;
            more.entries += 1;
            more.path_bytes += len;
            let was = had.get(name);
            if was.is_none() {
                size.paths += 1;
                size.path_bytes += len;
            }
            if tree && was != Some(&(true, id)) {
                let old = was.filter(|w| w.0).map(|w| hex(w.1));
                todo.push((old, hex(id), len + 1, depth + 1));
            }
        }
        if !size.trees_within(limits) || depth >= MAX_DEPTH {
            return Ok(None);
        }
    }
    Ok(Some(more))
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    s.as_bytes()
        .chunks(2)
        .map(|p| Some(digit(p[0])? << 4 | digit(*p.get(1)?)?))
        .collect()
}

fn hex(id: &[u8]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// The entry at `at` of a raw tree object, and where the next one starts:
/// `(is a tree, name, id, next)`.
fn entry(raw: &[u8], at: usize, id_len: usize) -> Option<(bool, &[u8], &[u8], usize)> {
    let (mode, name, id, next) = raw_entry(raw, at, id_len)?;
    Some((matches!(mode, b"40000" | b"040000"), name, id, next))
}

/// `(mode, name, id, next)`.
type RawEntry<'a> = (&'a [u8], &'a [u8], &'a [u8], usize);

/// [`entry`] with the mode as it is written.
fn raw_entry(raw: &[u8], at: usize, id_len: usize) -> Option<RawEntry<'_>> {
    let rest = &raw[at..];
    let space = rest.iter().position(|&b| b == b' ')?;
    let nul = space + rest[space..].iter().position(|&b| b == 0)?;
    let id = rest.get(nul + 1..nul + 1 + id_len)?;
    Some((
        &rest[..space],
        &rest[space + 1..nul],
        id,
        at + nul + 1 + id_len,
    ))
}

/// Mode and hex id of the entry `name` of a raw tree object.
pub(super) fn find_entry(
    raw: &[u8],
    name: &[u8],
    id_len: usize,
) -> Result<Option<(EntryMode, String)>> {
    let malformed = || Error::Git("malformed tree".into());
    let mut at = 0;
    while at < raw.len() {
        let (mode, n, id, next) = raw_entry(raw, at, id_len).ok_or_else(malformed)?;
        if n == name {
            let mode = std::str::from_utf8(mode)
                .ok()
                .and_then(EntryMode::from_octal)
                .ok_or_else(malformed)?;
            return Ok(Some((mode, hex(id))));
        }
        at = next;
    }
    Ok(None)
}

impl Walk<'_> {
    fn stop(&self, kind: LimitKind) -> Error {
        Error::GitLimit {
            git_dir: Some(self.repo.git_dir().to_path_buf()),
            kind,
        }
    }

    fn within(&self, n: u64, limit: u64) -> Result<()> {
        if n > limit {
            return Err(self.stop(LimitKind::Size));
        }
        Ok(())
    }

    fn number(&mut self, id: &[u8]) -> u32 {
        if let Some(&n) = self.ids.get(id) {
            return n;
        }
        let n = self.below.len() as u32;
        self.ids.insert(id.into(), n);
        self.below.push(None);
        n
    }

    fn read(&mut self, tree: u32, id: &[u8]) -> Result<Rc<[u8]>> {
        if let Some(raw) = self.kept.get(&tree) {
            return Ok(Rc::clone(raw));
        }
        if Instant::now() >= self.end {
            return Err(self.stop(LimitKind::Time));
        }
        let id = hex(id);
        let raw: Rc<[u8]> = match self.reader.read_tree(&id, TREE_BYTES as u64)? {
            Some(Bounded::Content(raw)) => raw.into(),
            Some(Bounded::TooLarge(_)) => return Err(self.stop(LimitKind::Size)),
            None => return Err(Error::Git(format!("missing tree {id}"))),
        };
        self.make_room(raw.len());
        self.keep(tree, Rc::clone(&raw));
        Ok(raw)
    }

    fn make_room(&mut self, bytes: usize) {
        if self.kept_bytes + bytes > TREE_BYTES {
            self.kept.clear();
            self.kept_bytes = 0;
        }
    }

    fn keep(&mut self, tree: u32, raw: Rc<[u8]>) {
        self.kept_bytes += raw.len();
        self.kept.insert(tree, raw);
    }

    /// Read the next subdirectories of `dir` that were never read.
    fn read_ahead(&mut self, dir: &mut Dir, id_len: usize) -> Result<()> {
        let mut want: Vec<(u32, String)> = Vec::new();
        while dir.ahead < dir.raw.len() && want.len() < AHEAD {
            let Some((is_tree, _, id, next)) = entry(&dir.raw, dir.ahead, id_len) else {
                break;
            };
            dir.ahead = next;
            if is_tree && !self.ids.contains_key(id) {
                want.push((self.number(id), hex(id)));
            }
        }
        if want.len() < 2 {
            return Ok(());
        }
        self.make_room(AHEAD * AHEAD_BYTES as usize);
        let ids: Vec<&str> = want.iter().map(|w| w.1.as_str()).collect();
        let raws = self.reader.read_trees(&ids, AHEAD_BYTES)?;
        for ((tree, _), raw) in want.iter().zip(raws) {
            if let Some(Bounded::Content(raw)) = raw {
                self.keep(*tree, raw.into());
            }
        }
        Ok(())
    }

    /// Walk the root tree `id`, unless an earlier ref has it.
    fn root(&mut self, id: &[u8]) -> Result<Below> {
        let id_len = id.len();
        let tree = self.number(id);
        if !self.placed.insert((tree, 0)) {
            return Ok(self.below[tree as usize].unwrap_or_default());
        }
        self.size.dirs += 1;
        let raw = self.read(tree, id)?;
        let mut open = raw.len();
        let mut stack = vec![Dir {
            tree,
            raw,
            at: 0,
            ahead: 0,
            path: 0,
            prefix: 0,
            name: 0,
            below: Below::default(),
        }];
        while let Some(dir) = stack.last_mut() {
            if dir.at == dir.raw.len() {
                let (done, name) = (dir.below, dir.name);
                self.below[dir.tree as usize] = Some(done);
                open -= dir.raw.len();
                stack.pop();
                let Some(parent) = stack.last_mut() else {
                    return Ok(done);
                };
                parent.below = add(parent.below, name, done);
                let below = parent.below;
                self.listing_within(below)?;
                continue;
            }
            if dir.at == dir.ahead {
                self.read_ahead(dir, id_len)?;
            }
            let raw = Rc::clone(&dir.raw);
            let (is_tree, name, id, next) = entry(&raw, dir.at, id_len).ok_or_else(|| {
                Error::Git(format!(
                    "malformed tree in {}",
                    self.repo.git_dir().display()
                ))
            })?;
            dir.at = next;
            let len = name.len() as u64;
            dir.below.entries += 1;
            dir.below.path_bytes += len;
            let (below, path_len) = (dir.below, dir.prefix + len);
            // Never 0, the root's.
            let path = self.hash.hash_one((dir.path, name)) | 1;
            self.listing_within(below)?;
            self.size.dir_entries += 1;
            self.within(self.size.dir_entries, self.limits.dir_entries)?;
            if self.paths.insert(path) {
                self.size.paths += 1;
                self.size.path_bytes += path_len;
                self.within(self.size.paths, self.limits.paths)?;
                self.within(self.size.path_bytes, self.limits.path_bytes)?;
            }
            if !is_tree {
                continue;
            }
            let tree = self.number(id);
            if !self.placed.insert((tree, path)) {
                // Walked here for an earlier ref: its size is known, as a
                // tree cannot hold itself.
                let known = self.below[tree as usize].unwrap_or_default();
                if let Some(dir) = stack.last_mut() {
                    dir.below = add(dir.below, len, known);
                    let below = dir.below;
                    self.listing_within(below)?;
                }
                continue;
            }
            self.size.dirs += 1;
            self.within(self.size.dirs, self.limits.dirs)?;
            let raw = self.read(tree, id)?;
            open += raw.len();
            if stack.len() == MAX_DEPTH || open > TREE_BYTES {
                return Err(self.stop(LimitKind::Size));
            }
            stack.push(Dir {
                tree,
                raw,
                at: 0,
                ahead: 0,
                path,
                prefix: path_len + 1,
                name: len,
                below: Below::default(),
            });
        }
        Ok(Below::default())
    }

    fn listing_within(&self, b: Below) -> Result<()> {
        self.within(b.entries, self.limits.listing_entries)?;
        self.within(b.path_bytes, self.limits.listing_path_bytes)
    }
}

/// `dir` with what is below its subdirectory of a name of `name` bytes.
fn add(dir: Below, name: u64, sub: Below) -> Below {
    let prefix = sub.entries.saturating_mul(name + 1);
    Below {
        entries: dir.entries.saturating_add(sub.entries),
        path_bytes: dir
            .path_bytes
            .saturating_add(sub.path_bytes)
            .saturating_add(prefix),
    }
}

//! Bounded-memory postings accumulation for [`crate::IndexBuilder`].
//!
//! The builder feeds one `(gram, doc)` pair per distinct gram of each
//! document, in increasing doc order. [`PostingsBuffer`] keeps pairs in a flat
//! in-memory buffer; when the buffer reaches its memory budget it is sorted
//! by `(gram, doc)` and written to disk as a *sorted run*. At the end,
//! [`PostingsBuffer::into_groups`] yields every gram once, in ascending gram
//! order, with its full doc list in ascending doc order:
//!
//! - with no runs (everything fit in the budget), straight from the sorted
//!   buffer;
//! - otherwise by a k-way merge of the runs (the remainder of the buffer is
//!   spilled as the last run). At most [`MAX_FAN_IN`] runs are merged at
//!   once; more runs are first merged level by level into larger runs, so the
//!   number of open files stays bounded.
//!
//! Both paths produce the same `(gram, docs)` sequence: a gram's pairs are
//! sorted by doc within a run, every doc in run `r` precedes every doc in run
//! `r + 1` (docs arrive in increasing order), and the merge concatenates a
//! gram's lists in run order. So the index written from the groups is
//! byte-identical whatever the budget (tested in `build.rs`).
//!
//! Run file format (little-endian, private to one build): a sequence of
//! groups, each `key (Key::WIDTH bytes) | count (LEB128) | first doc
//! (LEB128) | count - 1 doc deltas (LEB128)`. Run files live in a scratch
//! directory inside the index directory that is removed when the buffer is
//! dropped (on success and on error alike).

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rayon::slice::ParallelSliceMut;

use crate::scheme::GramKey;

/// Name of the scratch directory (inside the index directory) that holds
/// sorted runs during a build.
pub const SPILL_DIR: &str = "postings-spill.tmp";

/// Most runs merged at once (bounds open file descriptors).
pub const MAX_FAN_IN: usize = 32;

/// Default postings memory budget: 4 GiB.
pub const DEFAULT_MEMORY_BUDGET: usize = 4 << 30;

/// Environment variable that overrides the default budget, in MiB.
pub const MEMORY_BUDGET_ENV: &str = "LANTERNFISH_INDEX_MEMORY_MB";

/// The default budget, or `$LANTERNFISH_INDEX_MEMORY_MB` MiB when set.
pub fn default_memory_budget() -> Result<usize> {
    match std::env::var(MEMORY_BUDGET_ENV) {
        Ok(v) => {
            let mb: usize = v
                .trim()
                .parse()
                .with_context(|| format!("{MEMORY_BUDGET_ENV}={v:?} is not a number of MiB"))?;
            Ok(mb.saturating_mul(1 << 20))
        }
        Err(_) => Ok(DEFAULT_MEMORY_BUDGET),
    }
}

/// Statistics of one build's spilling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpillStats {
    /// Sorted runs written from the buffer.
    pub runs: u64,
    /// Intermediate runs written by multi-level merges.
    pub merged_runs: u64,
    /// Bytes written to run files (all levels).
    pub spilled_bytes: u64,
    /// Pairs accumulated in total.
    pub pairs: u64,
}

/// Accumulates `(gram, doc)` pairs under a memory budget.
#[derive(Debug)]
pub struct PostingsBuffer<K: GramKey> {
    buf: Vec<(K, u32)>,
    /// Pairs the buffer may hold before it spills (at least 1).
    cap_pairs: usize,
    scratch: Scratch,
    runs: Vec<PathBuf>,
    next_run: u64,
    last_doc: Option<u32>,
    stats: SpillStats,
}

/// The scratch directory; removed on drop.
#[derive(Debug)]
struct Scratch {
    dir: PathBuf,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Best effort: a leftover directory is harmless (and removed on the
        // next build into the same index dir).
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl<K: GramKey> PostingsBuffer<K> {
    /// A buffer whose pairs use at most about `budget_bytes`, spilling into
    /// `<index_dir>/`[`SPILL_DIR`]. A stale scratch directory from an
    /// interrupted build is removed.
    pub fn new(index_dir: &Path, budget_bytes: usize) -> Result<Self> {
        let dir = index_dir.join(SPILL_DIR);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("removing stale {}", dir.display()))?;
        }
        let pair = std::mem::size_of::<(K, u32)>();
        Ok(PostingsBuffer {
            buf: Vec::new(),
            cap_pairs: (budget_bytes / pair).max(1),
            scratch: Scratch { dir },
            runs: Vec::new(),
            next_run: 0,
            last_doc: None,
            stats: SpillStats::default(),
        })
    }

    /// Add the grams of `doc`. Docs must arrive in strictly increasing order.
    pub fn add_doc(&mut self, doc: u32, keys: &[K]) -> Result<()> {
        if let Some(last) = self.last_doc {
            ensure!(doc > last, "postings: doc {doc} after doc {last}");
        }
        self.last_doc = Some(doc);
        for &k in keys {
            if self.buf.len() >= self.cap_pairs {
                self.spill()?;
            }
            if self.buf.len() == self.buf.capacity() {
                // Grow by doubling, but never past the budget.
                let want = (self.buf.capacity() * 2).clamp(1024, self.cap_pairs.max(1024));
                let want = want.min(self.cap_pairs).max(self.buf.len() + 1);
                self.buf.reserve_exact(want - self.buf.len());
            }
            self.buf.push((k, doc));
        }
        self.stats.pairs += keys.len() as u64;
        Ok(())
    }

    fn new_run_path(&mut self) -> Result<PathBuf> {
        if self.next_run == 0 {
            std::fs::create_dir_all(&self.scratch.dir)
                .with_context(|| format!("creating {}", self.scratch.dir.display()))?;
        }
        let p = self.scratch.dir.join(format!("run-{:06}", self.next_run));
        self.next_run += 1;
        Ok(p)
    }

    /// Sort the buffer and write it as one run.
    fn spill(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        self.buf.par_sort_unstable();
        let path = self.new_run_path()?;
        let mut w = RunWriter::create(&path)?;
        let mut docs = Vec::new();
        let mut i = 0;
        while i < self.buf.len() {
            let k = self.buf[i].0;
            docs.clear();
            while i < self.buf.len() && self.buf[i].0 == k {
                docs.push(self.buf[i].1);
                i += 1;
            }
            w.group(k, &docs)?;
        }
        self.stats.spilled_bytes += w.finish()?;
        self.stats.runs += 1;
        self.runs.push(path);
        // Keep the allocation: the next run fills it again.
        self.buf.clear();
        Ok(())
    }

    /// Finish accumulating: the groups in ascending gram order.
    pub fn into_groups(mut self) -> Result<Groups<K>> {
        if self.runs.is_empty() {
            self.buf.par_sort_unstable();
            return Ok(Groups {
                inner: GroupsInner::Memory {
                    buf: std::mem::take(&mut self.buf),
                    at: 0,
                },
                stats: self.stats,
                _scratch: self.scratch,
            });
        }
        self.spill()?;
        self.buf = Vec::new();
        // Merge level by level until one merge of <= MAX_FAN_IN runs remains.
        let mut runs = std::mem::take(&mut self.runs);
        while runs.len() > MAX_FAN_IN {
            let mut next = Vec::with_capacity(runs.len().div_ceil(MAX_FAN_IN));
            for chunk in runs.chunks(MAX_FAN_IN) {
                let path = self.new_run_path()?;
                let mut merge = Merge::<K>::open(chunk)?;
                let mut w = RunWriter::create(&path)?;
                while let Some((k, docs)) = merge.next_group()? {
                    w.group(k, &docs)?;
                }
                self.stats.spilled_bytes += w.finish()?;
                self.stats.merged_runs += 1;
                drop(merge);
                for p in chunk {
                    std::fs::remove_file(p)
                        .with_context(|| format!("removing run {}", p.display()))?;
                }
                next.push(path);
            }
            runs = next;
        }
        Ok(Groups {
            inner: GroupsInner::Merge(Merge::open(&runs)?),
            stats: self.stats,
            _scratch: self.scratch,
        })
    }
}

/// The final `(gram, docs)` sequence (see the module docs).
#[derive(Debug)]
pub struct Groups<K: GramKey> {
    inner: GroupsInner<K>,
    stats: SpillStats,
    // Declared last: dropped after the merge has closed its files.
    _scratch: Scratch,
}

#[derive(Debug)]
enum GroupsInner<K: GramKey> {
    Memory { buf: Vec<(K, u32)>, at: usize },
    Merge(Merge<K>),
}

impl<K: GramKey> Groups<K> {
    /// The next gram and its docs (ascending), written into `docs`; `None`
    /// at the end.
    pub fn next_into(&mut self, docs: &mut Vec<u32>) -> Result<Option<K>> {
        docs.clear();
        match &mut self.inner {
            GroupsInner::Memory { buf, at } => {
                let Some(&(k, _)) = buf.get(*at) else {
                    return Ok(None);
                };
                while *at < buf.len() && buf[*at].0 == k {
                    docs.push(buf[*at].1);
                    *at += 1;
                }
                Ok(Some(k))
            }
            GroupsInner::Merge(m) => m.next_group_into(docs),
        }
    }

    /// Spill statistics of the build.
    pub fn stats(&self) -> SpillStats {
        self.stats
    }
}

struct RunWriter {
    w: BufWriter<File>,
    bytes: u64,
    path: PathBuf,
    scratch: Vec<u8>,
}

impl RunWriter {
    fn create(path: &Path) -> Result<Self> {
        crate::update::test_io_fault("spill_run")
            .with_context(|| format!("creating run {}", path.display()))?;
        let f = File::create(path).with_context(|| format!("creating run {}", path.display()))?;
        Ok(RunWriter {
            w: BufWriter::with_capacity(1 << 20, f),
            bytes: 0,
            path: path.to_path_buf(),
            scratch: Vec::with_capacity(64),
        })
    }

    fn group<K: GramKey>(&mut self, k: K, docs: &[u32]) -> Result<()> {
        let s = &mut self.scratch;
        s.clear();
        k.write_le(s);
        put_varint(s, docs.len() as u64);
        let mut prev = 0u32;
        for (i, &d) in docs.iter().enumerate() {
            let v = if i == 0 { d } else { d - prev };
            put_varint(s, u64::from(v));
            prev = d;
        }
        self.w
            .write_all(s)
            .with_context(|| format!("writing run {}", self.path.display()))?;
        self.bytes += s.len() as u64;
        Ok(())
    }

    fn finish(mut self) -> Result<u64> {
        self.w
            .flush()
            .with_context(|| format!("flushing run {}", self.path.display()))?;
        Ok(self.bytes)
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

struct RunReader {
    r: BufReader<File>,
    path: PathBuf,
}

impl RunReader {
    fn open(path: &Path) -> Result<Self> {
        let f = File::open(path).with_context(|| format!("opening run {}", path.display()))?;
        Ok(RunReader {
            r: BufReader::with_capacity(1 << 16, f),
            path: path.to_path_buf(),
        })
    }

    fn byte(&mut self) -> Result<Option<u8>> {
        let buf = self
            .r
            .fill_buf()
            .with_context(|| format!("reading run {}", self.path.display()))?;
        let Some(&b) = buf.first() else {
            return Ok(None);
        };
        self.r.consume(1);
        Ok(Some(b))
    }

    fn varint(&mut self) -> Result<u64> {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let b = self
                .byte()?
                .with_context(|| format!("truncated run {}", self.path.display()))?;
            ensure!(shift < 64, "corrupt varint in run {}", self.path.display());
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
        }
    }

    /// The next group's key; `None` at a clean end of file.
    fn key<K: GramKey>(&mut self) -> Result<Option<K>> {
        let mut kb = [0u8; 8];
        let kb = &mut kb[..K::WIDTH];
        match self.byte()? {
            None => return Ok(None),
            Some(b) => kb[0] = b,
        }
        self.r
            .read_exact(&mut kb[1..])
            .with_context(|| format!("truncated run {}", self.path.display()))?;
        Ok(Some(K::read_le(kb)))
    }

    /// Append the current group's docs to `docs`.
    fn docs(&mut self, docs: &mut Vec<u32>) -> Result<()> {
        let n = self.varint()?;
        let mut prev = 0u32;
        for i in 0..n {
            let v = u32::try_from(self.varint()?).context("doc delta overflows u32")?;
            let d = if i == 0 {
                v
            } else {
                prev.checked_add(v).context("doc id overflows u32")?
            };
            docs.push(d);
            prev = d;
        }
        Ok(())
    }
}

/// k-way merge of sorted runs. Ties on a key are resolved in run order,
/// which is doc order.
struct Merge<K: GramKey> {
    readers: Vec<RunReader>,
    heap: BinaryHeap<Reverse<(K, usize)>>,
}

impl<K: GramKey> std::fmt::Debug for Merge<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Merge")
            .field("runs", &self.readers.len())
            .finish()
    }
}

impl<K: GramKey> Merge<K> {
    fn open(runs: &[PathBuf]) -> Result<Self> {
        let mut readers = Vec::with_capacity(runs.len());
        let mut heap = BinaryHeap::with_capacity(runs.len());
        for (i, p) in runs.iter().enumerate() {
            let mut r = RunReader::open(p)?;
            if let Some(k) = r.key::<K>()? {
                heap.push(Reverse((k, i)));
            }
            readers.push(r);
        }
        Ok(Merge { readers, heap })
    }

    fn next_group(&mut self) -> Result<Option<(K, Vec<u32>)>> {
        let mut docs = Vec::new();
        Ok(self.next_group_into(&mut docs)?.map(|k| (k, docs)))
    }

    fn next_group_into(&mut self, docs: &mut Vec<u32>) -> Result<Option<K>> {
        docs.clear();
        let Some(&Reverse((k, _))) = self.heap.peek() else {
            return Ok(None);
        };
        while let Some(&Reverse((k2, i))) = self.heap.peek() {
            if k2 != k {
                break;
            }
            self.heap.pop();
            let r = &mut self.readers[i];
            let before = docs.last().copied();
            let start = docs.len();
            r.docs(docs)?;
            if let (Some(b), Some(&first)) = (before, docs.get(start)) {
                ensure!(
                    first > b,
                    "runs out of doc order for a gram (doc {first} after {b})"
                );
            }
            if let Some(next) = r.key::<K>()? {
                ensure!(next > k, "run {} is not sorted", r.path.display());
                self.heap.push(Reverse((next, i)));
            }
        }
        Ok(Some(k))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain<K: GramKey>(g: &mut Groups<K>) -> Vec<(K, Vec<u32>)> {
        let mut out = Vec::new();
        let mut docs = Vec::new();
        while let Some(k) = g.next_into(&mut docs).unwrap() {
            out.push((k, docs.clone()));
        }
        out
    }

    fn feed<K: GramKey>(
        dir: &Path,
        budget: usize,
        docs: &[Vec<K>],
    ) -> (Vec<(K, Vec<u32>)>, SpillStats) {
        let mut b = PostingsBuffer::<K>::new(dir, budget).unwrap();
        for (i, keys) in docs.iter().enumerate() {
            b.add_doc(i as u32, keys).unwrap();
        }
        let mut g = b.into_groups().unwrap();
        let out = drain(&mut g);
        (out, g.stats())
    }

    fn synthetic(n_docs: usize, seed: u64) -> Vec<Vec<u32>> {
        let mut x = seed;
        (0..n_docs)
            .map(|_| {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let len = (x >> 58) as usize;
                let mut v: Vec<u32> = (0..len)
                    .map(|j| {
                        x = x.wrapping_mul(6364136223846793005).wrapping_add(j as u64);
                        ((x >> 40) % 97) as u32
                    })
                    .collect();
                v.sort_unstable();
                v.dedup();
                v
            })
            .collect()
    }

    #[test]
    fn spilled_groups_equal_in_memory_groups() {
        let docs = synthetic(400, 7);
        let dir = tempfile::tempdir().unwrap();
        let (want, s0) = feed(dir.path(), usize::MAX, &docs);
        assert_eq!(s0.runs, 0);
        // Budgets from 8 pairs per run (hundreds of runs, multi-level
        // merges) up.
        for budget in [64, 800, 8_000, 80_000] {
            let (got, s) = feed(dir.path(), budget, &docs);
            assert_eq!(got, want, "budget {budget}");
            assert!(s.runs > 0, "budget {budget} did not spill");
            assert!(!dir.path().join(SPILL_DIR).exists());
        }
        let (_, s) = feed(dir.path(), 64, &docs);
        assert!(s.merged_runs > 0, "expected a multi-level merge");
    }

    #[test]
    fn u64_keys_spill_and_merge() {
        let docs: Vec<Vec<u64>> = synthetic(300, 3)
            .into_iter()
            .map(|v| v.into_iter().map(|k| u64::from(k) << 40 | 5).collect())
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let (want, _) = feed(dir.path(), usize::MAX, &docs);
        let (got, s) = feed(dir.path(), 128, &docs);
        assert!(s.merged_runs > 0);
        assert_eq!(got, want);
    }

    #[test]
    fn docs_must_increase() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = PostingsBuffer::<u32>::new(dir.path(), 1024).unwrap();
        b.add_doc(3, &[1]).unwrap();
        assert!(b.add_doc(3, &[2]).is_err());
    }

    #[test]
    fn scratch_removed_on_drop_and_stale_scratch_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join(SPILL_DIR);
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("run-999999"), b"junk").unwrap();
        let mut b = PostingsBuffer::<u32>::new(dir.path(), 8).unwrap();
        assert!(!stale.exists(), "stale scratch kept");
        for d in 0..100u32 {
            b.add_doc(d, &[1, 2, 3]).unwrap();
        }
        assert!(stale.exists(), "no runs written");
        drop(b); // an aborted build
        assert!(!stale.exists(), "scratch left behind");
    }

    #[test]
    fn varint_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("r");
        let docs = [0u32, 1, 127, 128, 16_383, 16_384, u32::MAX];
        let mut w = RunWriter::create(&p).unwrap();
        w.group(7u32, &docs).unwrap();
        w.finish().unwrap();
        let mut r = RunReader::open(&p).unwrap();
        assert_eq!(r.key::<u32>().unwrap(), Some(7));
        let mut got = Vec::new();
        r.docs(&mut got).unwrap();
        assert_eq!(got, docs);
        assert_eq!(r.key::<u32>().unwrap(), None);
    }
}

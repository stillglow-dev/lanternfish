//! `content-bench served`: block layouts timed on the server's own verify
//! loop, and a check that a visible reader's block reads do not depend on
//! hidden content.
//!
//! ```text
//! content-bench served --index <index dir> --out report.json [--queries <dev.jsonl>]
//! ```
//!
//! The loop is the one `lanternfish-server` runs for a search
//! (`crates/lanternfish-server/src/core.rs`), reproduced over the public
//! `Generation` API, because `candidates()` and `run_inner()` are private:
//!
//! - Candidates (copied from `candidates()`, core.rs 2291-2335): the plan's
//!   candidates intersected with the principal's visible docs
//!   (`Generation::docs_of_refs`), each kept doc keyed by its visible
//!   occurrences' `(ref rank, path rank)` (`Generation::ref_rank`,
//!   `Generation::path_rank`, as `group_order_key` in the server's
//!   snapshot.rs 718), sorted by its smallest key. This runs before the
//!   clock, as in the server.
//! - Verification (copied from `run_inner()`, core.rs 2436-2500 and
//!   2655-2662): one thread, one document at a time in that order; the
//!   top-k stop when k + 1 group keys are held and the next doc's smallest
//!   key is past the largest; the wall-time check per document and inside
//!   the verifier (`Verifier::matching_lines_until`); the interactive
//!   verify cap (1 GiB) on the requested (raw) bytes; a matching doc pushes
//!   every visible occurrence key. Line texts, spans and ranking are not
//!   built (they read the same bytes again and are left out of every
//!   format alike).
//!
//! Layouts are written in memory, never to disk, and keyed only by what a
//! reader can see (repository, path string, blob key; never doc ids, which
//! depend on hidden repositories). Every block read checks a BLAKE3 sum of
//! the compressed frame and the decoded length. A per-query cache holds
//! decoded blocks up to a byte bound and evicts the least recently used.

use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use clap::Parser;
use lanternfish_core::{Query, SearchOpts};
use lanternfish_index::generation::Generation;
use lanternfish_index::search::Verifier;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use serde_json::{Value, json};
use zstd::zstd_safe::{self, CCtx, DCtx};

use crate::{load_sampled, loadavg, ms, quantile, zerr};

/// The server's group key: (ref rank, path rank).
pub(super) type Key = (u32, u32);

/// The interactive verify cap (`Budgets::default().verify_bytes_interactive`).
pub(super) const VERIFY_CAP: u64 = 1 << 30;
/// The interactive wall budget (`Budgets::default().wall_interactive`).
pub(super) const WALL: Duration = Duration::from_secs(10);
/// Block input size.
const BLOCK: usize = 1 << 20;
/// Size-scaled variant: a block of at least this much input closes at
/// [`VCAP_DOCS`] docs.
const VCAP_BYTES: usize = 128 << 10;
const VCAP_DOCS: usize = 4;

#[derive(Debug, Parser)]
#[command(name = "content-bench served")]
pub struct ServedArgs {
    /// Index directory (a generation, or a segment without `CURRENT`).
    #[arg(long)]
    index: PathBuf,
    /// Report (JSON).
    #[arg(long)]
    out: PathBuf,
    /// Query files (JSONL) to sample from; their filters are dropped.
    #[arg(long)]
    queries: Vec<PathBuf>,
    #[arg(long, default_value_t = 12)]
    per_class: usize,
    #[arg(long, default_value_t = 4)]
    max_full_scans: usize,
    /// Queries generated from identifiers in docs the class reader sees.
    #[arg(long, default_value_t = 150)]
    generated: usize,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Timed passes.
    #[arg(long, default_value_t = 3)]
    passes: usize,
    /// Per-query cache bound, MiB.
    #[arg(long, default_value_t = 64)]
    cache_mib: usize,
    /// Ref classes per repository (simulated, by a hash of the ref name).
    #[arg(long, default_value_t = 4)]
    classes: u32,
    /// Only layouts whose name contains one of these (raw always runs).
    #[arg(long)]
    only: Vec<String>,
    /// Skip the timed passes (sizes and the determinism check only).
    #[arg(long)]
    no_timing: bool,
}

// ---------------------------------------------------------------------------
// What the layouts and readers see.

pub(super) struct World<'g> {
    pub(super) g: &'g Generation,
    pub(super) n: u32,
    /// Per doc: its occurrences (live ref, path id).
    pub(super) occ: Vec<Vec<(u32, u32)>>,
    pub(super) len: Vec<u32>,
    pub(super) blob: Vec<&'g str>,
    pub(super) path_rank: Vec<u32>,
    /// Per live ref.
    pub(super) ref_repo: Vec<u32>,
    pub(super) ref_class: Vec<u32>,
    pub(super) ref_rank: Vec<u32>,
    pub(super) repos: Vec<String>,
    pub(super) classes: u32,
}

pub(super) fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

impl<'g> World<'g> {
    pub(super) fn new(g: &'g Generation, classes: u32) -> Result<Self> {
        let n = g.n_docs();
        let mut repos: Vec<String> = g.live_refs().iter().map(|r| r.repo.clone()).collect();
        repos.sort();
        repos.dedup();
        let ref_repo: Vec<u32> = g
            .live_refs()
            .iter()
            .map(|r| repos.binary_search(&r.repo).map(|i| i as u32))
            .collect::<std::result::Result<_, _>>()
            .map_err(|_| anyhow!("repo table"))?;
        let ref_class = g
            .live_refs()
            .iter()
            .map(|r| (fnv(&format!("{}\n{}", r.repo, r.name)) % u64::from(classes)) as u32)
            .collect();
        let ref_rank = (0..g.live_refs().len() as u32)
            .map(|r| g.ref_rank(r))
            .collect();
        let path_rank = (0..g.n_paths())
            .map(|p| g.path_rank(p))
            .collect::<Result<_>>()?;
        let mut ex = g.expander()?;
        let mut occ = Vec::with_capacity(n as usize);
        let mut len = Vec::with_capacity(n as usize);
        let mut blob = Vec::with_capacity(n as usize);
        for d in 0..n {
            let mut v = Vec::new();
            ex.occurrences(d, &mut v)?;
            occ.push(v);
            len.push(u32::try_from(g.content_len(d)?)?);
            blob.push(g.blob_key(d)?);
        }
        Ok(World {
            g,
            n,
            occ,
            len,
            blob,
            path_rank,
            ref_repo,
            ref_class,
            ref_rank,
            repos,
            classes,
        })
    }

    pub(super) fn content(&self, d: u32) -> Result<&'g [u8]> {
        self.g.content(d)
    }

    pub(super) fn copy_key(&self, how: CopyBy, r: u32) -> u32 {
        match how {
            CopyBy::One => 0,
            CopyBy::Repo => self.ref_repo[r as usize],
            CopyBy::RepoClass => {
                self.ref_repo[r as usize] * self.classes + self.ref_class[r as usize]
            }
        }
    }

    /// Docs shared by repositories in `mask` and outside it.
    pub(super) fn crossing(&self, mask: u32) -> usize {
        (0..self.n as usize)
            .filter(|&d| {
                let (mut a, mut b) = (false, false);
                for &(r, _) in &self.occ[d] {
                    if mask & (1 << self.ref_repo[r as usize]) != 0 {
                        a = true;
                    } else {
                        b = true;
                    }
                }
                a && b
            })
            .count()
    }
}

// ---------------------------------------------------------------------------
// Layouts.

/// Which copy of a doc a reader reads: there is one, or one per repository,
/// or one per (repository, ref class); a reader takes the copy of its doc's
/// smallest visible occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CopyBy {
    One,
    Repo,
    RepoClass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Lane 1's layout: path blocks within the doc's smallest (repo, path)
    /// over every occurrence; refs mixed, and a doc shared by repositories
    /// sits with one of them.
    Mixed,
    /// Repo mode as briefed: `Mixed`, but a doc in more than one repository
    /// gets a frame of its own.
    RepoFrame,
    /// Repo mode with a copy per repository.
    RepoCopy,
    /// `RepoCopy`, size-scaled: a block of 128 KiB or more closes at 4 docs.
    RepoCopyV4,
    /// Classes mode as briefed: blocks hold docs of one exact set of refs.
    RefSet,
    /// Classes mode with a copy per (repository, ref class).
    ClassCopy,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Mixed => "mixed",
            Kind::RepoFrame => "repo-frame",
            Kind::RepoCopy => "repo-copy",
            Kind::RepoCopyV4 => "repo-copy-v4",
            Kind::RefSet => "refset",
            Kind::ClassCopy => "class-copy",
        }
    }
    fn copy(self) -> CopyBy {
        match self {
            Kind::Mixed | Kind::RepoFrame | Kind::RefSet => CopyBy::One,
            Kind::RepoCopy | Kind::RepoCopyV4 => CopyBy::Repo,
            Kind::ClassCopy => CopyBy::RepoClass,
        }
    }
    const ALL: [Kind; 6] = [
        Kind::Mixed,
        Kind::RepoFrame,
        Kind::RepoCopy,
        Kind::RepoCopyV4,
        Kind::RefSet,
        Kind::ClassCopy,
    ];
}

#[derive(Clone, Copy)]
struct Frame {
    off: u64,
    clen: u32,
    rlen: u32,
}

struct Layout {
    kind: Kind,
    data: Vec<u8>,
    frames: Vec<Frame>,
    sums: Vec<blake3::Hash>,
    /// Per doc: (copy key, frame, offset, length).
    place: Vec<Vec<(u32, u32, u32, u32)>>,
    /// Raw bytes put into frames (counting copies).
    input_bytes: u64,
    build: Duration,
}

impl Layout {
    fn locate(&self, d: u32, copy: u32) -> Result<(u32, u32, u32)> {
        self.place[d as usize]
            .iter()
            .find(|p| p.0 == copy)
            .map(|p| (p.1, p.2, p.3))
            .with_context(|| format!("doc {d} has no copy {copy}"))
    }
    fn stored(&self) -> u64 {
        let placements: usize = self.place.iter().map(Vec::len).sum();
        // Per frame: off u64 + clen u32 + rlen u32 + BLAKE3 32 B; per
        // placement: copy, frame, offset, length (u32 each; a single-copy
        // layout needs no copy key, counted anyway).
        self.data.len() as u64 + 48 * self.frames.len() as u64 + 16 * placements as u64
    }
}

/// The frames of `kind` over the occurrences `present` keeps, in order: (copy
/// key, docs).
fn plan_frames(w: &World<'_>, kind: Kind, present: &[bool]) -> Vec<(u32, Vec<u32>)> {
    let vis = |d: usize| -> Vec<(u32, u32)> {
        w.occ[d]
            .iter()
            .copied()
            .filter(|&(r, _)| present[r as usize])
            .collect()
    };
    // Groups: (group, order key) per doc, then cut in order.
    // `group` never shares a frame with another group.
    let mut items: Vec<(Vec<u32>, u32, &str, u32, u32)> = Vec::new(); // (group, path rank, blob, doc, copy)
    let mut singles: Vec<(Vec<u32>, u32, &str, u32, u32)> = Vec::new();
    for d in 0..w.n as usize {
        let v = vis(d);
        if v.is_empty() {
            continue;
        }
        let blob = w.blob[d];
        let du = d as u32;
        match kind {
            Kind::Mixed | Kind::RepoFrame => {
                let (repo, path) = v
                    .iter()
                    .map(|&(r, p)| (w.ref_repo[r as usize], w.path_rank[p as usize]))
                    .min()
                    .unwrap_or_default();
                let multi = v.iter().any(|&(r, _)| w.ref_repo[r as usize] != repo);
                if kind == Kind::RepoFrame && multi {
                    singles.push((vec![repo], path, blob, du, 0));
                } else {
                    items.push((vec![repo], path, blob, du, 0));
                }
            }
            Kind::RepoCopy | Kind::RepoCopyV4 | Kind::ClassCopy => {
                let mut by: BTreeMap<u32, u32> = BTreeMap::new();
                for &(r, p) in &v {
                    let c = w.copy_key(kind.copy(), r);
                    let pr = w.path_rank[p as usize];
                    let e = by.entry(c).or_insert(pr);
                    *e = (*e).min(pr);
                }
                for (c, pr) in by {
                    items.push((vec![c], pr, blob, du, c));
                }
            }
            Kind::RefSet => {
                let mut set: Vec<u32> = v.iter().map(|&(r, _)| w.ref_rank[r as usize]).collect();
                set.sort_unstable();
                set.dedup();
                let path = v
                    .iter()
                    .map(|&(_, p)| w.path_rank[p as usize])
                    .min()
                    .unwrap_or_default();
                items.push((set, path, blob, du, 0));
            }
        }
    }
    items.sort_unstable_by(|a, b| (&a.0, a.1, a.2).cmp(&(&b.0, b.1, b.2)));
    singles.sort_unstable_by(|a, b| (&a.0, a.1, a.2).cmp(&(&b.0, b.1, b.2)));
    let vcap = kind == Kind::RepoCopyV4;
    let mut out: Vec<(u32, Vec<u32>)> = Vec::new();
    let mut cur: Vec<u32> = Vec::new();
    let mut cur_len = 0usize;
    let mut cur_group: Option<&Vec<u32>> = None;
    let mut cur_copy = 0u32;
    for it in &items {
        let full = cur_len >= BLOCK || (vcap && cur.len() >= VCAP_DOCS && cur_len >= VCAP_BYTES);
        if !cur.is_empty() && (cur_group != Some(&it.0) || full) {
            out.push((cur_copy, std::mem::take(&mut cur)));
            cur_len = 0;
        }
        cur_group = Some(&it.0);
        cur_copy = it.4;
        cur_len += w.len[it.3 as usize] as usize;
        cur.push(it.3);
    }
    if !cur.is_empty() {
        out.push((cur_copy, cur));
    }
    for it in singles {
        out.push((it.4, vec![it.3]));
    }
    out
}

fn zstd_cctx3() -> Result<CCtx<'static>> {
    let mut c = CCtx::create();
    c.set_parameter(zstd_safe::CParameter::CompressionLevel(3))
        .map_err(zerr)?;
    Ok(c)
}

fn build(w: &World<'_>, kind: Kind, present: &[bool]) -> Result<Layout> {
    let started = Instant::now();
    let plan = plan_frames(w, kind, present);
    let parts: Vec<Result<(Vec<u8>, u32)>> = plan
        .par_iter()
        .map_init(zstd_cctx3, |cctx, (_, docs)| {
            let cctx = cctx.as_mut().map_err(|e| anyhow!("{e}"))?;
            let mut raw = Vec::new();
            for &d in docs {
                raw.extend_from_slice(w.content(d)?);
            }
            let mut out = Vec::with_capacity(zstd_safe::compress_bound(raw.len()));
            cctx.compress2(&mut out, &raw).map_err(zerr)?;
            Ok((out, u32::try_from(raw.len())?))
        })
        .collect();
    let mut data = Vec::new();
    let mut frames = Vec::with_capacity(plan.len());
    let mut sums = Vec::with_capacity(plan.len());
    let mut place: Vec<Vec<(u32, u32, u32, u32)>> = vec![Vec::new(); w.n as usize];
    let mut input_bytes = 0u64;
    for (fi, (part, (copy, docs))) in parts.into_iter().zip(&plan).enumerate() {
        let (c, rlen) = part?;
        sums.push(blake3::hash(&c));
        frames.push(Frame {
            off: data.len() as u64,
            clen: u32::try_from(c.len())?,
            rlen,
        });
        data.extend_from_slice(&c);
        let mut off = 0u32;
        for &d in docs {
            let l = w.len[d as usize];
            place[d as usize].push((*copy, u32::try_from(fi)?, off, l));
            off = off.checked_add(l).context("frame over 4 GiB")?;
        }
        input_bytes += u64::from(rlen);
    }
    Ok(Layout {
        kind,
        data,
        frames,
        sums,
        place,
        input_bytes,
        build: started.elapsed(),
    })
}

/// Every placed doc decodes to its bytes.
fn round_trip(w: &World<'_>, l: &Layout) -> Result<()> {
    let mut by_frame: Vec<Vec<(u32, u32, u32)>> = vec![Vec::new(); l.frames.len()];
    for d in 0..w.n {
        for &(_, f, o, n) in &l.place[d as usize] {
            by_frame[f as usize].push((d, o, n));
        }
    }
    let bad: usize = (0..l.frames.len() as u32)
        .into_par_iter()
        .map_init(DCtx::create, |dctx, f| -> Result<usize> {
            let blk = decode(l, f, dctx)?;
            let mut bad = 0;
            for &(d, o, n) in &by_frame[f as usize] {
                if &blk[o as usize..(o + n) as usize] != w.content(d)? {
                    bad += 1;
                }
            }
            Ok(bad)
        })
        .try_reduce(|| 0, |a, b| Ok(a + b))?;
    ensure!(bad == 0, "{}: {bad} docs do not round-trip", l.kind.name());
    Ok(())
}

fn decode(l: &Layout, f: u32, dctx: &mut DCtx<'_>) -> Result<Vec<u8>> {
    let fr = l
        .frames
        .get(f as usize)
        .with_context(|| format!("frame {f} out of range"))?;
    let end = fr.off as usize + fr.clen as usize;
    ensure!(end <= l.data.len(), "frame {f} outside the data");
    let src = &l.data[fr.off as usize..end];
    ensure!(
        blake3::hash(src) == l.sums[f as usize],
        "frame {f}: bad sum"
    );
    let mut buf = Vec::with_capacity(fr.rlen as usize);
    let n = dctx.decompress(&mut buf, src).map_err(zerr)?;
    ensure!(n == fr.rlen as usize, "frame {f}: wrong length");
    Ok(buf)
}

// ---------------------------------------------------------------------------
// The per-query cache.

struct Cache {
    cap: usize,
    map: HashMap<u32, (std::sync::Arc<Vec<u8>>, u64)>,
    tick: u64,
    held: usize,
    peak: usize,
    decoded: u64,
    decodes: u64,
    hash: Option<blake3::Hasher>,
    dctx: DCtx<'static>,
}

impl Cache {
    fn new(cap: usize, hash: bool) -> Self {
        Cache {
            cap,
            map: HashMap::new(),
            tick: 0,
            held: 0,
            peak: 0,
            decoded: 0,
            decodes: 0,
            hash: hash.then(blake3::Hasher::new),
            dctx: DCtx::create(),
        }
    }

    fn get(&mut self, l: &Layout, f: u32) -> Result<std::sync::Arc<Vec<u8>>> {
        self.tick += 1;
        if let Some(e) = self.map.get_mut(&f) {
            e.1 = self.tick;
            return Ok(e.0.clone());
        }
        let buf = decode(l, f, &mut self.dctx)?;
        self.decoded += buf.len() as u64;
        self.decodes += 1;
        if let Some(h) = &mut self.hash {
            h.update(&buf);
        }
        // Evict least recently used blocks until the new one fits (a block
        // larger than the bound is held alone).
        while self.held + buf.len() > self.cap && !self.map.is_empty() {
            let (&old, _) = self
                .map
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .context("cache is not empty")?;
            if let Some((b, _)) = self.map.remove(&old) {
                self.held -= b.len();
            }
        }
        self.held += buf.len();
        self.peak = self.peak.max(self.held);
        let a = std::sync::Arc::new(buf);
        self.map.insert(f, (a.clone(), self.tick));
        Ok(a)
    }
}

// ---------------------------------------------------------------------------
// Principals, queries and the served loop.

pub(super) struct Principal {
    pub(super) name: String,
    pub(super) refs: RoaringBitmap,
    pub(super) present: Vec<bool>,
}

pub(super) fn principal(w: &World<'_>, name: &str, keep: impl Fn(u32) -> bool) -> Principal {
    let n = w.ref_repo.len() as u32;
    let refs: RoaringBitmap = (0..n).filter(|&r| keep(r)).collect();
    let present = (0..n).map(|r| refs.contains(r)).collect();
    Principal {
        name: name.to_owned(),
        refs,
        present,
    }
}

/// One doc of the served order.
pub(super) struct Entry {
    pub(super) doc: u32,
    pub(super) min_key: Key,
    pub(super) min_ref: u32,
    pub(super) keys: Vec<Key>,
    pub(super) len: u64,
}

pub(super) struct Prepared {
    pub(super) k: Option<usize>,
    pub(super) order: Vec<Entry>,
}

/// `candidates()` of core.rs (2291-2335) for one positive atom: V = C ∩
/// VB(P), each doc keyed by its visible occurrences, sorted by its smallest
/// key. No path or repo filters.
pub(super) fn prepare(
    w: &World<'_>,
    p: &Principal,
    cands: Option<&[u32]>,
    k: Option<usize>,
) -> Result<Prepared> {
    let vb = w.g.docs_of_refs(&p.refs)?;
    let visible: RoaringBitmap = match cands {
        None => vb,
        Some(c) => c.iter().copied().collect::<RoaringBitmap>() & &vb,
    };
    let mut order = Vec::new();
    for doc in &visible {
        let mut v: Vec<(Key, u32)> = w.occ[doc as usize]
            .iter()
            .filter(|(r, _)| p.refs.contains(*r))
            .map(|&(r, path)| ((w.ref_rank[r as usize], w.path_rank[path as usize]), r))
            .collect();
        v.sort_unstable();
        if let Some(&(min_key, min_ref)) = v.first() {
            order.push(Entry {
                doc,
                min_key,
                min_ref,
                keys: v.iter().map(|x| x.0).collect(),
                len: u64::from(w.len[doc as usize]),
            });
        }
    }
    order.sort_unstable_by_key(|e| e.min_key);
    Ok(Prepared { k, order })
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Raw,
    Blocks(&'a Layout),
}

#[derive(Default, Clone)]
struct Run {
    elapsed_ms: f64,
    verified_docs: u64,
    verified_bytes: u64,
    matched: u64,
    stopped: Option<&'static str>,
    decoded: u64,
    decodes: u64,
    peak: u64,
    hash: Option<String>,
}

/// `run_inner()` of core.rs (2436-2500, 2655-2662), canonical order, one
/// thread.
fn serve(
    w: &World<'_>,
    src: Source<'_>,
    pq: &Prepared,
    ver: &Verifier,
    cache_cap: usize,
    hash: bool,
) -> Result<Run> {
    let mut cache = Cache::new(cache_cap, hash);
    let started = Instant::now();
    let deadline = started + WALL;
    let stop = || Instant::now() >= deadline;
    let target = pq.k.map(|k| k + 1);
    let mut heap: BinaryHeap<Key> = BinaryHeap::new();
    let mut buf = Vec::new();
    let mut r = Run::default();
    let copy = match src {
        Source::Raw => CopyBy::One,
        Source::Blocks(l) => l.kind.copy(),
    };
    for e in &pq.order {
        if let Some(t) = target {
            let top = (heap.len() >= t).then(|| heap.peek().copied()).flatten();
            if top.is_some_and(|top| e.min_key > top) {
                break;
            }
        }
        if stop() {
            r.stopped = Some("deadline");
            break;
        }
        if r.verified_bytes + e.len > VERIFY_CAP {
            r.stopped = Some("verify_bytes");
            break;
        }
        r.verified_bytes += e.len;
        r.verified_docs += 1;
        let held;
        let content: &[u8] = match src {
            Source::Raw => w.content(e.doc)?,
            Source::Blocks(l) => {
                let (f, o, n) = l.locate(e.doc, w.copy_key(copy, e.min_ref))?;
                held = cache.get(l, f)?;
                held.get(o as usize..(o + n) as usize)
                    .context("doc outside its frame")?
            }
        };
        buf.clear();
        if !ver.matching_lines_until(content, &mut buf, &stop) {
            r.verified_bytes -= e.len;
            r.verified_docs -= 1;
            r.stopped = Some("deadline");
            break;
        }
        if buf.is_empty() {
            continue;
        }
        r.matched += 1;
        if let Some(t) = target {
            for &key in &e.keys {
                heap.push(key);
                if heap.len() > t {
                    heap.pop();
                }
            }
        }
    }
    r.elapsed_ms = ms(started.elapsed());
    r.decoded = cache.decoded;
    r.decodes = cache.decodes;
    r.peak = cache.peak as u64;
    r.hash = cache.hash.map(|h| h.finalize().to_hex().to_string());
    Ok(r)
}

/// Queries cut from identifiers of random docs of `pool` (the mix of the
/// first lane's `generate`).
pub(super) fn generate(
    w: &World<'_>,
    pool: &[u32],
    n: usize,
    rng: &mut ChaCha8Rng,
) -> Result<Vec<Query>> {
    let ident = regex::bytes::Regex::new(r"[A-Za-z_][A-Za-z0-9_]{5,39}")?;
    let mut out = Vec::new();
    let mut tries = 0;
    while out.len() < n && tries < n * 50 && !pool.is_empty() {
        tries += 1;
        let d = pool[rng.random_range(0..pool.len())];
        let c = w.content(d)?;
        let toks: Vec<&[u8]> = ident.find_iter(c).map(|m| m.as_bytes()).collect();
        let Some(tok) = toks.get(rng.random_range(0..toks.len().max(1))) else {
            continue;
        };
        let tok = String::from_utf8_lossy(tok).into_owned();
        let i = out.len();
        let (class, pattern, is_regex, cs, k) = match i % 10 {
            0..=4 => ("C1", tok, false, true, Some(20)),
            5 | 6 => ("C2", tok, false, true, None),
            7 => ("C5", tok, false, false, Some(20)),
            8 => ("C6", format!(r"\b{}\w*", &tok[..6]), true, true, Some(20)),
            _ => ("C6", format!(r"{}\w*\(", &tok[..6]), true, true, None),
        };
        let q: Query = serde_json::from_value(json!({
            "id": format!("gen-{i:05}"),
            "class": class,
            "pattern": pattern,
            "is_regex": is_regex,
            "case_sensitive": cs,
            "filters": {},
            "k": k,
        }))?;
        if q.validate().is_ok() {
            out.push(q);
        }
    }
    Ok(out)
}

struct Q {
    id: String,
    topk: bool,
    full_scan: bool,
    ver: Verifier,
    cands: Option<Vec<u32>>,
    k: Option<usize>,
}

fn frame_median(l: &Layout) -> f64 {
    let mut v: Vec<f64> = l.frames.iter().map(|f| f64::from(f.rlen)).collect();
    v.sort_by(f64::total_cmp);
    quantile(&v, 0.5)
}

pub(super) fn dist(v: &mut [f64]) -> Value {
    v.sort_by(f64::total_cmp);
    json!({
        "n": v.len(),
        "median": quantile(v, 0.5),
        "p90": quantile(v, 0.9),
        "p99": quantile(v, 0.99),
        "max": v.last().copied().unwrap_or(f64::NAN),
    })
}

pub fn main(a: ServedArgs) -> Result<()> {
    let g = Generation::open(&a.index, None).context("opening the index")?;
    let w = World::new(&g, a.classes)?;
    // First reads check every doc's sum, outside any timing.
    (0..w.n)
        .into_par_iter()
        .try_for_each(|d| w.content(d).map(|_| ()))?;
    let raw_bytes: u64 = w.len.iter().map(|&l| u64::from(l)).sum();
    let logical: u64 = (0..w.n as usize)
        .map(|d| u64::from(w.len[d]) * w.occ[d].len() as u64)
        .sum();
    eprintln!(
        "{} docs, {raw_bytes} bytes, {} refs, {} repos",
        w.n,
        w.ref_repo.len(),
        w.repos.len()
    );
    let n_refs = w.ref_repo.len() as u32;

    // Principals.
    let all = principal(&w, "all", |_| true);
    let class = principal(&w, "class0", |r| w.ref_class[r as usize] == 0);
    let one_in_ten = principal(&w, "ref1in10", |r| {
        let info = &g.live_refs()[r as usize];
        fnv(&format!("{}\n{}", info.repo, info.name)) % 10 == 0
    });
    let mut checks = vec![&class, &one_in_ten];
    // Repo reader: the split of repositories with the most shared docs.
    let n_repos = w.repos.len();
    let repo_split = (n_repos > 1).then(|| {
        (1u32..(1 << n_repos) - 1)
            .map(|m| (w.crossing(m), std::cmp::Reverse(m)))
            .max()
            .map(|(c, m)| (m.0, c))
            .unwrap_or((1, 0))
    });
    let repo_p = repo_split
        .map(|(mask, _)| principal(&w, "repos", |r| mask & (1 << w.ref_repo[r as usize]) != 0));
    if let Some(p) = &repo_p {
        checks.insert(0, p);
    }
    let shared_docs = (0..w.n as usize)
        .filter(|&d| {
            let r0 = w.occ[d].first().map(|o| w.ref_repo[o.0 as usize]);
            w.occ[d]
                .iter()
                .any(|o| Some(w.ref_repo[o.0 as usize]) != r0)
        })
        .count();

    // Ref sets (Classes mode's grouping), for the record.
    let mut refsets: HashMap<Vec<u32>, (u64, u64)> = HashMap::new();
    for d in 0..w.n as usize {
        let mut s: Vec<u32> = w.occ[d].iter().map(|o| o.0).collect();
        s.sort_unstable();
        s.dedup();
        let e = refsets.entry(s).or_default();
        e.0 += 1;
        e.1 += u64::from(w.len[d]);
    }
    let mut rs_bytes: Vec<f64> = refsets.values().map(|v| v.1 as f64).collect();
    let mut rs_docs: Vec<f64> = refsets.values().map(|v| v.0 as f64).collect();

    // Layouts over every ref.
    let wanted =
        |k: Kind| a.only.is_empty() || a.only.iter().any(|o| k.name().contains(o.as_str()));
    let kinds: Vec<Kind> = Kind::ALL.into_iter().filter(|&k| wanted(k)).collect();
    let mut layouts = Vec::new();
    for &k in &kinds {
        let l = build(&w, k, &all.present)?;
        round_trip(&w, &l)?;
        eprintln!(
            "{}: {} frames, {} stored, {:?}",
            k.name(),
            l.frames.len(),
            l.stored(),
            l.build
        );
        layouts.push(l);
    }

    // Queries.
    let mut rng = ChaCha8Rng::seed_from_u64(a.seed);
    let mut queries: Vec<Query> =
        load_sampled(&a.queries, a.per_class, a.max_full_scans, &mut rng)?;
    let pool: Vec<u32> = w.g.docs_of_refs(&class.refs)?.iter().collect();
    queries.extend(generate(&w, &pool, a.generated, &mut rng)?);
    let opts = SearchOpts::default();
    let mut qs = Vec::new();
    for q in &queries {
        q.validate()?;
        let plan = g.plan(&q.hir()?)?;
        let k = opts.effective_k(q);
        if plan.cands.is_none() && q.id.starts_with("gen-") {
            continue;
        }
        qs.push(Q {
            id: q.id.clone(),
            topk: k.is_some(),
            full_scan: plan.cands.is_none(),
            ver: Verifier::new(q)?,
            cands: plan.cands,
            k,
        });
    }
    // The worst read set per layout: the smallest doc of every frame the
    // "all" reader reaches, read as one exhaustive query that matches
    // nothing.
    let nomatch: Query = serde_json::from_value(json!({
        "id": "worst", "class": "C1", "pattern": "qzxqzjqzxqzjqzxqzj",
        "is_regex": false, "case_sensitive": true, "filters": {}, "k": null,
    }))?;
    let nomatch_ver = Verifier::new(&nomatch)?;

    let mut report_layouts = Vec::new();
    report_layouts.push(json!({
        "name": "raw",
        "stored_bytes": raw_bytes + 16 * u64::from(w.n),
        "ratio": 1.0,
    }));
    for l in &layouts {
        report_layouts.push(json!({
            "name": l.kind.name(),
            "frames": l.frames.len(),
            "data_bytes": l.data.len(),
            "stored_bytes": l.stored(),
            "ratio": raw_bytes as f64 / l.stored() as f64,
            "input_bytes": l.input_bytes,
            "copies_factor": l.input_bytes as f64 / raw_bytes as f64,
            "frame_input_median": frame_median(l),
            "build_ms": ms(l.build),
        }));
    }

    // Timing: principals "all" and "class0".
    let cap = a.cache_mib << 20;
    let mut timing = Vec::new();
    let timed: Vec<&Principal> = if a.no_timing {
        Vec::new()
    } else {
        vec![&all, &class]
    };
    for p in timed {
        let prepared: Vec<Prepared> = qs
            .iter()
            .map(|q| prepare(&w, p, q.cands.as_deref(), q.k))
            .collect::<Result<_>>()?;
        let live: Vec<usize> = (0..qs.len())
            .filter(|&i| !prepared[i].order.is_empty())
            .collect();
        // Worst-case read sets, per layout.
        let mut worst_sets: Vec<Prepared> = Vec::new();
        let full = prepare(&w, p, None, None)?;
        for l in &layouts {
            let mut best: HashMap<u32, (u64, &str, usize)> = HashMap::new();
            for (i, e) in full.order.iter().enumerate() {
                let (f, _, _) = l.locate(e.doc, w.copy_key(l.kind.copy(), e.min_ref))?;
                let c = (e.len, w.blob[e.doc as usize], i);
                let b = best.entry(f).or_insert(c);
                if (c.0, c.1) < (b.0, b.1) {
                    *b = c;
                }
            }
            let mut idx: Vec<usize> = best.values().map(|v| v.2).collect();
            idx.sort_unstable();
            worst_sets.push(Prepared {
                k: None,
                order: idx
                    .into_iter()
                    .map(|i| {
                        let e = &full.order[i];
                        Entry {
                            doc: e.doc,
                            min_key: e.min_key,
                            min_ref: e.min_ref,
                            keys: e.keys.clone(),
                            len: e.len,
                        }
                    })
                    .collect(),
            });
        }
        // runs[source][query] over passes; source 0 is raw.
        let n_src = layouts.len() + 1;
        let mut runs: Vec<Vec<Vec<Run>>> = vec![vec![Vec::new(); qs.len()]; n_src];
        let mut worst_runs: Vec<Vec<(Run, Run)>> = vec![Vec::new(); layouts.len()];
        let mut pass_log = Vec::new();
        for pass in 0..a.passes {
            let mut order: Vec<usize> = (0..n_src).collect();
            order.shuffle(&mut rng);
            let t = Instant::now();
            for &si in &order {
                let src = if si == 0 {
                    Source::Raw
                } else {
                    Source::Blocks(&layouts[si - 1])
                };
                for &qi in &live {
                    let r = serve(&w, src, &prepared[qi], &qs[qi].ver, cap, false)?;
                    runs[si][qi].push(r);
                }
                if si > 0 {
                    let ws = &worst_sets[si - 1];
                    let rb = serve(&w, src, ws, &nomatch_ver, cap, false)?;
                    let rr = serve(&w, Source::Raw, ws, &nomatch_ver, cap, false)?;
                    worst_runs[si - 1].push((rr, rb));
                }
            }
            let rec = json!({"principal": p.name, "pass": pass, "secs": t.elapsed().as_secs_f64(), "loadavg_after": loadavg()});
            eprintln!("{rec}");
            pass_log.push(rec);
        }
        // Answers equal raw's.
        for si in 1..n_src {
            for &qi in &live {
                let (a0, b0) = (&runs[0][qi][0], &runs[si][qi][0]);
                ensure!(
                    (a0.matched, a0.verified_docs, a0.stopped)
                        == (b0.matched, b0.verified_docs, b0.stopped),
                    "{}: query {} answered differently from raw",
                    layouts[si - 1].kind.name(),
                    qs[qi].id
                );
            }
        }
        let mut per_src = Vec::new();
        for si in 0..n_src {
            let name = if si == 0 {
                "raw"
            } else {
                layouts[si - 1].kind.name()
            };
            let mut out = serde_json::Map::new();
            for (label, want_topk) in [("topk", true), ("exhaustive", false)] {
                let sel: Vec<usize> = live
                    .iter()
                    .copied()
                    .filter(|&qi| qs[qi].topk == want_topk)
                    .collect();
                let mut t: Vec<f64> = sel
                    .iter()
                    .map(|&qi| {
                        let mut v: Vec<f64> = runs[si][qi].iter().map(|r| r.elapsed_ms).collect();
                        v.sort_by(f64::total_cmp);
                        quantile(&v, 0.5)
                    })
                    .collect();
                let mut amp: Vec<f64> = sel
                    .iter()
                    .filter(|&&qi| runs[si][qi][0].verified_bytes > 0)
                    .map(|&qi| {
                        let r = &runs[si][qi][0];
                        if si == 0 {
                            1.0
                        } else {
                            r.decoded as f64 / r.verified_bytes as f64
                        }
                    })
                    .collect();
                let mut peak: Vec<f64> =
                    sel.iter().map(|&qi| runs[si][qi][0].peak as f64).collect();
                let mut decodes: Vec<f64> = sel
                    .iter()
                    .map(|&qi| runs[si][qi][0].decodes as f64)
                    .collect();
                let stopped = sel
                    .iter()
                    .filter(|&&qi| runs[si][qi][0].stopped.is_some())
                    .count();
                out.insert(
                    label.into(),
                    json!({
                        "ms": dist(&mut t),
                        "amplification": dist(&mut amp),
                        "peak_cache_bytes": dist(&mut peak),
                        "blocks_decoded": dist(&mut decodes),
                        "stopped_by_budget": stopped,
                    }),
                );
            }
            if si > 0 {
                let wr = &worst_runs[si - 1];
                let mut traw: Vec<f64> = wr.iter().map(|x| x.0.elapsed_ms).collect();
                let mut tblk: Vec<f64> = wr.iter().map(|x| x.1.elapsed_ms).collect();
                let b = &wr[0].1;
                traw.sort_by(f64::total_cmp);
                tblk.sort_by(f64::total_cmp);
                let amp = if b.verified_bytes == 0 {
                    Value::Null
                } else {
                    json!(b.decoded as f64 / b.verified_bytes as f64)
                };
                out.insert(
                    "worst".into(),
                    json!({
                        "docs": worst_sets[si - 1].order.len(),
                        "requested_bytes": b.verified_bytes,
                        "decoded_bytes": b.decoded,
                        "amplification": amp,
                        "raw_ms_median": quantile(&traw, 0.5),
                        "blocks_ms_median": quantile(&tblk, 0.5),
                        "stopped": b.stopped,
                    }),
                );
            }
            per_src.push(json!({"name": name, "reads": out}));
        }
        let mut vsizes: Vec<f64> = live
            .iter()
            .map(|&qi| prepared[qi].order.len() as f64)
            .collect();
        let mut vbytes: Vec<f64> = live
            .iter()
            .map(|&qi| runs[0][qi][0].verified_bytes as f64)
            .collect();
        timing.push(json!({
            "principal": p.name,
            "refs": p.refs.len(),
            "queries": qs.len(),
            "nonempty": live.len(),
            "topk": live.iter().filter(|&&qi| qs[qi].topk).count(),
            "full_scans": live.iter().filter(|&&qi| qs[qi].full_scan).count(),
            "v_docs": dist(&mut vsizes),
            "requested_bytes": dist(&mut vbytes),
            "layouts": per_src,
            "pass_log": pass_log,
        }));
    }

    // Determinism: for each reader, every layout built over all refs
    // (hidden present) and over the reader's refs only (hidden absent); the
    // decoded frames of each query's read set, in served order, must be
    // the same.
    let mut determinism = Vec::new();
    for p in &checks {
        let mut prepared: Vec<(String, Prepared, &Verifier)> = qs
            .iter()
            .map(|q| {
                Ok((
                    q.id.clone(),
                    prepare(&w, p, q.cands.as_deref(), q.k)?,
                    &q.ver,
                ))
            })
            .collect::<Result<_>>()?;
        prepared.push((
            "all-visible".into(),
            prepare(&w, p, None, None)?,
            &nomatch_ver,
        ));
        prepared.retain(|x| !x.1.order.is_empty());
        let mut per = Vec::new();
        for (li, &k) in kinds.iter().enumerate() {
            let present = &layouts[li];
            let absent = build(&w, k, &p.present)?;
            round_trip(&w, &absent)?;
            let mut differ = 0usize;
            let mut ratios: Vec<f64> = Vec::new();
            let mut full = Value::Null;
            for (id, pq, ver) in &prepared {
                let a1 = serve(&w, Source::Blocks(present), pq, ver, cap, true)?;
                let a2 = serve(&w, Source::Blocks(&absent), pq, ver, cap, true)?;
                ensure!(
                    (a1.matched, a1.verified_docs) == (a2.matched, a2.verified_docs),
                    "answers differ"
                );
                if a1.hash != a2.hash || a1.decoded != a2.decoded {
                    differ += 1;
                }
                if a2.decoded > 0 {
                    ratios.push(a1.decoded as f64 / a2.decoded as f64);
                }
                if id == "all-visible" {
                    full = json!({
                        "present_decoded": a1.decoded,
                        "absent_decoded": a2.decoded,
                        "same": a1.hash == a2.hash,
                    });
                }
            }
            per.push(json!({
                "layout": k.name(),
                "read_sets": prepared.len(),
                "differ": differ,
                "present_over_absent_decoded": dist(&mut ratios),
                "all_visible_docs": full,
                "absent_frames": absent.frames.len(),
            }));
            eprintln!(
                "determinism {} {}: {differ} of {} differ",
                p.name,
                k.name(),
                prepared.len()
            );
        }
        determinism.push(json!({
            "principal": p.name,
            "refs": p.refs.len(),
            "layouts": per,
        }));
    }

    let report = json!({
        "docs": w.n,
        "raw_bytes": raw_bytes,
        "logical_bytes": logical,
        "refs": n_refs,
        "repos": w.repos,
        "classes": a.classes,
        "docs_in_more_than_one_repo": shared_docs,
        "repo_reader": repo_split.map(|(m, c)| json!({"mask": m, "crossing_docs": c})),
        "refsets": {
            "count": refsets.len(),
            "bytes": dist(&mut rs_bytes),
            "docs": dist(&mut rs_docs),
        },
        "cache_bound_bytes": cap,
        "passes": a.passes,
        "layouts": report_layouts,
        "timing": timing,
        "determinism": determinism,
    });
    std::fs::write(&a.out, serde_json::to_vec_pretty(&report)?)?;
    Ok(())
}

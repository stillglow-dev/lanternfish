//! `content-bench served-doc`: per-document frames (one compressed frame
//! per indexed file version) timed on the server's verify loop, with the
//! same candidates, order, budgets and integrity check as `served`.
//!
//! ```text
//! content-bench served-doc --index <index dir> --out report.json \
//!     [--manifest <manifest>] [--queries <dev.jsonl>]
//! ```
//!
//! Layouts (all built in memory, never written to disk):
//!
//! - `lz4`: an `lz4_flex` block per doc.
//! - `zstd1`, `zstd3`: a zstd frame per doc at that level.
//! - `zstd3-dict`: zstd level 3 with one dictionary per repository, trained
//!   on that repository's docs. A doc in several repositories has a frame
//!   per repository, so a reader always decodes with a dictionary of its own
//!   repository (the copy of its doc's smallest visible occurrence).
//! - `zstd3-dict-class`: one dictionary, and a frame copy, per (repository,
//!   ref class).
//! - `zstd3-dict-default`: one dictionary per repository, trained only on the
//!   docs of its default branch (needs `--manifest`).
//!
//! Every frame read checks a BLAKE3 sum of the compressed frame and the
//! decoded length. Dictionary training samples are ordered by blob key,
//! never by doc id (doc ids depend on hidden repositories).
//!
//! The loop follows the server's order of operations (core.rs 2441-2480):
//! the k + 1 stop, the deadline check, then the read, then the verify cap on
//! the requested (raw) length. So the doc that reaches the cap is decoded
//! and not verified, as the server would.
//!
//! Three loop modes: canonical (the k + 1 stop), ranked (all of V, no k
//! stop, core.rs 2441 `target.filter(|_| rank.is_none())`), and canonical
//! with the per-query LRU cache of `served` in front of the decoder.

use std::collections::{BinaryHeap, HashMap};
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Parser;
use lanternfish_core::{Manifest, Query, SearchOpts};
use lanternfish_index::generation::Generation;
use lanternfish_index::search::Verifier;
use rand::SeedableRng;
use rand::seq::SliceRandom;
use rand_chacha::ChaCha8Rng;
use rayon::prelude::*;
use serde_json::{Value, json};
use zstd::zstd_safe::{self, CCtx, CDict, DCtx, DDict};

use crate::served::{
    CopyBy, Key, Prepared, Principal, VERIFY_CAP, WALL, World, dist, fnv, generate, prepare,
    principal,
};
use crate::{load_sampled, loadavg, ms, quantile, zerr};

const DICT_LEVEL: i32 = 3;
const DICT_SIZE: usize = 112 << 10;
const DICT_SAMPLE: usize = 100 * DICT_SIZE;
const DICT_SAMPLE_CAP: usize = 128 << 10;
const NO_DICT: u32 = u32::MAX;

#[derive(Debug, Parser)]
#[command(name = "content-bench served-doc")]
pub struct DocArgs {
    /// Index directory (a generation, or a segment without `CURRENT`).
    #[arg(long)]
    index: PathBuf,
    /// Report (JSON).
    #[arg(long)]
    out: PathBuf,
    /// Manifest, for the default branch of each repository
    /// (`zstd3-dict-default` is skipped without it).
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Query files (JSONL) to sample from; their filters are dropped.
    #[arg(long)]
    queries: Vec<PathBuf>,
    #[arg(long, default_value_t = 12)]
    per_class: usize,
    #[arg(long, default_value_t = 4)]
    max_full_scans: usize,
    #[arg(long, default_value_t = 150)]
    generated: usize,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Timed passes.
    #[arg(long, default_value_t = 3)]
    passes: usize,
    /// Per-query cache bound, MiB (the cached mode only).
    #[arg(long, default_value_t = 64)]
    cache_mib: usize,
    /// Layouts also timed with the cache (names, exact).
    #[arg(long, default_values_t = ["lz4".to_string(), "zstd3".to_string()])]
    cached: Vec<String>,
    /// Ref classes per repository (simulated, by a hash of the ref name).
    #[arg(long, default_value_t = 4)]
    classes: u32,
    /// Only layouts whose name is one of these (raw always runs).
    #[arg(long)]
    only: Vec<String>,
    /// Repetitions of each single-file decode.
    #[arg(long, default_value_t = 101)]
    single_reps: usize,
    /// Skip the timed passes.
    #[arg(long)]
    no_timing: bool,
}

// ---------------------------------------------------------------------------
// Layouts.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dict {
    Repo,
    RepoClass,
    Default,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    Lz4,
    Zstd(i32),
    Dict(Dict),
}

impl Codec {
    fn name(self) -> String {
        match self {
            Codec::Lz4 => "lz4".into(),
            Codec::Zstd(l) => format!("zstd{l}"),
            Codec::Dict(Dict::Repo) => "zstd3-dict".into(),
            Codec::Dict(Dict::RepoClass) => "zstd3-dict-class".into(),
            Codec::Dict(Dict::Default) => "zstd3-dict-default".into(),
        }
    }
    fn copy(self) -> CopyBy {
        match self {
            Codec::Lz4 | Codec::Zstd(_) => CopyBy::One,
            Codec::Dict(Dict::Repo | Dict::Default) => CopyBy::Repo,
            Codec::Dict(Dict::RepoClass) => CopyBy::RepoClass,
        }
    }
    fn level(self) -> i32 {
        match self {
            Codec::Lz4 => 0,
            Codec::Zstd(l) => l,
            Codec::Dict(_) => DICT_LEVEL,
        }
    }
    const ALL: [Codec; 6] = [
        Codec::Lz4,
        Codec::Zstd(1),
        Codec::Zstd(3),
        Codec::Dict(Dict::Repo),
        Codec::Dict(Dict::RepoClass),
        Codec::Dict(Dict::Default),
    ];
}

#[derive(Clone, Copy)]
struct Frame {
    off: u64,
    clen: u32,
    rlen: u32,
    /// Dictionary index, or [`NO_DICT`].
    dict: u32,
}

struct PerDoc {
    codec: Codec,
    data: Vec<u8>,
    frames: Vec<Frame>,
    sums: Vec<blake3::Hash>,
    /// Per doc: (copy key, frame).
    place: Vec<Vec<(u32, u32)>>,
    dicts: Vec<Vec<u8>>,
    ddicts: Vec<Option<DDict<'static>>>,
    input_bytes: u64,
    train: Duration,
    compress: Duration,
}

impl PerDoc {
    fn locate(&self, d: u32, copy: u32) -> Result<u32> {
        self.place[d as usize]
            .iter()
            .find(|p| p.0 == copy)
            .map(|p| p.1)
            .with_context(|| format!("doc {d} has no copy {copy}"))
    }
    fn dict_bytes(&self) -> u64 {
        self.dicts.iter().map(|d| d.len() as u64).sum()
    }
    fn stored(&self) -> u64 {
        // Per frame: off u64 + clen u32 + rlen u32 + BLAKE3 32 B. A layout
        // with copies also needs (copy key, frame) per placement, 8 B.
        let placements: u64 = if self.codec.copy() == CopyBy::One {
            0
        } else {
            8 * self.place.iter().map(|p| p.len() as u64).sum::<u64>()
        };
        self.data.len() as u64 + 48 * self.frames.len() as u64 + placements + self.dict_bytes()
    }
}

fn cctx(level: i32) -> Result<CCtx<'static>> {
    let mut c = CCtx::create();
    c.set_parameter(zstd_safe::CParameter::CompressionLevel(level))
        .map_err(zerr)?;
    Ok(c)
}

/// The dictionary key of a doc's copy: the copy key itself.
fn n_dict_keys(w: &World<'_>, codec: Codec) -> usize {
    match codec.copy() {
        CopyBy::One => 0,
        CopyBy::Repo => w.repos.len(),
        CopyBy::RepoClass => w.repos.len() * w.classes as usize,
    }
}

/// Train the dictionaries of `codec` over the occurrences `present` keeps.
/// The training set of a key is ordered by blob key and cut at
/// [`DICT_SAMPLE`] bytes (each sample at most [`DICT_SAMPLE_CAP`]).
fn train(
    w: &World<'_>,
    codec: Codec,
    present: &[bool],
    defaults: &[Option<u32>],
) -> Result<Vec<Vec<u8>>> {
    let Codec::Dict(how) = codec else {
        return Ok(Vec::new());
    };
    let n = n_dict_keys(w, codec);
    let mut sets: Vec<Vec<u32>> = vec![Vec::new(); n];
    for d in 0..w.n {
        let mut keys: Vec<u32> = Vec::new();
        for &(r, _) in &w.occ[d as usize] {
            if !present[r as usize] {
                continue;
            }
            let repo = w.ref_repo[r as usize];
            let ok = match how {
                Dict::Repo | Dict::RepoClass => true,
                Dict::Default => defaults.get(repo as usize).copied().flatten() == Some(r),
            };
            if ok {
                keys.push(w.copy_key(codec.copy(), r));
            }
        }
        keys.sort_unstable();
        keys.dedup();
        for k in keys {
            sets[k as usize].push(d);
        }
    }
    sets.into_par_iter()
        .map(|mut ds| -> Result<Vec<u8>> {
            ds.sort_unstable_by_key(|&d| w.blob[d as usize]);
            let mut samples: Vec<&[u8]> = Vec::new();
            let mut total = 0usize;
            for d in ds {
                let c = w.content(d)?;
                let c = &c[..c.len().min(DICT_SAMPLE_CAP)];
                if c.is_empty() {
                    continue;
                }
                samples.push(c);
                total += c.len();
                if total >= DICT_SAMPLE {
                    break;
                }
            }
            if samples.len() < 8 {
                return Ok(Vec::new());
            }
            Ok(zstd::dict::from_samples(&samples, DICT_SIZE).unwrap_or_default())
        })
        .collect()
}

fn compress_one(
    codec: Codec,
    cctx: &mut CCtx<'_>,
    cdict: Option<&CDict<'_>>,
    src: &[u8],
) -> Result<Vec<u8>> {
    if codec == Codec::Lz4 {
        let mut out = vec![0u8; lz4_flex::block::get_maximum_output_size(src.len())];
        let n = lz4_flex::block::compress_into(src, &mut out).map_err(|e| anyhow!("lz4: {e}"))?;
        out.truncate(n);
        return Ok(out);
    }
    let mut out = Vec::with_capacity(zstd_safe::compress_bound(src.len()));
    match cdict {
        Some(cd) => cctx.compress_using_cdict(&mut out, src, cd).map_err(zerr)?,
        None => cctx.compress2(&mut out, src).map_err(zerr)?,
    };
    Ok(out)
}

/// Build `codec` over the occurrences `present` keeps, on `pool`.
fn build(
    w: &World<'_>,
    codec: Codec,
    present: &[bool],
    defaults: &[Option<u32>],
    pool: &rayon::ThreadPool,
) -> Result<PerDoc> {
    let t0 = Instant::now();
    let dicts = pool.install(|| train(w, codec, present, defaults))?;
    let train_time = t0.elapsed();
    let t1 = Instant::now();
    let cdicts: Vec<Option<CDict<'static>>> = dicts
        .iter()
        .map(|d| (!d.is_empty()).then(|| CDict::create(d, DICT_LEVEL)))
        .collect();
    // Frames: (doc, copy key), one per copy the doc has among `present`.
    let mut plan: Vec<(u32, u32)> = Vec::new();
    for d in 0..w.n {
        let mut keys: Vec<u32> = w.occ[d as usize]
            .iter()
            .filter(|&&(r, _)| present[r as usize])
            .map(|&(r, _)| w.copy_key(codec.copy(), r))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        for k in keys {
            plan.push((d, k));
        }
    }
    let parts: Vec<Result<Vec<u8>>> = pool.install(|| {
        plan.par_iter()
            .map_init(
                || cctx(codec.level().max(1)),
                |c, &(d, k)| {
                    let c = c.as_mut().map_err(|e| anyhow!("{e}"))?;
                    let cd = match codec {
                        Codec::Dict(_) => cdicts[k as usize].as_ref(),
                        _ => None,
                    };
                    compress_one(codec, c, cd, w.content(d)?)
                },
            )
            .collect()
    });
    let mut data = Vec::new();
    let mut frames = Vec::with_capacity(plan.len());
    let mut sums = Vec::with_capacity(plan.len());
    let mut place: Vec<Vec<(u32, u32)>> = vec![Vec::new(); w.n as usize];
    let mut input_bytes = 0u64;
    for (fi, (part, &(d, k))) in parts.into_iter().zip(&plan).enumerate() {
        let c = part?;
        sums.push(blake3::hash(&c));
        let dict = match codec {
            Codec::Dict(_) if cdicts[k as usize].is_some() => k,
            _ => NO_DICT,
        };
        frames.push(Frame {
            off: data.len() as u64,
            clen: u32::try_from(c.len())?,
            rlen: w.len[d as usize],
            dict,
        });
        data.extend_from_slice(&c);
        place[d as usize].push((k, u32::try_from(fi)?));
        input_bytes += u64::from(w.len[d as usize]);
    }
    let compress = t1.elapsed();
    let ddicts = dicts
        .iter()
        .map(|d| (!d.is_empty()).then(|| DDict::create(d)))
        .collect();
    Ok(PerDoc {
        codec,
        data,
        frames,
        sums,
        place,
        dicts,
        ddicts,
        input_bytes,
        train: train_time,
        compress,
    })
}

/// Decode frame `f` into `buf[..rlen]`, after its integrity check. Returns
/// rlen and the compressed frame.
fn decode_into<'l>(
    l: &'l PerDoc,
    f: u32,
    dctx: &mut DCtx<'_>,
    buf: &mut Vec<u8>,
    check: bool,
) -> Result<(usize, &'l [u8])> {
    let fr = l
        .frames
        .get(f as usize)
        .with_context(|| format!("frame {f} out of range"))?;
    let end = fr.off as usize + fr.clen as usize;
    ensure!(end <= l.data.len(), "frame {f} outside the data");
    let src = &l.data[fr.off as usize..end];
    ensure!(
        !check || blake3::hash(src) == l.sums[f as usize],
        "frame {f}: bad sum"
    );
    let rlen = fr.rlen as usize;
    let n = match l.codec {
        Codec::Lz4 => {
            if buf.len() < rlen {
                buf.resize(rlen, 0);
            }
            lz4_flex::block::decompress_into(src, &mut buf[..rlen])
                .map_err(|e| anyhow!("lz4: {e}"))?
        }
        Codec::Zstd(_) | Codec::Dict(_) => {
            buf.clear();
            buf.reserve(rlen);
            let dd = (fr.dict != NO_DICT)
                .then(|| l.ddicts.get(fr.dict as usize).and_then(Option::as_ref))
                .flatten();
            match dd {
                Some(dd) => dctx.decompress_using_ddict(buf, src, dd).map_err(zerr)?,
                None => {
                    ensure!(fr.dict == NO_DICT, "frame {f}: missing dictionary");
                    dctx.decompress(buf, src).map_err(zerr)?
                }
            }
        }
    };
    ensure!(n == rlen, "frame {f}: wrong length");
    Ok((rlen, src))
}

/// Every placement of every doc decodes to its bytes.
fn round_trip(w: &World<'_>, l: &PerDoc) -> Result<()> {
    let bad: usize = (0..w.n)
        .into_par_iter()
        .map_init(
            || (DCtx::create(), Vec::new()),
            |(dctx, buf), d| -> Result<usize> {
                let mut bad = 0;
                for &(_, f) in &l.place[d as usize] {
                    let (n, _) = decode_into(l, f, dctx, buf, true)?;
                    if buf[..n] != *w.content(d)? {
                        bad += 1;
                    }
                }
                Ok(bad)
            },
        )
        .try_reduce(|| 0, |a, b| Ok(a + b))?;
    ensure!(
        bad == 0,
        "{}: {bad} frames do not round-trip",
        l.codec.name()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// The per-query reader and the served loop.

/// `served`'s per-query LRU, over decoded frames.
struct Lru {
    cap: usize,
    map: HashMap<u32, (Arc<Vec<u8>>, u64)>,
    tick: u64,
    held: usize,
}

struct Reader {
    check: bool,
    dctx: DCtx<'static>,
    buf: Vec<u8>,
    lru: Option<Lru>,
    decoded: u64,
    cread: u64,
    decodes: u64,
    hits: u64,
    peak: usize,
    dhash: Option<blake3::Hasher>,
    chash: Option<blake3::Hasher>,
}

impl Reader {
    fn new(cache: Option<usize>, hash: bool, check: bool) -> Self {
        Reader {
            check,
            dctx: DCtx::create(),
            buf: Vec::new(),
            lru: cache.map(|cap| Lru {
                cap,
                map: HashMap::new(),
                tick: 0,
                held: 0,
            }),
            decoded: 0,
            cread: 0,
            decodes: 0,
            hits: 0,
            peak: 0,
            dhash: hash.then(blake3::Hasher::new),
            chash: hash.then(blake3::Hasher::new),
        }
    }

    fn count(&mut self, src: &[u8], out: &[u8]) {
        self.decoded += out.len() as u64;
        self.cread += src.len() as u64;
        self.decodes += 1;
        if let Some(h) = &mut self.dhash {
            h.update(out);
        }
        if let Some(h) = &mut self.chash {
            h.update(src);
        }
    }

    /// Decode into the reader's buffer; returns the length.
    fn decode(&mut self, l: &PerDoc, f: u32) -> Result<usize> {
        let mut buf = std::mem::take(&mut self.buf);
        let (n, src) = decode_into(l, f, &mut self.dctx, &mut buf, self.check)?;
        self.count(src, &buf[..n]);
        self.peak = self.peak.max(n);
        self.buf = buf;
        Ok(n)
    }

    /// Through the LRU: a hit returns the held frame; a miss decodes into a
    /// fresh buffer and evicts least recently used frames to fit.
    fn cached(&mut self, l: &PerDoc, f: u32) -> Result<Arc<Vec<u8>>> {
        let lru = self.lru.as_mut().context("no cache")?;
        lru.tick += 1;
        if let Some(e) = lru.map.get_mut(&f) {
            e.1 = lru.tick;
            self.hits += 1;
            return Ok(e.0.clone());
        }
        let mut buf = Vec::new();
        let (n, src) = decode_into(l, f, &mut self.dctx, &mut buf, self.check)?;
        buf.truncate(n);
        let lru = self.lru.as_mut().context("no cache")?;
        while lru.held + buf.len() > lru.cap && !lru.map.is_empty() {
            let (&old, _) = lru
                .map
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .context("cache is not empty")?;
            if let Some((b, _)) = lru.map.remove(&old) {
                lru.held -= b.len();
            }
        }
        lru.held += buf.len();
        let held = lru.held;
        let tick = lru.tick;
        let a = Arc::new(buf);
        lru.map.insert(f, (a.clone(), tick));
        self.count(src, &a);
        self.peak = self.peak.max(held);
        Ok(a)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Canonical,
    Ranked,
    Cached,
    /// Canonical without the BLAKE3 check: a breakdown row only.
    Unchecked,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Canonical => "canonical",
            Mode::Ranked => "ranked",
            Mode::Cached => "canonical-cached",
            Mode::Unchecked => "canonical-unchecked",
        }
    }
}

#[derive(Default, Clone)]
struct Run {
    elapsed_ms: f64,
    verified_docs: u64,
    verified_bytes: u64,
    matched: u64,
    stopped: Option<&'static str>,
    decoded: u64,
    cread: u64,
    decodes: u64,
    hits: u64,
    peak: u64,
    dhash: Option<String>,
    chash: Option<String>,
}

/// `run_inner()` of core.rs (2436-2500, 2655-2662), one thread, over raw
/// (`l == None`) or per-doc frames.
#[allow(clippy::too_many_arguments)]
fn serve(
    w: &World<'_>,
    l: Option<&PerDoc>,
    mode: Mode,
    pq: &Prepared,
    ver: &Verifier,
    cache_cap: usize,
    hash: bool,
) -> Result<Run> {
    let mut rd = Reader::new(
        (mode == Mode::Cached).then_some(cache_cap),
        hash,
        mode != Mode::Unchecked,
    );
    let started = Instant::now();
    let deadline = started + WALL;
    let stop = || Instant::now() >= deadline;
    let target = match mode {
        Mode::Ranked => None,
        Mode::Canonical | Mode::Cached | Mode::Unchecked => pq.k.map(|k| k + 1),
    };
    let copy = l.map_or(CopyBy::One, |l| l.codec.copy());
    let mut heap: BinaryHeap<Key> = BinaryHeap::new();
    let mut out = Vec::new();
    let mut r = Run::default();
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
        let held: Arc<Vec<u8>>;
        let content: &[u8] = match l {
            None => {
                let c = w.content(e.doc)?;
                rd.count(&[], c);
                c
            }
            Some(l) => {
                let f = l.locate(e.doc, w.copy_key(copy, e.min_ref))?;
                if mode == Mode::Cached {
                    held = rd.cached(l, f)?;
                    &held[..]
                } else {
                    let n = rd.decode(l, f)?;
                    &rd.buf[..n]
                }
            }
        };
        let len = content.len() as u64;
        if r.verified_bytes + len > VERIFY_CAP {
            r.stopped = Some("verify_bytes");
            break;
        }
        r.verified_bytes += len;
        r.verified_docs += 1;
        out.clear();
        if !ver.matching_lines_until(content, &mut out, &stop) {
            r.verified_bytes -= len;
            r.verified_docs -= 1;
            r.stopped = Some("deadline");
            break;
        }
        if out.is_empty() {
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
    r.decoded = rd.decoded;
    r.cread = rd.cread;
    r.decodes = rd.decodes;
    r.hits = rd.hits;
    r.peak = rd.peak as u64;
    r.dhash = rd.dhash.map(|h| h.finalize().to_hex().to_string());
    r.chash = rd.chash.map(|h| h.finalize().to_hex().to_string());
    Ok(r)
}

struct Q {
    id: String,
    topk: bool,
    ver: Verifier,
    cands: Option<Vec<u32>>,
    k: Option<usize>,
}

/// Median ms of `reps` runs of `f`.
fn time_reps(reps: usize, mut f: impl FnMut() -> Result<()>) -> Result<f64> {
    let mut v = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t = Instant::now();
        f()?;
        v.push(ms(t.elapsed()));
    }
    v.sort_by(f64::total_cmp);
    Ok(quantile(&v, 0.5))
}

fn single_file_reads(w: &World<'_>, layouts: &[PerDoc], reps: usize) -> Result<Value> {
    let mut by_len: Vec<u32> = (0..w.n).collect();
    by_len.sort_unstable_by_key(|&d| (w.len[d as usize], w.blob[d as usize]));
    let pick = |q: f64| by_len[((by_len.len() - 1) as f64 * q).round() as usize];
    let mut out = Vec::new();
    for (label, d) in [("p50", pick(0.5)), ("p99", pick(0.99)), ("max", pick(1.0))] {
        let len = w.len[d as usize];
        let raw = time_reps(reps, || {
            let c = w.content(d)?;
            black_box(c.iter().map(|&b| u64::from(b)).sum::<u64>());
            Ok(())
        })?;
        let mut row = serde_json::Map::new();
        row.insert("doc".into(), json!(label));
        row.insert("bytes".into(), json!(len));
        row.insert("raw_ms".into(), json!(raw));
        for l in layouts {
            let f = l.place[d as usize].first().context("doc has no frame")?.1;
            let mut dctx = DCtx::create();
            let mut buf = Vec::new();
            let t = time_reps(reps, || {
                let (n, _) = decode_into(l, f, &mut dctx, &mut buf, true)?;
                black_box(&buf[..n]);
                Ok(())
            })?;
            let fr = l.frames[f as usize];
            let src = &l.data[fr.off as usize..fr.off as usize + fr.clen as usize];
            let check = time_reps(reps, || {
                black_box(blake3::hash(black_box(src)));
                Ok(())
            })?;
            row.insert(
                l.codec.name(),
                json!({"ms": t, "check_ms": check, "clen": fr.clen, "mb_per_s": f64::from(len) / t / 1e3}),
            );
        }
        out.push(Value::Object(row));
    }
    Ok(Value::Array(out))
}

/// Per-variant statistics over queries of one kind.
fn summarize(runs: &[Vec<Run>], sel: &[usize]) -> Value {
    let med = |qi: usize| {
        let mut v: Vec<f64> = runs[qi].iter().map(|r| r.elapsed_ms).collect();
        v.sort_by(f64::total_cmp);
        quantile(&v, 0.5)
    };
    let mut t: Vec<f64> = sel.iter().map(|&qi| med(qi)).collect();
    let first = |qi: usize| &runs[qi][0];
    let mut decoded: Vec<f64> = sel.iter().map(|&qi| first(qi).decoded as f64).collect();
    let mut requested: Vec<f64> = sel
        .iter()
        .map(|&qi| first(qi).verified_bytes as f64)
        .collect();
    let mut cread: Vec<f64> = sel.iter().map(|&qi| first(qi).cread as f64).collect();
    let mut gap: Vec<f64> = sel
        .iter()
        .map(|&qi| (first(qi).decoded - first(qi).verified_bytes) as f64)
        .collect();
    let gap_queries = sel
        .iter()
        .filter(|&&qi| first(qi).decoded != first(qi).verified_bytes)
        .count();
    let mut peak: Vec<f64> = sel.iter().map(|&qi| first(qi).peak as f64).collect();
    let hits: u64 = sel.iter().map(|&qi| first(qi).hits).sum();
    let decodes: u64 = sel.iter().map(|&qi| first(qi).decodes).sum();
    let verified: u64 = sel.iter().map(|&qi| first(qi).verified_docs).sum();
    let stopped: HashMap<&str, usize> = sel.iter().fold(HashMap::new(), |mut m, &qi| {
        if let Some(s) = first(qi).stopped {
            *m.entry(s).or_default() += 1;
        }
        m
    });
    json!({
        "queries": sel.len(),
        "ms": dist(&mut t),
        "decoded_bytes": dist(&mut decoded),
        "requested_bytes": dist(&mut requested),
        "compressed_read_bytes": dist(&mut cread),
        "decoded_minus_requested": dist(&mut gap),
        "queries_decoded_ne_requested": gap_queries,
        "decodes": decodes,
        "verified_docs": verified,
        "cache_hits": hits,
        "peak_bytes": dist(&mut peak),
        "stopped": stopped,
    })
}

fn default_refs(w: &World<'_>, g: &Generation, manifest: &Manifest) -> Vec<Option<u32>> {
    w.repos
        .iter()
        .map(|repo| {
            let def = manifest
                .repos
                .iter()
                .find(|r| &r.repo_id == repo)
                .map(|r| r.default_branch.as_str())?;
            g.live_refs()
                .iter()
                .position(|r| &r.repo == repo && r.name == def)
                .map(|i| i as u32)
        })
        .collect()
}

pub fn main(a: DocArgs) -> Result<()> {
    let g = Generation::open(&a.index, None).context("opening the index")?;
    let w = World::new(&g, a.classes)?;
    (0..w.n)
        .into_par_iter()
        .try_for_each(|d| w.content(d).map(|_| ()))?;
    let raw_bytes: u64 = w.len.iter().map(|&l| u64::from(l)).sum();
    let threads = rayon::current_num_threads();
    eprintln!(
        "{} docs, {raw_bytes} bytes, {} refs, {} repos, {threads} threads",
        w.n,
        w.ref_repo.len(),
        w.repos.len()
    );
    let manifest = a.manifest.as_ref().map(Manifest::load).transpose()?;
    let defaults: Vec<Option<u32>> = match &manifest {
        Some(m) => default_refs(&w, &g, m),
        None => vec![None; w.repos.len()],
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()?;
    let single = rayon::ThreadPoolBuilder::new().num_threads(1).build()?;

    // Principals.
    let all = principal(&w, "all", |_| true);
    let class = principal(&w, "class0", |r| w.ref_class[r as usize] == 0);
    let one_in_ten = principal(&w, "ref1in10", |r| {
        let info = &g.live_refs()[r as usize];
        fnv(&format!("{}\n{}", info.repo, info.name)) % 10 == 0
    });
    let is_default = |r: u32| defaults.contains(&Some(r));
    let class_d = principal(&w, "class0+default", |r| {
        w.ref_class[r as usize] == 0 || is_default(r)
    });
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
    let mut checks: Vec<&Principal> = Vec::new();
    if let Some(p) = &repo_p {
        checks.push(p);
    }
    checks.push(&class);
    checks.push(&one_in_ten);
    if manifest.is_some() {
        checks.push(&class_d);
    }

    // Layouts: built single-threaded (timed, then dropped) and on the pool
    // (kept).
    let codecs: Vec<Codec> = Codec::ALL
        .into_iter()
        .filter(|c| a.only.is_empty() || a.only.contains(&c.name()))
        .filter(|c| manifest.is_some() || *c != Codec::Dict(Dict::Default))
        .collect();
    let mut layouts: Vec<PerDoc> = Vec::new();
    let mut report_layouts = vec![json!({
        "name": "raw",
        "stored_bytes": raw_bytes + 16 * u64::from(w.n),
        "ratio": 1.0,
    })];
    for &c in &codecs {
        let s = build(&w, c, &all.present, &defaults, &single)?;
        let (s_train, s_compress) = (s.train, s.compress);
        drop(s);
        let l = build(&w, c, &all.present, &defaults, &pool)?;
        round_trip(&w, &l)?;
        let dicts_trained = l.dicts.iter().filter(|d| !d.is_empty()).count();
        eprintln!(
            "{}: {} frames, {} stored, train {:?} / {:?}, compress {:?} / {:?} (1 thread / pool)",
            c.name(),
            l.frames.len(),
            l.stored(),
            s_train,
            l.train,
            s_compress,
            l.compress
        );
        report_layouts.push(json!({
            "name": c.name(),
            "frames": l.frames.len(),
            "data_bytes": l.data.len(),
            "dict_bytes": l.dict_bytes(),
            "dicts": l.dicts.len(),
            "dicts_trained": dicts_trained,
            "stored_bytes": l.stored(),
            "ratio": raw_bytes as f64 / l.stored() as f64,
            "input_bytes": l.input_bytes,
            "copies_factor": l.input_bytes as f64 / raw_bytes as f64,
            "build_ms": {
                "train_1thread": ms(s_train),
                "compress_1thread": ms(s_compress),
                "train_pool": ms(l.train),
                "compress_pool": ms(l.compress),
                "pool_threads": threads,
            },
        }));
        layouts.push(l);
    }

    let single_reads = single_file_reads(&w, &layouts, a.single_reps)?;

    // Queries.
    let mut rng = ChaCha8Rng::seed_from_u64(a.seed);
    let mut queries: Vec<Query> =
        load_sampled(&a.queries, a.per_class, a.max_full_scans, &mut rng)?;
    let pool_docs: Vec<u32> = w.g.docs_of_refs(&class.refs)?.iter().collect();
    queries.extend(generate(&w, &pool_docs, a.generated, &mut rng)?);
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
            ver: Verifier::new(q)?,
            cands: plan.cands,
            k,
        });
    }
    let nomatch: Query = serde_json::from_value(json!({
        "id": "nomatch", "class": "C1", "pattern": "qzxqzjqzxqzjqzxqzj",
        "is_regex": false, "case_sensitive": true, "filters": {}, "k": null,
    }))?;
    let nomatch_ver = Verifier::new(&nomatch)?;

    // Timing.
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
        let topk: Vec<usize> = live.iter().copied().filter(|&qi| qs[qi].topk).collect();
        let exh: Vec<usize> = live.iter().copied().filter(|&qi| !qs[qi].topk).collect();
        // Variants: (layout index or None for raw, mode).
        let mut variants: Vec<(Option<usize>, Mode)> = Vec::new();
        let modes: &[Mode] = if p.name == "all" {
            &[Mode::Canonical, Mode::Ranked, Mode::Cached, Mode::Unchecked]
        } else {
            &[Mode::Canonical]
        };
        for &m in modes {
            let extra = matches!(m, Mode::Cached | Mode::Unchecked);
            if !extra {
                variants.push((None, m));
            }
            for (li, l) in layouts.iter().enumerate() {
                if !extra || a.cached.contains(&l.codec.name()) {
                    variants.push((Some(li), m));
                }
            }
        }
        let mut runs: Vec<Vec<Vec<Run>>> = vec![vec![Vec::new(); qs.len()]; variants.len()];
        let mut pass_log = Vec::new();
        for pass in 0..a.passes {
            let mut order: Vec<usize> = (0..variants.len()).collect();
            order.shuffle(&mut rng);
            let t = Instant::now();
            for &vi in &order {
                let (li, m) = variants[vi];
                let l = li.map(|i| &layouts[i]);
                // Ranked order changes only top-k queries.
                let sel = if m == Mode::Ranked { &topk } else { &live };
                for &qi in sel {
                    let r = serve(&w, l, m, &prepared[qi], &qs[qi].ver, cap, false)?;
                    runs[vi][qi].push(r);
                }
            }
            let rec = json!({"principal": p.name, "pass": pass, "secs": t.elapsed().as_secs_f64(), "loadavg_after": loadavg()});
            eprintln!("{rec}");
            pass_log.push(rec);
        }
        // Answers equal raw's in the same loop mode. A deadline stop on one
        // side only is counted, not an error.
        let raw_of = |m: Mode| {
            let m = if m == Mode::Ranked {
                Mode::Ranked
            } else {
                Mode::Canonical
            };
            variants
                .iter()
                .position(|v| *v == (None, m))
                .context("raw variant")
        };
        let mut per_variant = Vec::new();
        for (vi, &(li, m)) in variants.iter().enumerate() {
            let ri = raw_of(m)?;
            let sel = if m == Mode::Ranked { &topk } else { &live };
            let mut deadline_only = 0usize;
            for &qi in sel {
                let (a0, b0) = (&runs[ri][qi][0], &runs[vi][qi][0]);
                if (a0.matched, a0.verified_docs, a0.stopped)
                    != (b0.matched, b0.verified_docs, b0.stopped)
                {
                    if a0.stopped == Some("deadline") || b0.stopped == Some("deadline") {
                        deadline_only += 1;
                    } else {
                        bail!(
                            "{:?} {}: query {} answered differently from raw",
                            li.map(|i| layouts[i].codec.name()),
                            m.name(),
                            qs[qi].id
                        );
                    }
                }
            }
            let name = li.map_or("raw".to_string(), |i| layouts[i].codec.name());
            let mut v = json!({
                "name": name,
                "mode": m.name(),
                "deadline_only_differences": deadline_only,
            });
            if m == Mode::Ranked {
                v["topk"] = summarize(&runs[vi], &topk);
            } else {
                v["topk"] = summarize(&runs[vi], &topk);
                v["exhaustive"] = summarize(&runs[vi], &exh);
            }
            per_variant.push(v);
        }
        let mut vsizes: Vec<f64> = live
            .iter()
            .map(|&qi| prepared[qi].order.len() as f64)
            .collect();
        timing.push(json!({
            "principal": p.name,
            "refs": p.refs.len(),
            "queries": qs.len(),
            "nonempty": live.len(),
            "topk": topk.len(),
            "exhaustive": exh.len(),
            "full_scans": live.iter().filter(|&&qi| qs[qi].cands.is_none()).count(),
            "v_docs": dist(&mut vsizes),
            "variants": per_variant,
            "pass_log": pass_log,
        }));
    }

    let partial = json!({
        "layouts": report_layouts,
        "single_file_reads": single_reads,
        "timing": timing,
    });
    std::fs::write(
        a.out.with_extension("timing.json"),
        serde_json::to_vec_pretty(&partial)?,
    )?;

    // Determinism: each layout built over every ref (hidden present) and
    // over the reader's refs only (hidden absent, dictionaries trained on
    // what the reader sees). For every read set, the decoded stream, and
    // the compressed frames read (which set the decode work on the clock),
    // must be the same.
    let mut determinism = Vec::new();
    for p in &checks {
        let mut sets: Vec<(String, Prepared, &Verifier)> = qs
            .iter()
            .map(|q| {
                Ok((
                    q.id.clone(),
                    prepare(&w, p, q.cands.as_deref(), q.k)?,
                    &q.ver,
                ))
            })
            .collect::<Result<_>>()?;
        sets.push((
            "all-visible".into(),
            prepare(&w, p, None, None)?,
            &nomatch_ver,
        ));
        sets.retain(|x| !x.1.order.is_empty());
        let mut per = Vec::new();
        for present in &layouts {
            let absent = build(&w, present.codec, &p.present, &defaults, &pool)?;
            round_trip(&w, &absent)?;
            let (mut dec_differ, mut frames_differ) = (0usize, 0usize);
            let mut answer_diffs: Vec<Value> = Vec::new();
            let mut ratios: Vec<f64> = Vec::new();
            let mut full = Value::Null;
            for (id, pq, ver) in &sets {
                let a1 = serve(&w, Some(present), Mode::Canonical, pq, ver, cap, true)?;
                let a2 = serve(&w, Some(&absent), Mode::Canonical, pq, ver, cap, true)?;
                if (a1.matched, a1.verified_docs, a1.stopped)
                    != (a2.matched, a2.verified_docs, a2.stopped)
                {
                    let r = |x: &Run| json!([x.matched, x.verified_docs, x.stopped, x.elapsed_ms]);
                    eprintln!(
                        "determinism {} {} {id}: answers differ: present {} absent {}",
                        p.name,
                        present.codec.name(),
                        r(&a1),
                        r(&a2)
                    );
                    answer_diffs.push(json!({"id": id, "present": r(&a1), "absent": r(&a2)}));
                    continue;
                }
                if a1.dhash != a2.dhash || a1.decoded != a2.decoded {
                    dec_differ += 1;
                }
                if a1.chash != a2.chash || a1.cread != a2.cread {
                    frames_differ += 1;
                }
                if a2.cread > 0 {
                    ratios.push(a1.cread as f64 / a2.cread as f64);
                }
                if id == "all-visible" {
                    let reps = 3;
                    let tp = time_reps(reps, || {
                        serve(&w, Some(present), Mode::Canonical, pq, ver, cap, false).map(|_| ())
                    })?;
                    let ta = time_reps(reps, || {
                        serve(&w, Some(&absent), Mode::Canonical, pq, ver, cap, false).map(|_| ())
                    })?;
                    full = json!({
                        "docs": pq.order.len(),
                        "decoded": a1.decoded,
                        "present_compressed": a1.cread,
                        "absent_compressed": a2.cread,
                        "present_ms": tp,
                        "absent_ms": ta,
                    });
                }
            }
            eprintln!(
                "determinism {} {}: decoded {dec_differ}, frames {frames_differ} of {} differ",
                p.name,
                present.codec.name(),
                sets.len()
            );
            per.push(json!({
                "layout": present.codec.name(),
                "read_sets": sets.len(),
                "decoded_differ": dec_differ,
                "frames_differ": frames_differ,
                "answer_differences": answer_diffs,
                "present_over_absent_compressed": dist(&mut ratios),
                "all_visible": full,
                "absent_dicts_trained": absent.dicts.iter().filter(|d| !d.is_empty()).count(),
            }));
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
        "refs": w.ref_repo.len(),
        "repos": w.repos,
        "default_refs_found": defaults.iter().filter(|d| d.is_some()).count(),
        "default_ref_in_class0": defaults.iter().flatten().filter(|&&r| w.ref_class[r as usize] == 0).count(),
        "classes": a.classes,
        "repo_reader": repo_split.map(|(m, c)| json!({"mask": m, "crossing_docs": c})),
        "cache_bound_bytes": cap,
        "passes": a.passes,
        "threads": threads,
        "layouts": report_layouts,
        "single_file_reads": single_reads,
        "timing": timing,
        "determinism": determinism,
    });
    std::fs::write(&a.out, serde_json::to_vec_pretty(&report)?)?;
    Ok(())
}

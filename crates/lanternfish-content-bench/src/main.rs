//! Measurement tool: how should an index store the contents of the files it
//! indexes?
//!
//! ```text
//! cargo build --release -p lanternfish-content-bench
//! content-bench --index <segment dir> --manifest <manifest.json> \
//!     --work <scratch dir> --out report.json [--queries <dev.jsonl>]
//! ```
//!
//! It opens an existing index segment (the directory holding
//! `lanternfish.idx` and `content.bin`), writes the same documents in each
//! candidate format under `--work`, checks that every document of every
//! format decodes to the bytes of `content.bin`, and then times how long
//! each format takes to produce the documents real queries verify.
//!
//! Formats: the raw `content.bin` (baseline); one LZ4 block per document;
//! one zstd frame per document (several levels, and with a dictionary
//! trained per repository); zstd blocks of documents grouped by path (or by
//! document id) within a repository, so a read decompresses its block;
//! bounded delta chains (each version of a path compressed with the
//! previous version as a zstd raw-content dictionary); and the git mirrors
//! read through the indexer's own `git cat-file --batch` reader.
//!
//! Read sets come from the engine: each query is planned and its gram
//! filter evaluated as `Index::search` does. An exhaustive query reads all
//! its candidates in the engine's 4096-document batches; a top-k query
//! reads the prefix the real search verified (its `verified_docs`), in the
//! engine's growing batches. A read is either "touch" (produce the bytes
//! and sum them) or "verify" (produce the bytes and run the engine's
//! verifier over them), single-threaded and on a parallel pool.
//!
//! `content-bench served` (module [`served`]) times block layouts in the
//! server's own verify loop instead, and checks that a reader's block reads
//! do not depend on content it cannot see.
//! `content-bench served-doc` (module [`perdoc`]) does the same for one
//! compressed frame per document.
//!
//! Nothing here is used by the engine; it only reads the index and the
//! mirrors.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Parser;
use lanternfish_core::{BlobReader, GitRepo, Manifest, Query, SearchOpts};
use lanternfish_index::reader::Index;
use lanternfish_index::search::Verifier;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rayon::prelude::*;
use serde_json::{Value, json};
use zstd::zstd_safe::{self, CCtx, CDict, DCtx, DDict};

mod perdoc;
mod served;

/// The engine's exhaustive verification batch.
const EXHAUSTIVE_CHUNK: usize = 4096;
/// The engine's first top-k batch; batches double up to [`EXHAUSTIVE_CHUNK`].
const TOPK_FIRST: usize = 64;
/// A per-query block cache is dropped when it holds more than this.
const CACHE_CAP: usize = 256 << 20;

#[derive(Debug, Parser)]
#[command(name = "content-bench", about = "Measure content storage formats")]
struct Args {
    /// Index segment directory (holds `lanternfish.idx` and `content.bin`).
    #[arg(long)]
    index: PathBuf,
    /// The manifest the index was built from (for the mirrors).
    #[arg(long)]
    manifest: PathBuf,
    /// Scratch directory for the written formats (created; files replaced).
    #[arg(long)]
    work: PathBuf,
    /// Report (JSON).
    #[arg(long)]
    out: PathBuf,
    /// Query files (JSONL) to sample from; their filters are dropped.
    #[arg(long)]
    queries: Vec<PathBuf>,
    /// Queries sampled per class from `--queries`.
    #[arg(long, default_value_t = 12)]
    per_class: usize,
    /// At most this many sampled queries with no usable gram (full scans).
    #[arg(long, default_value_t = 4)]
    max_full_scans: usize,
    /// Queries generated from identifiers in the indexed content.
    #[arg(long, default_value_t = 150)]
    generated: usize,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Timed passes over every format and query.
    #[arg(long, default_value_t = 5)]
    passes: usize,
    /// Timed passes for the git format (slower).
    #[arg(long, default_value_t = 3)]
    git_passes: usize,
    /// Builds of each format (timed).
    #[arg(long, default_value_t = 3)]
    build_reps: usize,
    /// Threads of the parallel pool [default: all cores].
    #[arg(long)]
    threads: Option<usize>,
    /// Only formats whose name contains one of these (default: all).
    #[arg(long)]
    only: Vec<String>,
    /// Write every zstd frame with its content checksum (checked on every
    /// decode).
    #[arg(long)]
    checksum: bool,
    /// Exhaustive reads visit candidates in doc-id order, as the engine's
    /// non-streaming exhaustive search does, instead of storage order.
    #[arg(long)]
    no_reorder: bool,
}

// ---------------------------------------------------------------------------
// Documents and their placement.

/// What the formats need to know about the documents.
struct Docs<'a> {
    idx: &'a Index,
    n: u32,
    /// Primary (repo, path rank) of each doc: the smallest of its
    /// occurrences.
    key: Vec<(u32, u32)>,
    raw_bytes: u64,
}

impl<'a> Docs<'a> {
    fn new(idx: &'a Index) -> Result<Self> {
        let n = idx.n_docs();
        let mut ex = idx.expander()?;
        let mut occ = Vec::new();
        let mut key = Vec::with_capacity(n as usize);
        let mut raw_bytes = 0u64;
        for d in 0..n {
            occ.clear();
            ex.occurrences(d, &mut occ)?;
            let mut best = (u32::MAX, u32::MAX);
            for &(rf, path) in &occ {
                let repo = idx.meta().refs[rf as usize].repo;
                best = best.min((repo, path));
            }
            ensure!(best.0 != u32::MAX, "doc {d} has no occurrence");
            key.push(best);
            raw_bytes += idx.content_len(d)?;
        }
        Ok(Docs {
            idx,
            n,
            key,
            raw_bytes,
        })
    }

    fn content(&self, d: u32) -> Result<&'a [u8]> {
        self.idx.content(d)
    }

    /// Bytes per primary repo, by repo id, of `bytes(doc)`.
    fn per_repo(&self, bytes: impl Fn(u32) -> u64) -> Value {
        let repos = &self.idx.meta().repos;
        let mut v = vec![0u64; repos.len()];
        for d in 0..self.n {
            v[self.key[d as usize].0 as usize] += bytes(d);
        }
        Value::Object(
            repos
                .iter()
                .cloned()
                .zip(v.into_iter().map(Value::from))
                .collect(),
        )
    }

    /// Docs grouped by repo, ordered by (path, doc) or by doc.
    fn ordered(&self, by_path: bool) -> Vec<u32> {
        let mut v: Vec<u32> = (0..self.n).collect();
        if by_path {
            v.sort_by_key(|&d| (self.key[d as usize], d));
        } else {
            v.sort_by_key(|&d| (self.key[d as usize].0, d));
        }
        v
    }
}

// ---------------------------------------------------------------------------
// Formats.

#[derive(Clone, Copy, Debug)]
struct Loc {
    off: u64,
    clen: u32,
    rlen: u32,
}

/// Per-query state of a format (decoded blocks or chains).
#[derive(Default)]
struct Cache {
    blocks: HashMap<u32, Arc<Vec<u8>>>,
    chains: HashMap<u32, Arc<Vec<Vec<u8>>>>,
    held: usize,
    decoded: u64,
}

impl Cache {
    fn trim(&mut self) {
        if self.held > CACHE_CAP {
            self.blocks.clear();
            self.chains.clear();
            self.held = 0;
        }
    }
}

type Sink<'s> = dyn Fn(u32, &[u8]) + Sync + 's;

trait Store: Send + Sync {
    fn name(&self) -> String;
    /// Produce the bytes of `docs` and pass each to `f` (on the current
    /// rayon pool).
    fn read_batch(&self, docs: &[u32], cache: &mut Cache, f: &Sink<'_>) -> Result<()>;
    /// Locality key: an exhaustive read visits its docs in this order.
    fn locality(&self, d: u32) -> u64 {
        u64::from(d)
    }
    fn reorders(&self) -> bool {
        false
    }
}

struct Raw<'a> {
    docs: &'a Docs<'a>,
}

impl Store for Raw<'_> {
    fn name(&self) -> String {
        "raw".into()
    }
    fn read_batch(&self, docs: &[u32], _: &mut Cache, f: &Sink<'_>) -> Result<()> {
        docs.par_iter().try_for_each(|&d| {
            f(d, self.docs.content(d)?);
            Ok(())
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Codec {
    Lz4,
    Zstd(i32),
    ZstdDict(i32),
}

struct PerDoc {
    codec: Codec,
    data: Vec<u8>,
    loc: Vec<Loc>,
    /// Per repo, for [`Codec::ZstdDict`].
    ddicts: Vec<DDict<'static>>,
    doc_repo: Vec<u32>,
}

impl Store for PerDoc {
    fn name(&self) -> String {
        match self.codec {
            Codec::Lz4 => "lz4".into(),
            Codec::Zstd(l) => format!("zstd{l}"),
            Codec::ZstdDict(l) => format!("zstd{l}-dict"),
        }
    }
    fn read_batch(&self, docs: &[u32], _: &mut Cache, f: &Sink<'_>) -> Result<()> {
        docs.par_iter().try_for_each_init(
            || (DCtx::create(), Vec::new()),
            |(dctx, buf), &d| {
                let l = self.loc[d as usize];
                let src = &self.data[l.off as usize..l.off as usize + l.clen as usize];
                decode(self.codec, dctx, buf, src, l.rlen as usize, || {
                    &self.ddicts[self.doc_repo[d as usize] as usize]
                })?;
                f(d, buf);
                Ok(())
            },
        )
    }
}

fn decode<'d>(
    codec: Codec,
    dctx: &mut DCtx<'_>,
    buf: &mut Vec<u8>,
    src: &[u8],
    rlen: usize,
    ddict: impl FnOnce() -> &'d DDict<'static>,
) -> Result<()> {
    buf.clear();
    match codec {
        Codec::Lz4 => {
            buf.resize(rlen, 0);
            let n = lz4_flex::block::decompress_into(src, buf).map_err(|e| anyhow!("lz4: {e}"))?;
            ensure!(n == rlen, "lz4: short output");
        }
        Codec::Zstd(_) => {
            buf.reserve(rlen);
            let n = dctx.decompress(buf, src).map_err(zerr)?;
            ensure!(n == rlen, "zstd: short output");
        }
        Codec::ZstdDict(_) => {
            buf.reserve(rlen);
            let n = dctx
                .decompress_using_ddict(buf, src, ddict())
                .map_err(zerr)?;
            ensure!(n == rlen, "zstd: short output");
        }
    }
    Ok(())
}

fn zerr(code: usize) -> anyhow::Error {
    anyhow!("zstd: {}", zstd_safe::get_error_name(code))
}

struct Blocks {
    name: String,
    data: Vec<u8>,
    blocks: Vec<Loc>,
    /// Per doc: (block, offset in the block, length).
    doc: Vec<(u32, u32, u32)>,
}

impl Store for Blocks {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn read_batch(&self, docs: &[u32], cache: &mut Cache, f: &Sink<'_>) -> Result<()> {
        let mut need: Vec<u32> = docs
            .iter()
            .map(|&d| self.doc[d as usize].0)
            .filter(|b| !cache.blocks.contains_key(b))
            .collect();
        need.sort_unstable();
        need.dedup();
        let got: Vec<Result<(u32, Vec<u8>)>> = need
            .par_iter()
            .map_init(DCtx::create, |dctx, &b| {
                let l = self.blocks[b as usize];
                let src = &self.data[l.off as usize..l.off as usize + l.clen as usize];
                let mut buf = Vec::with_capacity(l.rlen as usize);
                let n = dctx.decompress(&mut buf, src).map_err(zerr)?;
                ensure!(n == l.rlen as usize, "zstd: short block");
                Ok((b, buf))
            })
            .collect();
        for g in got {
            let (b, buf) = g?;
            cache.held += buf.len();
            cache.decoded += buf.len() as u64;
            cache.blocks.insert(b, Arc::new(buf));
        }
        let blocks = &cache.blocks;
        docs.par_iter().for_each(|&d| {
            let (b, o, l) = self.doc[d as usize];
            let blk = &blocks[&b];
            f(d, &blk[o as usize..(o + l) as usize]);
        });
        Ok(())
    }
    fn locality(&self, d: u32) -> u64 {
        (u64::from(self.doc[d as usize].0) << 32) | u64::from(d)
    }
    fn reorders(&self) -> bool {
        true
    }
}

struct Delta {
    name: String,
    data: Vec<u8>,
    loc: Vec<Loc>,
    chains: Vec<Vec<u32>>,
    /// Per doc: (chain, position).
    pos: Vec<(u32, u32)>,
}

impl Delta {
    fn decode_chain(&self, dctx: &mut DCtx<'_>, c: u32, upto: u32) -> Result<Vec<Vec<u8>>> {
        let chain = &self.chains[c as usize];
        let mut out: Vec<Vec<u8>> = Vec::with_capacity(upto as usize + 1);
        for (i, &d) in chain.iter().enumerate().take(upto as usize + 1) {
            let l = self.loc[d as usize];
            let src = &self.data[l.off as usize..l.off as usize + l.clen as usize];
            let mut buf = Vec::with_capacity(l.rlen as usize);
            let n = if i == 0 {
                dctx.decompress(&mut buf, src).map_err(zerr)?
            } else {
                dctx.decompress_using_dict(&mut buf, src, &out[i - 1])
                    .map_err(zerr)?
            };
            ensure!(n == l.rlen as usize, "zstd: short delta");
            out.push(buf);
        }
        Ok(out)
    }
}

impl Store for Delta {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn read_batch(&self, docs: &[u32], cache: &mut Cache, f: &Sink<'_>) -> Result<()> {
        let mut need: BTreeMap<u32, u32> = BTreeMap::new();
        for &d in docs {
            let (c, p) = self.pos[d as usize];
            let have = cache.chains.get(&c).map(|v| v.len() as u32);
            if have.is_none_or(|h| h <= p) {
                let e = need.entry(c).or_insert(p);
                *e = (*e).max(p);
            }
        }
        let need: Vec<(u32, u32)> = need.into_iter().collect();
        let got: Vec<Result<(u32, Vec<Vec<u8>>)>> = need
            .par_iter()
            .map_init(DCtx::create, |dctx, &(c, p)| {
                Ok((c, self.decode_chain(dctx, c, p)?))
            })
            .collect();
        for g in got {
            let (c, v) = g?;
            let n: usize = v.iter().map(Vec::len).sum();
            cache.held += n;
            cache.decoded += n as u64;
            cache.chains.insert(c, Arc::new(v));
        }
        let chains = &cache.chains;
        docs.par_iter().for_each(|&d| {
            let (c, p) = self.pos[d as usize];
            f(d, &chains[&c][p as usize]);
        });
        Ok(())
    }
    fn locality(&self, d: u32) -> u64 {
        (u64::from(self.pos[d as usize].0) << 32) | u64::from(d)
    }
    fn reorders(&self) -> bool {
        true
    }
}

struct Git {
    /// Per repo, one reader per pool thread.
    readers: Vec<Vec<Mutex<BlobReader>>>,
    doc_repo: Vec<u32>,
    oids: Vec<String>,
}

impl Store for Git {
    fn name(&self) -> String {
        "git".into()
    }
    fn read_batch(&self, docs: &[u32], _: &mut Cache, f: &Sink<'_>) -> Result<()> {
        docs.par_iter().try_for_each(|&d| {
            let t = rayon::current_thread_index().unwrap_or(0);
            let rs = &self.readers[self.doc_repo[d as usize] as usize];
            let mut r = rs[t % rs.len()]
                .lock()
                .map_err(|_| anyhow!("reader poisoned"))?;
            let bytes = r
                .read(&self.oids[d as usize])?
                .with_context(|| format!("blob of doc {d} missing from its mirror"))?;
            drop(r);
            f(d, &bytes);
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Building the formats.

#[derive(Default)]
struct Built {
    data_bytes: u64,
    table_bytes: u64,
    builds: Vec<Duration>,
    extra: serde_json::Map<String, Value>,
}

/// Read a written format back into memory and delete its file: the
/// measurements run on a warm copy (as a warm page cache would serve it),
/// and the scratch disk holds one format at a time.
fn load(path: &Path) -> Result<Vec<u8>> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    std::fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
    Ok(data)
}

/// Write `parts` in order to `path`, returning their locations.
fn write_parts(path: &Path, parts: &[(Vec<u8>, u32)]) -> Result<Vec<Loc>> {
    let mut w = BufWriter::with_capacity(1 << 20, File::create(path)?);
    let mut off = 0u64;
    let mut locs = Vec::with_capacity(parts.len());
    for (c, rlen) in parts {
        w.write_all(c)?;
        locs.push(Loc {
            off,
            clen: u32::try_from(c.len())?,
            rlen: *rlen,
        });
        off += c.len() as u64;
    }
    w.flush()?;
    Ok(locs)
}

fn zstd_compress(cctx: &mut CCtx<'_>, src: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(zstd_safe::compress_bound(src.len()));
    cctx.compress2(&mut out, src).map_err(zerr)?;
    Ok(out)
}

/// `--checksum`: zstd frames carry their content checksum.
static CHECKSUM: AtomicBool = AtomicBool::new(false);
/// `--no-reorder`: exhaustive reads stay in doc-id order.
static NO_REORDER: AtomicBool = AtomicBool::new(false);

fn zstd_cctx(level: i32) -> Result<CCtx<'static>> {
    let mut c = CCtx::create();
    c.set_parameter(zstd_safe::CParameter::CompressionLevel(level))
        .map_err(zerr)?;
    c.set_parameter(zstd_safe::CParameter::ChecksumFlag(
        CHECKSUM.load(Ordering::Relaxed),
    ))
    .map_err(zerr)?;
    Ok(c)
}

fn lz4_compress(src: &[u8]) -> Result<Vec<u8>> {
    let mut out = vec![0u8; lz4_flex::block::get_maximum_output_size(src.len())];
    let n = lz4_flex::block::compress_into(src, &mut out).map_err(|e| anyhow!("lz4: {e}"))?;
    out.truncate(n);
    Ok(out)
}

/// Train one dictionary per repo on a sample of its docs.
fn train_dicts(docs: &Docs<'_>, n_repos: usize, seed: u64) -> Result<Vec<Vec<u8>>> {
    const DICT: usize = 112 << 10;
    const SAMPLE: usize = 100 * DICT;
    let mut by_repo: Vec<Vec<u32>> = vec![Vec::new(); n_repos];
    for d in 0..docs.n {
        by_repo[docs.key[d as usize].0 as usize].push(d);
    }
    by_repo
        .into_par_iter()
        .enumerate()
        .map(|(r, mut ds)| {
            let mut rng = ChaCha8Rng::seed_from_u64(seed ^ r as u64);
            ds.shuffle(&mut rng);
            let mut samples: Vec<&[u8]> = Vec::new();
            let mut total = 0usize;
            for d in ds {
                let c = docs.content(d)?;
                let c = &c[..c.len().min(128 << 10)];
                if c.is_empty() {
                    continue;
                }
                samples.push(c);
                total += c.len();
                if total >= SAMPLE {
                    break;
                }
            }
            if samples.len() < 8 {
                return Ok(Vec::new());
            }
            Ok(zstd::dict::from_samples(&samples, DICT).unwrap_or_default())
        })
        .collect()
}

fn build_per_doc(
    docs: &Docs<'_>,
    codec: Codec,
    path: &Path,
    n_repos: usize,
    seed: u64,
) -> Result<(PerDoc, Built)> {
    let started = Instant::now();
    let dicts = match codec {
        Codec::ZstdDict(_) => train_dicts(docs, n_repos, seed)?,
        _ => Vec::new(),
    };
    let level = match codec {
        Codec::Lz4 => 0,
        Codec::Zstd(l) | Codec::ZstdDict(l) => l,
    };
    let cdicts: Vec<CDict<'static>> = dicts.iter().map(|d| CDict::create(d, level)).collect();
    let doc_repo: Vec<u32> = docs.key.iter().map(|k| k.0).collect();
    let parts: Vec<Result<(Vec<u8>, u32)>> = (0..docs.n)
        .into_par_iter()
        .map_init(
            || zstd_cctx(level),
            |cctx, d| {
                let c = docs.content(d)?;
                let rlen = u32::try_from(c.len())?;
                let cctx = cctx.as_mut().map_err(|e| anyhow!("{e}"))?;
                let out = match codec {
                    Codec::Lz4 => lz4_compress(c)?,
                    Codec::Zstd(_) => zstd_compress(cctx, c)?,
                    Codec::ZstdDict(_) => {
                        let mut out = Vec::with_capacity(zstd_safe::compress_bound(c.len()));
                        cctx.compress_using_cdict(
                            &mut out,
                            c,
                            &cdicts[doc_repo[d as usize] as usize],
                        )
                        .map_err(zerr)?;
                        out
                    }
                };
                Ok((out, rlen))
            },
        )
        .collect();
    let parts: Vec<(Vec<u8>, u32)> = parts.into_iter().collect::<Result<_>>()?;
    let mut loc = write_parts(path, &parts)?;
    drop(parts);
    // Dictionaries are appended after the documents.
    let mut dict_bytes = 0u64;
    {
        let mut f = std::fs::OpenOptions::new().append(true).open(path)?;
        for d in &dicts {
            f.write_all(d)?;
            dict_bytes += d.len() as u64;
        }
    }
    let elapsed = started.elapsed();
    let data = load(path)?;
    let docs_bytes: u64 = loc.iter().map(|l| u64::from(l.clen)).sum();
    // An empty dictionary (too few samples) cannot be created; such a repo
    // has none (zstd treats an empty dictionary as none).
    let ddicts: Vec<DDict<'static>> = dicts.iter().map(|d| DDict::create(d)).collect();
    if matches!(codec, Codec::ZstdDict(_)) {
        ensure!(ddicts.len() == n_repos, "one dictionary per repo");
    }
    loc.shrink_to_fit();
    let mut b = Built {
        data_bytes: docs_bytes + dict_bytes,
        // off u64 + clen u32 + rlen u32 per doc.
        table_bytes: 16 * u64::from(docs.n),
        builds: vec![elapsed],
        ..Default::default()
    };
    b.extra.insert(
        "per_repo_doc_bytes".into(),
        docs.per_repo(|d| u64::from(loc[d as usize].clen)),
    );
    if !dicts.is_empty() {
        b.extra.insert("dict_bytes".into(), json!(dict_bytes));
    }
    Ok((
        PerDoc {
            codec,
            data,
            loc,
            ddicts,
            doc_repo,
        },
        b,
    ))
}

fn build_blocks(
    docs: &Docs<'_>,
    by_path: bool,
    block: usize,
    level: i32,
    path: &Path,
) -> Result<(Blocks, Built)> {
    let started = Instant::now();
    let order = docs.ordered(by_path);
    // Fill blocks in order; a block never spans two repos.
    let mut groups: Vec<Vec<u32>> = Vec::new();
    let mut cur: Vec<u32> = Vec::new();
    let mut cur_len = 0usize;
    let mut cur_repo = u32::MAX;
    for &d in &order {
        let repo = docs.key[d as usize].0;
        if !cur.is_empty() && (repo != cur_repo || cur_len >= block) {
            groups.push(std::mem::take(&mut cur));
            cur_len = 0;
        }
        cur_repo = repo;
        cur_len += docs.idx.content_len(d)? as usize;
        cur.push(d);
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    let mut doc = vec![(0u32, 0u32, 0u32); docs.n as usize];
    for (b, g) in groups.iter().enumerate() {
        let mut off = 0u32;
        for &d in g {
            let l = u32::try_from(docs.idx.content_len(d)?)?;
            doc[d as usize] = (u32::try_from(b)?, off, l);
            off = off.checked_add(l).context("block over 4 GiB")?;
        }
    }
    let parts: Vec<Result<(Vec<u8>, u32)>> = groups
        .par_iter()
        .map_init(
            || zstd_cctx(level),
            |cctx, g| {
                let cctx = cctx.as_mut().map_err(|e| anyhow!("{e}"))?;
                let mut raw = Vec::new();
                for &d in g {
                    raw.extend_from_slice(docs.content(d)?);
                }
                Ok((zstd_compress(cctx, &raw)?, u32::try_from(raw.len())?))
            },
        )
        .collect();
    let parts: Vec<(Vec<u8>, u32)> = parts.into_iter().collect::<Result<_>>()?;
    let blocks = write_parts(path, &parts)?;
    drop(parts);
    let elapsed = started.elapsed();
    let data = load(path)?;
    let data_bytes: u64 = blocks.iter().map(|l| u64::from(l.clen)).sum();
    let name = format!(
        "blk-{}-{}k-z{level}",
        if by_path { "path" } else { "doc" },
        block >> 10
    );
    let mut b = Built {
        data_bytes,
        // Per block off u64 + clen u32 + rlen u32; per doc block u32 + off u32
        // + len u32.
        table_bytes: 16 * blocks.len() as u64 + 12 * u64::from(docs.n),
        builds: vec![elapsed],
        ..Default::default()
    };
    b.extra.insert("blocks".into(), json!(blocks.len()));
    // A block's bytes are charged to its docs in proportion to their length.
    b.extra.insert(
        "per_repo_doc_bytes".into(),
        docs.per_repo(|d| {
            let (blk, _, len) = doc[d as usize];
            let l = blocks[blk as usize];
            if l.rlen == 0 {
                0
            } else {
                u64::from(l.clen) * u64::from(len) / u64::from(l.rlen)
            }
        }),
    );
    Ok((
        Blocks {
            name,
            data,
            blocks,
            doc,
        },
        b,
    ))
}

/// Per chain: (doc, compressed bytes, raw length) in chain order.
type ChainParts = Vec<(u32, Vec<u8>, u32)>;

fn build_delta(docs: &Docs<'_>, depth: usize, level: i32, path: &Path) -> Result<(Delta, Built)> {
    let started = Instant::now();
    let order = docs.ordered(true);
    // Chains: consecutive versions of one (repo, path), at most `depth`
    // long; the first is compressed alone, each later one against the
    // version before it.
    let mut chains: Vec<Vec<u32>> = Vec::new();
    for &d in &order {
        let k = docs.key[d as usize];
        match chains.last_mut() {
            Some(c) if c.len() < depth && docs.key[c[0] as usize] == k => c.push(d),
            _ => chains.push(vec![d]),
        }
    }
    let mut pos = vec![(0u32, 0u32); docs.n as usize];
    for (c, ch) in chains.iter().enumerate() {
        for (p, &d) in ch.iter().enumerate() {
            pos[d as usize] = (u32::try_from(c)?, u32::try_from(p)?);
        }
    }
    let per_chain: Vec<Result<ChainParts>> = chains
        .par_iter()
        .map_init(
            || zstd_cctx(level),
            |cctx, ch| {
                let cctx = cctx.as_mut().map_err(|e| anyhow!("{e}"))?;
                let mut out = Vec::with_capacity(ch.len());
                let mut prev: &[u8] = &[];
                for (i, &d) in ch.iter().enumerate() {
                    let c = docs.content(d)?;
                    let z = if i == 0 {
                        zstd_compress(cctx, c)?
                    } else {
                        let mut o = Vec::with_capacity(zstd_safe::compress_bound(c.len()));
                        cctx.compress_using_dict(&mut o, c, prev, level)
                            .map_err(zerr)?;
                        o
                    };
                    out.push((d, z, u32::try_from(c.len())?));
                    prev = c;
                }
                Ok(out)
            },
        )
        .collect();
    let mut parts: Vec<(Vec<u8>, u32)> = Vec::with_capacity(docs.n as usize);
    let mut part_doc: Vec<u32> = Vec::with_capacity(docs.n as usize);
    for c in per_chain {
        for (d, z, rlen) in c? {
            parts.push((z, rlen));
            part_doc.push(d);
        }
    }
    let written = write_parts(path, &parts)?;
    drop(parts);
    let mut loc = vec![
        Loc {
            off: 0,
            clen: 0,
            rlen: 0
        };
        docs.n as usize
    ];
    for (l, &d) in written.iter().zip(&part_doc) {
        loc[d as usize] = *l;
    }
    let elapsed = started.elapsed();
    let data = load(path)?;
    let data_bytes: u64 = loc.iter().map(|l| u64::from(l.clen)).sum();
    let mut b = Built {
        data_bytes,
        // Per doc off u64 + clen u32 + rlen u32 + chain u32 + pos u32.
        table_bytes: 24 * u64::from(docs.n),
        builds: vec![elapsed],
        ..Default::default()
    };
    b.extra.insert("chains".into(), json!(chains.len()));
    b.extra.insert(
        "per_repo_doc_bytes".into(),
        docs.per_repo(|d| u64::from(loc[d as usize].clen)),
    );
    Ok((
        Delta {
            name: format!("delta-d{depth}-z{level}"),
            data,
            loc,
            chains,
            pos,
        },
        b,
    ))
}

fn hex_oid(key: &str) -> Result<String> {
    let (_, hex) = key
        .split_once(':')
        .with_context(|| format!("blob key {key:?}"))?;
    Ok(hex.to_owned())
}

fn build_git(docs: &Docs<'_>, manifest: &Manifest, threads: usize) -> Result<(Git, Built)> {
    let started = Instant::now();
    let meta = docs.idx.meta();
    let mut readers = Vec::new();
    let mut pack = serde_json::Map::new();
    let oids: Vec<String> = meta
        .blobs
        .iter()
        .map(|k| hex_oid(k))
        .collect::<Result<_>>()?;
    let doc_repo: Vec<u32> = docs.key.iter().map(|k| k.0).collect();
    let mut pack_total = 0u64;
    for (r, repo_id) in meta.repos.iter().enumerate() {
        let entry = manifest
            .repos
            .iter()
            .find(|e| &e.repo_id == repo_id)
            .with_context(|| format!("repo {repo_id} not in the manifest"))?;
        let repo = GitRepo::open(&entry.mirror_path)?;
        let mut rs = Vec::new();
        for _ in 0..threads {
            rs.push(Mutex::new(repo.blob_reader()?));
        }
        readers.push(rs);
        let mine: Vec<&str> = (0..docs.n as usize)
            .filter(|&d| doc_repo[d] as usize == r)
            .map(|d| oids[d].as_str())
            .collect();
        let disk = disk_sizes(&entry.mirror_path, &mine)?;
        pack_total += disk;
        pack.insert(
            repo_id.clone(),
            json!({"docs": mine.len(), "pack_bytes": disk}),
        );
    }
    let mut b = Built {
        data_bytes: pack_total,
        table_bytes: 0,
        builds: vec![started.elapsed()],
        ..Default::default()
    };
    b.extra.insert("per_repo".into(), Value::Object(pack));
    b.extra.insert(
        "note".into(),
        json!("data_bytes: the pack bytes (objectsize:disk) of the indexed blobs; build: opening the readers"),
    );
    Ok((
        Git {
            readers,
            doc_repo,
            oids,
        },
        b,
    ))
}

/// Sum of `%(objectsize:disk)` of `oids` in the mirror at `git_dir`.
fn disk_sizes(git_dir: &Path, oids: &[&str]) -> Result<u64> {
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["cat-file", "--batch-check=%(objectsize:disk)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("spawning git cat-file")?;
    let mut stdin = child.stdin.take().context("stdin")?;
    let input: String = oids.iter().map(|o| format!("{o}\n")).collect();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let out = BufReader::new(child.stdout.take().context("stdout")?);
    let mut total = 0u64;
    let mut lines = 0usize;
    for line in out.lines() {
        let line = line?;
        total += line
            .trim()
            .parse::<u64>()
            .with_context(|| format!("cat-file said {line:?}"))?;
        lines += 1;
    }
    writer.join().map_err(|_| anyhow!("writer panicked"))??;
    ensure!(child.wait()?.success(), "git cat-file failed");
    ensure!(
        lines == oids.len(),
        "cat-file answered {lines} of {}",
        oids.len()
    );
    Ok(total)
}

/// Every doc of `s` must decode to the bytes of `content.bin`.
fn round_trip(s: &dyn Store, docs: &Docs<'_>, pool: &rayon::ThreadPool) -> Result<Duration> {
    let bad = AtomicU64::new(0);
    let all: Vec<u32> = (0..docs.n).collect();
    let started = Instant::now();
    pool.install(|| -> Result<()> {
        for batch in all.chunks(EXHAUSTIVE_CHUNK) {
            let mut cache = Cache::default();
            s.read_batch(batch, &mut cache, &|d, b| {
                if docs.content(d).map(|c| c != b).unwrap_or(true) {
                    bad.fetch_add(1, Ordering::Relaxed);
                }
            })?;
        }
        Ok(())
    })?;
    let elapsed = started.elapsed();
    let bad = bad.load(Ordering::Relaxed);
    ensure!(bad == 0, "{}: {bad} docs do not round-trip", s.name());
    Ok(elapsed)
}

// ---------------------------------------------------------------------------
// Queries and read sets.

struct ReadSet {
    id: String,
    class: String,
    origin: &'static str,
    topk: bool,
    full_scan: bool,
    verifier: Verifier,
    docs: Vec<u32>,
    batches: Vec<usize>,
    bytes: u64,
    matched_docs: u64,
}

fn load_sampled(
    files: &[PathBuf],
    per_class: usize,
    max_full: usize,
    rng: &mut ChaCha8Rng,
) -> Result<Vec<Query>> {
    let mut by_class: BTreeMap<String, Vec<Query>> = BTreeMap::new();
    for f in files {
        for mut q in lanternfish_core::query::read_queries_jsonl(f)? {
            // Repo filters name repos of another corpus.
            q.filters = Default::default();
            by_class
                .entry(format!("{:?}", q.class))
                .or_default()
                .push(q);
        }
    }
    let mut out = Vec::new();
    for (class, mut qs) in by_class {
        qs.shuffle(rng);
        let n = if class == "C7" {
            per_class.min(max_full)
        } else {
            per_class
        };
        out.extend(qs.into_iter().take(n));
    }
    Ok(out)
}

/// Queries cut from the indexed content: identifiers of random docs.
fn generate(docs: &Docs<'_>, n: usize, rng: &mut ChaCha8Rng) -> Result<Vec<Query>> {
    let ident = regex::bytes::Regex::new(r"[A-Za-z_][A-Za-z0-9_]{5,39}")?;
    let mut out = Vec::new();
    let mut tries = 0;
    while out.len() < n && tries < n * 50 {
        tries += 1;
        let d = rng.random_range(0..docs.n);
        let c = docs.content(d)?;
        let toks: Vec<&[u8]> = ident.find_iter(c).map(|m| m.as_bytes()).collect();
        let Some(tok) = toks.get(rng.random_range(0..toks.len().max(1))) else {
            continue;
        };
        let tok = String::from_utf8_lossy(tok).into_owned();
        let i = out.len();
        // Mix: top-k literal, exhaustive literal, case-insensitive literal,
        // prefix regex.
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

fn topk_batches(total: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut left = total;
    let mut size = TOPK_FIRST;
    while left > 0 {
        let b = size.min(left);
        out.push(b);
        left -= b;
        size = (size * 2).min(EXHAUSTIVE_CHUNK);
    }
    out
}

fn read_set(docs: &Docs<'_>, q: &Query, origin: &'static str) -> Result<ReadSet> {
    q.validate()?;
    let idx = docs.idx;
    let planned = idx.plan_and_eval(&q.hir()?)?;
    let full_scan = planned.cands.is_none();
    let cands: Vec<u32> = planned.cands.unwrap_or_else(|| (0..idx.n_docs()).collect());
    let opts = SearchOpts::default();
    let topk = opts.effective_k(q).is_some();
    let (read, batches) = if topk {
        let r = idx.search(q, &opts)?;
        let v = r
            .stats
            .extra
            .get("verified_docs")
            .and_then(Value::as_u64)
            .context("top-k search without verified_docs")? as usize;
        ensure!(v <= cands.len(), "verified more than the candidates");
        let batches = topk_batches(v);
        // The real search verifies whole batches: unless it ran out of
        // candidates, its count ends on a batch boundary of the schedule.
        ensure!(
            v == cands.len()
                || topk_batches(cands.len())
                    .iter()
                    .scan(0, |a, &b| {
                        *a += b;
                        Some(*a)
                    })
                    .any(|s| s == v),
            "query {}: verified_docs {v} is not a batch boundary",
            q.id
        );
        (cands[..v].to_vec(), batches)
    } else {
        let n = cands.len();
        let mut b = vec![EXHAUSTIVE_CHUNK; n / EXHAUSTIVE_CHUNK];
        if n % EXHAUSTIVE_CHUNK != 0 {
            b.push(n % EXHAUSTIVE_CHUNK);
        }
        (cands, b)
    };
    ensure!(
        batches.iter().sum::<usize>() == read.len(),
        "batches cover the read set"
    );
    let mut bytes = 0u64;
    for &d in &read {
        bytes += idx.content_len(d)?;
    }
    Ok(ReadSet {
        id: q.id.clone(),
        class: format!("{:?}", q.class),
        origin,
        topk,
        full_scan,
        verifier: Verifier::new(q)?,
        docs: read,
        batches,
        bytes,
        matched_docs: 0,
    })
}

// ---------------------------------------------------------------------------
// Timing.

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Mode {
    Touch,
    Verify,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Touch => "touch",
            Mode::Verify => "verify",
        }
    }
}

struct QueryRun {
    elapsed: Duration,
    decoded: u64,
    matched: u64,
}

fn run_query(
    s: &dyn Store,
    rs: &ReadSet,
    mode: Mode,
    pool: &rayon::ThreadPool,
) -> Result<QueryRun> {
    let acc = AtomicU64::new(0);
    let matched = AtomicU64::new(0);
    let sink = |_: u32, b: &[u8]| match mode {
        Mode::Touch => {
            let s = b.iter().fold(0u64, |a, &x| a.wrapping_add(u64::from(x)));
            acc.fetch_add(s, Ordering::Relaxed);
        }
        Mode::Verify => {
            let mut lines = Vec::new();
            rs.verifier.matching_lines(b, &mut lines);
            if !lines.is_empty() {
                matched.fetch_add(1, Ordering::Relaxed);
            }
        }
    };
    pool.install(|| -> Result<QueryRun> {
        let started = Instant::now();
        let mut cache = Cache::default();
        if !rs.topk && s.reorders() && !NO_REORDER.load(Ordering::Relaxed) {
            // Exhaustive answers are sorted after verification, so an
            // exhaustive read may visit its docs in storage order.
            let mut docs = rs.docs.clone();
            docs.sort_unstable_by_key(|&d| s.locality(d));
            for batch in docs.chunks(EXHAUSTIVE_CHUNK) {
                cache.trim();
                s.read_batch(batch, &mut cache, &sink)?;
            }
        } else {
            let mut at = 0;
            for &n in &rs.batches {
                cache.trim();
                s.read_batch(&rs.docs[at..at + n], &mut cache, &sink)?;
                at += n;
            }
        }
        let elapsed = started.elapsed();
        std::hint::black_box(acc.load(Ordering::Relaxed));
        Ok(QueryRun {
            elapsed,
            decoded: cache.decoded,
            matched: matched.load(Ordering::Relaxed),
        })
    })
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let i = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[i]
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    quantile(v, 0.5)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn loadavg() -> String {
    Command::new("sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

fn heavy_lock_held() -> bool {
    std::env::var_os("HOME")
        .map(|h| Path::new(&h).join(".cache/lf-heavy.lock").exists())
        .unwrap_or(false)
}

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("served") {
        let a = served::ServedArgs::parse_from(
            std::env::args()
                .enumerate()
                .filter(|(i, _)| *i != 1)
                .map(|(_, s)| s),
        );
        return served::main(a);
    }
    if std::env::args().nth(1).as_deref() == Some("served-doc") {
        let a = perdoc::DocArgs::parse_from(
            std::env::args()
                .enumerate()
                .filter(|(i, _)| *i != 1)
                .map(|(_, s)| s),
        );
        return perdoc::main(a);
    }
    let a = Args::parse();
    CHECKSUM.store(a.checksum, Ordering::Relaxed);
    NO_REORDER.store(a.no_reorder, Ordering::Relaxed);
    std::fs::create_dir_all(&a.work)?;
    let threads = a.threads.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    });
    let par = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()?;
    let single = rayon::ThreadPoolBuilder::new().num_threads(1).build()?;
    let manifest = Manifest::load(&a.manifest)?;
    let idx = Index::open(&a.index, None).context("opening the index")?;
    let docs = Docs::new(&idx)?;
    // First reads check every doc's sum, outside any timing.
    par.install(|| {
        (0..docs.n)
            .into_par_iter()
            .try_for_each(|d| docs.content(d).map(|_| ()))
    })?;
    let n_repos = idx.meta().repos.len();
    eprintln!(
        "{} docs, {} bytes raw, {n_repos} repos, {threads} threads",
        docs.n, docs.raw_bytes
    );

    let wanted = |name: &str| a.only.is_empty() || a.only.iter().any(|o| name.contains(o.as_str()));
    let mut stores: Vec<(Box<dyn Store + '_>, Built)> = Vec::new();
    let raw_file = a.index.join("content.bin");
    stores.push((
        Box::new(Raw { docs: &docs }),
        Built {
            data_bytes: std::fs::metadata(&raw_file)?.len(),
            table_bytes: 16 * u64::from(docs.n),
            ..Default::default()
        },
    ));
    type Builder<'b> = Box<dyn Fn(&Path) -> Result<(Box<dyn Store + 'b>, Built)> + Sync + 'b>;
    let mut builders: Vec<(String, Builder<'_>)> = Vec::new();
    for codec in [
        Codec::Lz4,
        Codec::Zstd(1),
        Codec::Zstd(3),
        Codec::Zstd(9),
        Codec::ZstdDict(3),
    ] {
        let docs = &docs;
        let seed = a.seed;
        let name = match codec {
            Codec::Lz4 => "lz4".to_owned(),
            Codec::Zstd(l) => format!("zstd{l}"),
            Codec::ZstdDict(l) => format!("zstd{l}-dict"),
        };
        builders.push((
            name,
            Box::new(move |p: &Path| {
                let (s, b) = build_per_doc(docs, codec, p, n_repos, seed)?;
                Ok((Box::new(s) as Box<dyn Store>, b))
            }),
        ));
    }
    for (by_path, block, level) in [
        (true, 64 << 10, 3),
        (true, 256 << 10, 3),
        (true, 1 << 20, 3),
        (true, 1 << 20, 9),
        (false, 64 << 10, 3),
        (false, 1 << 20, 3),
    ] {
        let docs = &docs;
        let name = format!(
            "blk-{}-{}k-z{level}",
            if by_path { "path" } else { "doc" },
            block >> 10
        );
        builders.push((
            name,
            Box::new(move |p: &Path| {
                let (s, b) = build_blocks(docs, by_path, block, level, p)?;
                Ok((Box::new(s) as Box<dyn Store>, b))
            }),
        ));
    }
    for depth in [4usize, 16] {
        let docs = &docs;
        builders.push((
            format!("delta-d{depth}-z3"),
            Box::new(move |p: &Path| {
                let (s, b) = build_delta(docs, depth, 3, p)?;
                Ok((Box::new(s) as Box<dyn Store>, b))
            }),
        ));
    }
    for (name, build) in &builders {
        if !wanted(name) {
            continue;
        }
        let path = a.work.join(format!("{name}.bin"));
        let mut kept = None;
        let mut times = Vec::new();
        for rep in 0..a.build_reps.max(1) {
            // Drop the previous build (and its mapping) before rebuilding.
            drop(kept.take());
            let (s, b) = par.install(|| build(&path))?;
            eprintln!(
                "built {name} rep {rep}: {} bytes in {:?}",
                b.data_bytes, b.builds[0]
            );
            times.push(b.builds[0]);
            kept = Some((s, b));
        }
        let (s, mut b) = kept.context("no build")?;
        b.builds = times;
        let rt = round_trip(s.as_ref(), &docs, &par)?;
        b.extra
            .insert("round_trip_all_docs_ms".into(), json!(ms(rt)));
        eprintln!("{name}: round trip ok in {rt:?}");
        stores.push((s, b));
    }
    if wanted("git") {
        let (g, mut b) = build_git(&docs, &manifest, threads)?;
        let rt = round_trip(&g, &docs, &par)?;
        b.extra
            .insert("round_trip_all_docs_ms".into(), json!(ms(rt)));
        eprintln!("git: round trip ok in {rt:?}");
        stores.push((Box::new(g), b));
    }

    // Read sets.
    let mut rng = ChaCha8Rng::seed_from_u64(a.seed);
    let mut queries: Vec<(Query, &'static str)> =
        load_sampled(&a.queries, a.per_class, a.max_full_scans, &mut rng)?
            .into_iter()
            .map(|q| (q, "sampled"))
            .collect();
    queries.extend(
        generate(&docs, a.generated, &mut rng)?
            .into_iter()
            .map(|q| (q, "generated")),
    );
    let mut sets = Vec::new();
    for (q, origin) in &queries {
        let rs = read_set(&docs, q, origin)?;
        if rs.full_scan && rs.origin == "generated" {
            continue;
        }
        sets.push(rs);
    }
    // The raw format's verify answer is the reference for every format.
    for rs in &mut sets {
        rs.matched_docs = run_query(stores[0].0.as_ref(), rs, Mode::Verify, &par)?.matched;
    }
    let nonempty: Vec<usize> = (0..sets.len())
        .filter(|&i| !sets[i].docs.is_empty())
        .collect();
    eprintln!(
        "{} queries, {} with a non-empty read set",
        sets.len(),
        nonempty.len()
    );

    // times[store][pool][mode][query] = per-pass ms
    let pools = [("1", &single), ("par", &par)];
    let modes = [Mode::Touch, Mode::Verify];
    let mut times: Vec<Vec<Vec<Vec<Vec<f64>>>>> =
        vec![vec![vec![vec![Vec::new(); sets.len()]; modes.len()]; pools.len()]; stores.len()];
    let mut decoded: Vec<u64> = vec![0; stores.len()];
    let mut pass_log = Vec::new();
    let passes = a.passes.max(a.git_passes);
    for pass in 0..passes {
        let mut order: Vec<usize> = (0..stores.len()).collect();
        order.shuffle(&mut rng);
        let started = Instant::now();
        let mut ran = Vec::new();
        for &si in &order {
            let (s, _) = &stores[si];
            let limit = if s.name() == "git" {
                a.git_passes
            } else {
                a.passes
            };
            if pass >= limit {
                continue;
            }
            ran.push(s.name());
            for (pi, (_, pool)) in pools.iter().enumerate() {
                for (mi, &mode) in modes.iter().enumerate() {
                    for &qi in &nonempty {
                        let r = run_query(s.as_ref(), &sets[qi], mode, pool)?;
                        if mode == Mode::Verify {
                            ensure!(
                                r.matched == sets[qi].matched_docs,
                                "{}: query {} matched {} docs, raw matched {}",
                                s.name(),
                                sets[qi].id,
                                r.matched,
                                sets[qi].matched_docs
                            );
                        }
                        if pass == 0 && pi == 0 && mode == Mode::Touch {
                            decoded[si] += r.decoded;
                        }
                        times[si][pi][mi][qi].push(ms(r.elapsed));
                    }
                }
            }
        }
        let rec = json!({
            "pass": pass,
            "order": ran,
            "secs": started.elapsed().as_secs_f64(),
            "loadavg_after": loadavg(),
            "heavy_lock_held_after": heavy_lock_held(),
        });
        eprintln!("{rec}");
        pass_log.push(rec);
    }

    // Report.
    let requested: u64 = nonempty.iter().map(|&i| sets[i].bytes).sum();
    let mut formats = Vec::new();
    for (si, (s, b)) in stores.iter().enumerate() {
        let stored = b.data_bytes + b.table_bytes;
        let mut reads = serde_json::Map::new();
        for (pi, (pname, _)) in pools.iter().enumerate() {
            for (mi, mode) in modes.iter().enumerate() {
                let mut per_query: Vec<f64> = Vec::new();
                let mut topk: Vec<f64> = Vec::new();
                let mut exh: Vec<f64> = Vec::new();
                let mut pass_totals: Vec<f64> = Vec::new();
                let runs = times[si][pi][mi].iter().map(Vec::len).max().unwrap_or(0);
                for p in 0..runs {
                    pass_totals.push(
                        nonempty
                            .iter()
                            .filter_map(|&qi| times[si][pi][mi][qi].get(p))
                            .sum(),
                    );
                }
                for &qi in &nonempty {
                    let mut v = times[si][pi][mi][qi].clone();
                    if v.is_empty() {
                        continue;
                    }
                    let m = median(&mut v);
                    per_query.push(m);
                    if sets[qi].topk {
                        topk.push(m);
                    } else {
                        exh.push(m);
                    }
                }
                let summary = |v: &mut Vec<f64>| {
                    v.sort_by(f64::total_cmp);
                    json!({
                        "n": v.len(),
                        "median_ms": quantile(v, 0.5),
                        "p90_ms": quantile(v, 0.9),
                        "p99_ms": quantile(v, 0.99),
                        "max_ms": v.last().copied().unwrap_or(f64::NAN),
                        "sum_ms": v.iter().sum::<f64>(),
                    })
                };
                pass_totals.sort_by(f64::total_cmp);
                reads.insert(
                    format!("{}_{pname}", mode.name()),
                    json!({
                        "all": summary(&mut per_query),
                        "topk": summary(&mut topk),
                        "exhaustive": summary(&mut exh),
                        "pass_total_ms": pass_totals,
                    }),
                );
            }
        }
        let builds: Vec<f64> = b.builds.iter().map(|d| ms(*d)).collect();
        formats.push(json!({
            "name": s.name(),
            "data_bytes": b.data_bytes,
            "table_bytes": b.table_bytes,
            "stored_bytes": stored,
            "ratio_raw_over_stored": docs.raw_bytes as f64 / stored as f64,
            "build_ms": builds,
            "decoded_bytes_pass0_single_touch": decoded[si],
            "read_amplification": if decoded[si] == 0 { Value::Null } else { json!(decoded[si] as f64 / requested as f64) },
            "extra": b.extra,
            "reads": reads,
        }));
    }
    let mut set_info = Vec::new();
    for rs in &sets {
        set_info.push(json!({
            "id": rs.id,
            "class": rs.class,
            "origin": rs.origin,
            "topk": rs.topk,
            "full_scan": rs.full_scan,
            "read_docs": rs.docs.len(),
            "read_bytes": rs.bytes,
            "batches": rs.batches.len(),
            "matched_docs": rs.matched_docs,
        }));
    }
    let report = json!({
        "docs": docs.n,
        "raw_bytes": docs.raw_bytes,
        "per_repo_raw_bytes": docs.per_repo(|d| idx.content_len(d).unwrap_or(0)),
        "repos": idx.meta().repos,
        "threads": threads,
        "passes": a.passes,
        "git_passes": a.git_passes,
        "checksum": a.checksum,
        "no_reorder": a.no_reorder,
        "requested_bytes_per_pass": requested,
        "formats": formats,
        "pass_log": pass_log,
        "queries": set_info,
    });
    std::fs::write(&a.out, serde_json::to_vec_pretty(&report)?)?;
    if report["formats"].as_array().is_none_or(|v| v.is_empty()) {
        bail!("no formats measured");
    }
    Ok(())
}

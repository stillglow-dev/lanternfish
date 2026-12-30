//! Snapshots: an immutable **base** segment plus at most one **overlay**
//! (lever P2.6-lite, contracts section 13).
//!
//! - The **base** is an ordinary index ([`Index`]) built by
//!   [`crate::SpikeEngine`]'s `index` (in the index directory itself) or by a
//!   compaction (in `segments/base-<gen>/`). It is never modified.
//! - The **overlay** (`segments/ov-<gen>/`) describes the current manifest
//!   relative to the base, always cumulatively from the base (an update
//!   replaces the overlay; overlays never stack):
//!   - every live ref, each either read unchanged from a base ref or
//!     *derived* from one (a tree diff of the base ref's root tree against
//!     the new root tree, renames off): **tombstones** hide the base
//!     occurrences at changed or removed paths, and **adds** list the new
//!     occurrences, each pointing at a base doc or at an overlay doc. A base
//!     ref that no live ref reads is deleted (a ref-level tombstone);
//!   - an [`Index`] of the never-seen blobs only (overlay docs), so a blob
//!     lives in exactly one segment (I1).
//! - **`CURRENT`** names the generation: the manifest fingerprint, the base
//!   (directory, fingerprint, ref root trees) and the overlay (directory,
//!   doc count, length and BLAKE3 of its `overlay.json`). It is replaced
//!   atomically (write `CURRENT.tmp`, fsync, rename, fsync the directory)
//!   after every segment file is fsynced, so a reader sees the old or the
//!   new generation, never a mix. A directory without `CURRENT` (built
//!   before snapshots existed) opens as its base alone.
//! - **Queries** merge the segments: candidates come from both segments'
//!   postings, matched base docs expand through the base catalog minus
//!   tombstones and dead refs, plus the adds that point at them, and
//!   overlay docs expand through their adds. The overlay is searched
//!   exhaustively, and a top-k answer is the first k groups of the
//!   canonical exhaustive answer.
//!
//! Updating is in [`crate::update`].

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::{
    HashAlgo, Hit, HitSink, Manifest, Query, SearchOpts, SearchResult, SearchStats,
    TruncationReason,
};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};

use crate::generation::{GDoc, Generation};
use crate::reader::Index;
use crate::refusal::{Artifact, RebuildReason, decode_json, refuse};
use crate::search::{LineMatch, Verifier};

/// The file naming the current generation.
pub const CURRENT_FILE: &str = "CURRENT";
/// Directory of the segments written by updates and compactions.
pub const SEGMENTS_DIR: &str = "segments";
/// The overlay's ref table, inside its segment directory.
pub const OVERLAY_FILE: &str = "overlay.json";
/// `format` of a [`SnapshotRecord`].
///
/// It also versions [`OVERLAY_FILE`], which has no version of its own:
/// bump it whenever [`OverlayData`], [`OverlayRef`], [`RefSource`],
/// [`Add`] or [`DocRef`] changes shape (a new variant, a new or renamed
/// field). A reader of another value refuses with a "rebuild the index"
/// error, which every daemon since snapshots rebuilds by itself, where a
/// shape it cannot decode was fatal before R67. Pinned by
/// `tests::overlay_shape_is_pinned_to_the_snapshot_format`. A bump also
/// means this build's reader must keep accepting the old value if the
/// old shape still decodes, or every upgrade rebuilds.
pub const SNAPSHOT_FORMAT: &str = "lanternfish-snapshot-1";
/// Base directory of an index built in place (the index directory itself).
pub const BASE_IN_PLACE: &str = ".";
/// Directory of the generations' manifest copies.
pub const MANIFESTS_DIR: &str = "manifests";

/// The contents of `CURRENT`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecord {
    /// [`SNAPSHOT_FORMAT`].
    pub format: String,
    /// Generation number; every publish increments it.
    pub generation: u64,
    /// [`crate::manifest_fingerprint`] of the manifest this generation answers for.
    pub manifest_fingerprint: String,
    /// Manifest tier.
    pub tier: String,
    /// The base segment.
    pub base: BaseRecord,
    /// The overlay, if the manifest differs from the base's.
    #[serde(default)]
    pub overlay: Option<OverlayRecord>,
    /// The copy of the manifest this generation answers for (design
    /// `serving-incremental.md` §4). Absent in records written before
    /// generations carried their manifest; old readers ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<ManifestFileRecord>,
}

/// A generation's manifest copy, `manifests/m-<gen>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFileRecord {
    /// Path relative to the index directory.
    pub path: String,
    /// Byte length.
    pub len: u64,
    /// BLAKE3 (hex) of the file.
    pub blake3: String,
}

/// The base segment of a [`SnapshotRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseRecord {
    /// Directory relative to the index directory ([`BASE_IN_PLACE`] or
    /// `segments/base-<gen>`).
    pub dir: String,
    /// Fingerprint of the manifest the base was built from.
    pub manifest_fingerprint: String,
    /// The base manifest's repos and refs, in manifest order (the order of
    /// the base index's ref table), with their root trees.
    pub repos: Vec<BaseRepo>,
}

/// One repo of a [`BaseRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseRepo {
    /// Repo id.
    pub repo_id: String,
    /// Object hash algorithm.
    pub hash_algo: HashAlgo,
    /// Default branch (full ref name).
    pub default_branch: String,
    /// Refs in manifest order.
    pub refs: Vec<BaseRef>,
}

/// One ref of a [`BaseRepo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseRef {
    /// Full ref name.
    pub name: String,
    /// Root tree OID.
    pub root_tree: String,
}

impl BaseRecord {
    /// The record of a base built from `manifest` into `dir`.
    pub fn from_manifest(dir: &str, manifest: &Manifest) -> Self {
        BaseRecord {
            dir: dir.to_owned(),
            manifest_fingerprint: crate::manifest_fingerprint(manifest),
            repos: manifest
                .repos
                .iter()
                .map(|r| BaseRepo {
                    repo_id: r.repo_id.clone(),
                    hash_algo: r.hash_algo,
                    default_branch: r.default_branch.clone(),
                    refs: r
                        .refs
                        .iter()
                        .map(|rf| BaseRef {
                            name: rf.name.clone(),
                            root_tree: rf.root_tree.clone(),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

/// The overlay segment of a [`SnapshotRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayRecord {
    /// Directory relative to the index directory (`segments/ov-<gen>`).
    pub dir: String,
    /// Overlay docs; 0 means the segment has no index files.
    pub docs: u32,
    /// Byte length of [`OVERLAY_FILE`].
    pub data_len: u64,
    /// BLAKE3 (hex) of [`OVERLAY_FILE`].
    pub data_blake3: String,
}

/// The overlay's ref table ([`OVERLAY_FILE`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayData {
    /// Fingerprint of the manifest the overlay answers for.
    pub manifest_fingerprint: String,
    /// Fingerprint of the base it is relative to.
    pub base_fingerprint: String,
    /// Every live ref, in manifest order.
    pub refs: Vec<OverlayRef>,
}

/// One live ref of an [`OverlayData`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayRef {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    pub name: String,
    /// Root tree OID at this generation.
    pub root_tree: String,
    /// Where its occurrences come from.
    pub source: RefSource,
    /// Occurrences the skip rules left out, by wire reason name (R114
    /// stage B; [`crate::build::RefMeta::skipped`]). All or nothing per
    /// generation: present on every ref exactly when the base records
    /// counts; `None` means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<crate::build::SkipCounts>,
}

/// Where a live ref's occurrences come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RefSource {
    /// Unchanged: exactly the base occurrences of base ref `base_ref` (the
    /// same repo and name, the same root tree).
    Base {
        /// Base ref index.
        base_ref: u32,
    },
    /// The base occurrences of `base_ref` (a ref of the same repo; `None`
    /// for none) except at the tombstoned paths, plus the adds.
    Derived {
        /// Base ref index whose occurrences are read.
        base_ref: Option<u32>,
        /// Base path indices hidden from `base_ref`'s occurrences, sorted.
        tombstones: Vec<u32>,
        /// New indexed occurrences.
        adds: Vec<Add>,
    },
}

/// A new indexed occurrence of a derived ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Add {
    /// Path (UTF-8: only such paths are indexed).
    pub path: String,
    /// The blob's doc.
    pub doc: DocRef,
}

/// A doc in one of the snapshot's segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocRef {
    /// A base doc.
    Base(u32),
    /// An overlay doc.
    Overlay(u32),
}

/// Read `CURRENT`, if there is one.
pub fn read_record(dir: &Path) -> Result<Option<SnapshotRecord>> {
    let path = dir.join(CURRENT_FILE);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    // No checksum guards `CURRENT`: not JSON is damage (loud); valid JSON
    // this build's types reject is another release's (`refusal.rs`).
    let rec: SnapshotRecord = decode_json(&bytes, Artifact::Current, path.display())?;
    if rec.format != SNAPSHOT_FORMAT {
        return Err(refuse(
            RebuildReason::SnapshotFormat,
            anyhow::anyhow!(
                "{}: snapshot format {:?}, expected {SNAPSHOT_FORMAT:?}; rebuild the index",
                path.display(),
                rec.format
            ),
        ));
    }
    Ok(Some(rec))
}

/// The number for the next generation published in `dir`: above
/// `current`'s and above every number a segment (`segments/base-<n>`,
/// `segments/ov-<n>`) or manifest copy (`manifests/m-<n>.json`) still on
/// disk carries. Numbers are never reused, even after a rebuild that lost
/// `CURRENT` (an interrupted `index` removes it first): a reader compares
/// generations and caches segments by these names, and a pinned old
/// segment survives under its name.
pub fn next_generation(dir: &Path, current: Option<&SnapshotRecord>) -> Result<u64> {
    let mut next = current.map_or(0, |r| r.generation.saturating_add(1));
    let lead = |s: &str| -> Option<u64> {
        let digits: String = s.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    };
    for (sub, prefixes) in [
        (SEGMENTS_DIR, &["base-", "ov-"][..]),
        (MANIFESTS_DIR, &["m-"][..]),
    ] {
        let rd = match fs::read_dir(dir.join(sub)) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("listing {}/{sub}", dir.display())),
        };
        for ent in rd {
            let ent = ent.with_context(|| format!("listing {}/{sub}", dir.display()))?;
            let name = ent.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(n) = prefixes
                .iter()
                .find_map(|p| name.strip_prefix(p))
                .and_then(lead)
            {
                next = next.max(n.saturating_add(1));
            }
        }
    }
    Ok(next)
}

/// `manifests/m-<gen>.json`.
pub(crate) fn manifest_copy_rel(generation: u64) -> String {
    format!("{MANIFESTS_DIR}/m-{generation:08}.json")
}

/// Is `rel` a manifest copy path a writer could have written?
pub(crate) fn is_manifest_copy_name(name: &str) -> bool {
    name.strip_prefix("m-")
        .and_then(|n| n.strip_suffix(".json"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Write generation `generation`'s manifest copy and make it durable
/// (file, `manifests/`, the index directory). Mirror paths are written as
/// held (a loaded manifest's are resolved).
pub(crate) fn write_manifest_copy(
    dir: &Path,
    generation: u64,
    manifest: &Manifest,
) -> Result<ManifestFileRecord> {
    let rel = manifest_copy_rel(generation);
    let mdir = dir.join(MANIFESTS_DIR);
    fs::create_dir_all(&mdir).with_context(|| format!("creating {}", mdir.display()))?;
    let bytes = manifest
        .to_json_string()
        .context("encoding the manifest copy")?
        .into_bytes();
    write_synced(&dir.join(&rel), &bytes)?;
    crate::update::test_fault("manifest_copy_written");
    fsync(&mdir)?;
    fsync(dir)?;
    Ok(ManifestFileRecord {
        path: rel,
        len: bytes.len() as u64,
        blake3: blake3::hash(&bytes).to_hex().to_string(),
    })
}

/// Read and check the manifest copy `rec` names (`None` when the record
/// predates manifest copies): the path is a copy path, the length and
/// BLAKE3 match, it parses, and its fingerprint is the record's. Callers that race GC read it under the publish lock.
pub fn read_manifest_copy(dir: &Path, rec: &SnapshotRecord) -> Result<Option<Manifest>> {
    let Some(m) = &rec.manifest else {
        // A record from before manifest copies (only older writers made
        // one): no copy name to bind the generation to. A writer names a
        // segment after the generation it publishes, so a named segment
        // numbered above the record's generation is a corrupt CURRENT (a
        // digit flipped down). A flip up passes this check; it cannot
        // change an answer (segments and fingerprint are checked) and
        // cannot make a writer reuse a number (`next_generation` skips
        // every number on disk), and the next publish writes a copy.
        for seg in std::iter::once(&rec.base.dir).chain(rec.overlay.as_ref().map(|o| &o.dir)) {
            let n = seg
                .strip_prefix(SEGMENTS_DIR)
                .and_then(|r| r.strip_prefix('/'))
                .and_then(|r| r.strip_prefix("base-").or_else(|| r.strip_prefix("ov-")))
                .and_then(|d| d.parse::<u64>().ok());
            if let Some(n) = n {
                ensure!(
                    n <= rec.generation,
                    "CURRENT is generation {} but names segment {seg:?} (CURRENT is corrupt)",
                    rec.generation
                );
            }
        }
        return Ok(None);
    };
    ensure!(
        m.path
            .strip_prefix(MANIFESTS_DIR)
            .and_then(|r| r.strip_prefix('/'))
            .is_some_and(is_manifest_copy_name),
        "CURRENT names a bad manifest copy path {:?}",
        m.path
    );
    // Every writer names the copy after the generation it publishes, so a
    // disagreement is a corrupt CURRENT (it has no checksum of its own; a
    // flipped digit of `generation` would otherwise open as another
    // generation number).
    ensure!(
        m.path == manifest_copy_rel(rec.generation),
        "CURRENT is generation {} but names the manifest copy {:?} (CURRENT is corrupt)",
        rec.generation,
        m.path
    );
    let path = dir.join(&m.path);
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        bytes.len() as u64 == m.len && blake3::hash(&bytes).to_hex().as_str() == m.blake3,
        "{}: length or BLAKE3 differs from CURRENT (manifest copy is corrupt)",
        path.display()
    );
    // Parsed as the writer held it, not re-validated: a writer may index a
    // manifest `validate` refuses (a restricted test view without its
    // default branch). The fingerprint below pins it.
    let manifest: Manifest = decode_json(&bytes, Artifact::ManifestCopy, path.display())?;
    // The bytes are the writer's (BLAKE3 above), so a different fingerprint
    // is this build's fingerprint function differing from the writer's
    // (a field it does not know, another scheme), not damage: provided
    // `CURRENT`'s own fingerprint (no checksum guards it) is the one a
    // checksummed file records. Otherwise `CURRENT` is damaged (loud).
    if crate::manifest_fingerprint(&manifest) != rec.manifest_fingerprint {
        let (what, verified) = verified_fingerprint(dir, rec)
            .context("checking CURRENT's manifest fingerprint against a checksummed file")?;
        ensure!(
            verified == rec.manifest_fingerprint,
            "CURRENT's manifest fingerprint differs from the {what}'s (CURRENT is corrupt)"
        );
        return Err(refuse(
            RebuildReason::ManifestFingerprint,
            anyhow::anyhow!("{}: fingerprint differs from CURRENT", path.display()),
        ));
    }
    Ok(Some(manifest))
}

/// The manifest fingerprint a checksummed file of `rec`'s generation
/// records, and which file: `overlay.json` (its length and BLAKE3 checked
/// against `CURRENT`) when there is an overlay, otherwise the base
/// segment's meta (its section CRC checked on open).
fn verified_fingerprint(dir: &Path, rec: &SnapshotRecord) -> Result<(&'static str, String)> {
    if let Some(o) = &rec.overlay {
        let path = dir.join(&o.dir).join(OVERLAY_FILE);
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        ensure!(
            bytes.len() as u64 == o.data_len
                && blake3::hash(&bytes).to_hex().as_str() == o.data_blake3,
            "{}: length or BLAKE3 differs from CURRENT (overlay is corrupt)",
            path.display()
        );
        let data: OverlayData = decode_json(&bytes, Artifact::Overlay, path.display())?;
        return Ok(("overlay", data.manifest_fingerprint));
    }
    let base = Index::open(&dir.join(&rec.base.dir), None)
        .with_context(|| format!("opening base segment {}", rec.base.dir))?;
    Ok((
        "base segment meta",
        base.meta().manifest_fingerprint.clone(),
    ))
}

/// Fsync a file or directory.
pub(crate) fn fsync(path: &Path) -> Result<()> {
    crate::update::test_io_fault("fsync")
        .and_then(|()| File::open(path))
        .and_then(|f| f.sync_all())
        .with_context(|| format!("fsync {}", path.display()))
}

/// Write `bytes` to a new file at `path` and fsync it.
pub(crate) fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    if let Err(e) = crate::update::test_io_fault("write_synced") {
        // A disk that fills up part-way: half the bytes land.
        let _ = f.write_all(&bytes[..bytes.len() / 2]);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .with_context(|| format!("writing {}", path.display()))
}

/// Publish `rec` as the current generation: `CURRENT.tmp`, fsync, rename
/// over `CURRENT`, fsync the directory. Every file the record names must
/// already be durable. Returns the bytes written.
pub fn publish(dir: &Path, rec: &SnapshotRecord) -> Result<u64> {
    let bytes = serde_json::to_vec_pretty(rec).context("encoding snapshot record")?;
    let tmp = dir.join(format!("{CURRENT_FILE}.tmp"));
    write_synced(&tmp, &bytes)?;
    crate::update::test_fault("publish_tmp_written");
    crate::update::test_io_fault("publish_rename")
        .and_then(|()| fs::rename(&tmp, dir.join(CURRENT_FILE)))
        .context("publishing CURRENT")?;
    fsync(dir)?;
    Ok(bytes.len() as u64)
}

/// An open snapshot: the base and, if any, the overlay, merged through a
/// [`Generation`] (opened without reader pins: see
/// [`Generation::open_current`] for the pinned reader).
#[derive(Debug)]
pub struct Snapshot {
    g: Generation,
}

/// A verified candidate: (doc, bytes scanned, matching lines).
type Verified<'a> = (GDoc, &'a [u8], Vec<LineMatch>);

/// A matched doc during a merged search.
struct Matched<'a> {
    /// The doc's content, read (and its sum checked) once per query.
    content: &'a [u8],
    lines: Vec<LineMatch>,
}

/// The canonical (sorted) occurrences of a merged answer.
struct Collected<'a> {
    matched: Vec<Matched<'a>>,
    /// (ref rank, path, live ref, index into `matched`), sorted.
    occs: Vec<(u32, &'a str, u32, u32)>,
    truncation: Option<TruncationReason>,
}

impl Snapshot {
    /// Open the snapshot in `dir`. With `fingerprint`, the current
    /// generation must answer for that manifest.
    pub fn open(dir: &Path, fingerprint: Option<&str>) -> Result<Self> {
        Ok(Snapshot {
            g: Generation::open(dir, fingerprint)?,
        })
    }

    /// [`Snapshot::open`] for an index built under `rules` (any other
    /// rules refuse to open).
    pub fn open_with_rules(
        dir: &Path,
        fingerprint: Option<&str>,
        rules: &lanternfish_core::SkipRules,
    ) -> Result<Self> {
        let opts = crate::reader::ReadOptions {
            rules: Some(rules.clone()),
            ..Default::default()
        };
        Ok(Snapshot {
            g: Generation::open_with(dir, fingerprint, &opts)?,
        })
    }

    /// Resolve and pin `CURRENT` ([`Generation::open_current`]): the
    /// snapshot keeps its segments from GC for as long as it is open, as a
    /// server's generation does.
    pub fn open_pinned(dir: &Path) -> Result<Self> {
        Ok(Snapshot {
            g: Generation::open_current(dir, &crate::generation::SegmentCache::new())?,
        })
    }

    /// The generation, as occurrence-level building blocks.
    pub fn as_generation(&self) -> &Generation {
        &self.g
    }

    /// The index directory.
    pub fn dir(&self) -> &Path {
        self.g.dir()
    }

    /// `CURRENT` (`None` for an index without snapshots).
    pub fn record(&self) -> Option<&SnapshotRecord> {
        self.g.record()
    }

    /// The generation (0 without snapshots).
    pub fn generation(&self) -> u64 {
        self.g.number()
    }

    /// The fingerprint of the manifest this snapshot answers for.
    pub fn manifest_fingerprint(&self) -> &str {
        self.g.manifest_fingerprint()
    }

    /// The base segment.
    pub fn base(&self) -> &Index {
        self.g.base_index()
    }

    /// The overlay's ref table, if there is an overlay.
    pub fn overlay_data(&self) -> Option<&OverlayData> {
        self.g.overlay_data()
    }

    /// The overlay docs' index, if there are any.
    pub fn overlay_index(&self) -> Option<&Index> {
        self.g.overlay_index()
    }

    /// Check every segment's content CRC (reads all content).
    pub fn verify_content(&self) -> Result<()> {
        self.g.verify_content()
    }

    /// Every indexed occurrence of the snapshot as (repo, ref, path, blob
    /// key), sorted: the structural check against a manifest walk.
    pub fn occurrences(&self) -> Result<Vec<(String, String, String, String)>> {
        let g = &self.g;
        let mut out = Vec::new();
        let mut ex = g.expander()?;
        let mut buf = Vec::new();
        for d in 0..g.n_docs() {
            buf.clear();
            ex.occurrences(d, &mut buf)?;
            let blob = g.blob_key(d)?;
            for &(s, p) in &buf {
                let lr = &g.live_refs()[s as usize];
                out.push((
                    lr.repo.clone(),
                    lr.name.clone(),
                    g.path(p)?.to_owned(),
                    blob.to_owned(),
                ));
            }
        }
        out.sort();
        Ok(out)
    }

    /// Run a query ([`lanternfish_core::Engine::search`]).
    pub fn search(&self, query: &Query, opts: &SearchOpts) -> Result<SearchResult> {
        if self.g.overlay_data().is_none() {
            return self.base().search(query, opts);
        }
        let started = Instant::now();
        let mut stats = SearchStats::default();
        let c = self.collect(query, opts, &mut stats)?;
        let k = opts.effective_k(query);
        let take = k.map_or(c.occs.len(), |k| k.min(c.occs.len()));
        let mut truncation = c.truncation;
        if truncation.is_none() && take < c.occs.len() {
            truncation = Some(TruncationReason::KLimit);
        }
        let mut hits = Vec::new();
        for &(_, path, s, at) in &c.occs[..take] {
            let lr = &self.g.live_refs()[s as usize];
            let m = &c.matched[at as usize];
            let content = opts.include_line_text.then_some(m.content);
            for (n, range) in &m.lines {
                hits.push(Hit {
                    repo: lr.repo.clone(),
                    ref_name: lr.name.clone(),
                    path: path.to_owned(),
                    line_number: *n,
                    line_text: content
                        .map(|c| String::from_utf8_lossy(&c[range.clone()]).into_owned()),
                });
            }
        }
        stats.extra.insert("groups".into(), serde_json::json!(take));
        stats.elapsed = started.elapsed();
        Ok(match truncation {
            None => SearchResult::complete(hits, stats),
            Some(r) => SearchResult::truncated(hits, r, stats),
        })
    }

    /// Run a query and stream its answer in canonical order
    /// ([`lanternfish_core::Engine::search_stream`]).
    pub fn search_stream(
        &self,
        query: &Query,
        opts: &SearchOpts,
        sink: &mut dyn HitSink,
    ) -> Result<SearchResult> {
        if self.g.overlay_data().is_none() {
            return self.base().search_stream(query, opts, sink);
        }
        if opts.effective_k(query).is_some() {
            let mut r = self.search(query, opts)?;
            lanternfish_core::stream_hits(std::mem::take(&mut r.hits), sink)?;
            return Ok(r);
        }
        let started = Instant::now();
        let mut stats = SearchStats::default();
        let c = self.collect(query, opts, &mut stats)?;
        let mut lines = Vec::new();
        for &(_, path, s, at) in &c.occs {
            let lr = &self.g.live_refs()[s as usize];
            lines.clear();
            lines.extend(c.matched[at as usize].lines.iter().map(|(n, _)| *n));
            sink.group(&lr.repo, &lr.name, path, &lines)?;
        }
        stats
            .extra
            .insert("groups".into(), serde_json::json!(c.occs.len()));
        stats
            .extra
            .insert("streamed".into(), serde_json::json!(true));
        stats.elapsed = started.elapsed();
        Ok(match c.truncation {
            None => SearchResult::complete(Vec::new(), stats),
            Some(r) => SearchResult::truncated(Vec::new(), r, stats),
        })
    }

    /// The merged exhaustive answer, as canonical occurrences, on the
    /// generation's building blocks.
    fn collect<'a>(
        &'a self,
        query: &Query,
        opts: &SearchOpts,
        stats: &mut SearchStats,
    ) -> Result<Collected<'a>> {
        let g = &self.g;
        query.validate()?;
        let started = Instant::now();
        let deadline = opts.budget.map(|b| started + b);
        let empty = Collected {
            matched: Vec::new(),
            occs: Vec::new(),
            truncation: None,
        };
        // Repo filter (C10), by repo id: refs and repos are matched across
        // segments by string, never by index.
        let live: Vec<bool> = g
            .live_refs()
            .iter()
            .map(|r| query.filters.matches_repo(&r.repo))
            .collect();
        if !live.iter().any(|&b| b) {
            stats.candidates = Some(0);
            return Ok(empty);
        }
        let verifier = Verifier::new(query)?;
        let hir = query.hir()?;
        let plan_started = Instant::now();
        let plan = g.plan(&hir)?;
        stats.planning = Some(plan_started.elapsed());
        stats
            .extra
            .insert("plan_grams".into(), serde_json::json!(plan.grams));
        stats
            .extra
            .insert("full_scan".into(), serde_json::json!(plan.full_scan));
        stats
            .extra
            .insert("gram_scheme".into(), serde_json::json!(g.scheme().name()));
        stats.extra.insert("segments".into(), serde_json::json!(2));

        let nb = g.n_base_docs();
        let filtered = query.filters.repo.is_some();
        // A base doc is visible in a wanted repo through a base ref of that
        // repo (derived refs read base refs of their own repo), or through
        // an add; an overlay doc only through an add.
        let mut allowed_base = None;
        if filtered {
            let meta = g.base_index().meta();
            let mut allowed = RoaringBitmap::new();
            for (i, repo) in meta.repos.iter().enumerate() {
                if query.filters.matches_repo(repo) {
                    allowed |= g.base_index().repo_docs(i as u32);
                }
            }
            allowed_base = Some(allowed);
        }
        let mut ex = g.expander()?;
        let mut buf = Vec::new();
        let mut cands: Vec<GDoc> = Vec::new();
        let mut ov_cands = 0usize;
        let keep = |d: GDoc| -> Result<bool> {
            if d < nb && allowed_base.as_ref().is_none_or(|a| a.contains(d)) {
                return Ok(true);
            }
            // Through an add on a wanted ref (base docs failing the repo
            // test, and every overlay doc).
            Ok(g.adds_of(d)?.iter().any(|&(s, _)| live[s as usize]))
        };
        match plan.cands {
            Some(c) => {
                for d in c {
                    if keep(d)? {
                        ov_cands += usize::from(d >= nb);
                        cands.push(d);
                    }
                }
            }
            None => {
                for d in 0..g.n_docs() {
                    if keep(d)? {
                        ov_cands += usize::from(d >= nb);
                        cands.push(d);
                    }
                }
            }
        }
        stats.candidates = Some(cands.len() as u64);
        stats
            .extra
            .insert("overlay_candidates".into(), serde_json::json!(ov_cands));

        let mut matched: Vec<Matched<'a>> = Vec::new();
        let mut occs: Vec<(u32, &'a str, u32, u32)> = Vec::new();
        let mut bytes_scanned = 0u64;
        let mut truncation = None;
        for batch in cands.chunks(4096) {
            if let Some(d) = deadline
                && Instant::now() >= d
            {
                truncation = Some(TruncationReason::Budget);
                break;
            }
            let verified: Vec<Result<Verified<'a>>> = batch
                .par_iter()
                .map(|&doc| {
                    let content = g.content(doc)?;
                    let mut lines = Vec::new();
                    verifier.matching_lines(content, &mut lines);
                    Ok((doc, content, lines))
                })
                .collect();
            for v in verified {
                let (doc, content, lines) = v?;
                bytes_scanned += content.len() as u64;
                if lines.is_empty() {
                    continue;
                }
                let at = u32::try_from(matched.len()).context("too many matched docs")?;
                buf.clear();
                ex.occurrences(doc, &mut buf)?;
                for &(s, p) in &buf {
                    if live[s as usize] {
                        occs.push((g.ref_rank(s), g.path(p)?, s, at));
                    }
                }
                matched.push(Matched { content, lines });
            }
        }
        occs.par_sort_unstable_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        // Each (ref, path) has one blob: a repeat is a broken overlay, and
        // is an error, never a silently merged answer.
        if let Some(w) = occs
            .windows(2)
            .find(|w| (w[0].0, w[0].1) == (w[1].0, w[1].1))
        {
            let lr = &g.live_refs()[w[0].2 as usize];
            bail!(
                "snapshot lists {} {} {} twice (overlay is inconsistent)",
                lr.repo,
                lr.name,
                w[0].1
            );
        }
        stats.matched_docs = Some(matched.len() as u64);
        stats.bytes_scanned = Some(bytes_scanned);
        Ok(Collected {
            matched,
            occs,
            truncation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// R67: `overlay.json`'s shape belongs to [`SNAPSHOT_FORMAT`]. A new
    /// variant fails to compile in the matches below; a changed field or
    /// tag fails the golden. Either way: bump `SNAPSHOT_FORMAT` and add a
    /// row to `SHAPES` (never edit an existing row).
    #[test]
    fn overlay_shape_is_pinned_to_the_snapshot_format() {
        const SHAPES: &[(&str, &str)] = &[(
            "lanternfish-snapshot-1",
            r#"{"manifest_fingerprint":"m","base_fingerprint":"b","refs":[{"repo":"r","name":"refs/heads/a","root_tree":"t","source":{"kind":"base","base_ref":0}},{"repo":"r","name":"refs/heads/b","root_tree":"t","source":{"kind":"derived","base_ref":1,"tombstones":[2],"adds":[{"path":"p","doc":{"base":3}},{"path":"q","doc":{"overlay":4}}]}}]}"#,
        )];
        // Exhaustive, no `_`: a new variant must be added to the sample.
        fn source_variant(s: &RefSource) -> usize {
            match s {
                RefSource::Base { .. } => 0,
                RefSource::Derived { .. } => 1,
            }
        }
        fn doc_variant(d: &DocRef) -> usize {
            match d {
                DocRef::Base(_) => 0,
                DocRef::Overlay(_) => 1,
            }
        }
        let refs = vec![
            OverlayRef {
                repo: "r".into(),
                name: "refs/heads/a".into(),
                root_tree: "t".into(),
                source: RefSource::Base { base_ref: 0 },
                skipped: None,
            },
            OverlayRef {
                repo: "r".into(),
                name: "refs/heads/b".into(),
                root_tree: "t".into(),
                source: RefSource::Derived {
                    base_ref: Some(1),
                    tombstones: vec![2],
                    adds: vec![
                        Add {
                            path: "p".into(),
                            doc: DocRef::Base(3),
                        },
                        Add {
                            path: "q".into(),
                            doc: DocRef::Overlay(4),
                        },
                    ],
                },
                skipped: None,
            },
        ];
        let sources: BTreeSet<usize> = refs.iter().map(|r| source_variant(&r.source)).collect();
        let docs: BTreeSet<usize> = refs
            .iter()
            .flat_map(|r| match &r.source {
                RefSource::Derived { adds, .. } => {
                    adds.iter().map(|a| doc_variant(&a.doc)).collect()
                }
                RefSource::Base { .. } => Vec::new(),
            })
            .collect();
        assert_eq!(
            sources,
            (0..2).collect(),
            "every RefSource variant in the sample"
        );
        assert_eq!(docs, (0..2).collect(), "every DocRef variant in the sample");
        let shape = serde_json::to_string(&OverlayData {
            manifest_fingerprint: "m".into(),
            base_fingerprint: "b".into(),
            refs,
        })
        .unwrap();
        let (format, pinned) = SHAPES.last().unwrap();
        assert_eq!(
            *format, SNAPSHOT_FORMAT,
            "the last SHAPES row is the current SNAPSHOT_FORMAT"
        );
        assert_eq!(
            shape, *pinned,
            "overlay.json's shape changed: bump SNAPSHOT_FORMAT and add a SHAPES row"
        );
        let formats: BTreeSet<&str> = SHAPES.iter().map(|(f, _)| *f).collect();
        let shapes: BTreeSet<&str> = SHAPES.iter().map(|(_, s)| *s).collect();
        assert_eq!(formats.len(), SHAPES.len(), "a format names one shape");
        assert_eq!(shapes.len(), SHAPES.len(), "a new row is a new shape");
    }

    #[test]
    fn next_generation_skips_every_number_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(next_generation(dir, None).unwrap(), 0);
        fs::create_dir_all(dir.join(SEGMENTS_DIR).join("base-00000007")).unwrap();
        fs::create_dir_all(dir.join(SEGMENTS_DIR).join("ov-00000004")).unwrap();
        fs::create_dir_all(dir.join(SEGMENTS_DIR).join("other")).unwrap();
        assert_eq!(next_generation(dir, None).unwrap(), 8);
        fs::create_dir_all(dir.join(MANIFESTS_DIR)).unwrap();
        fs::write(dir.join(MANIFESTS_DIR).join("m-00000011.json"), b"{}").unwrap();
        assert_eq!(next_generation(dir, None).unwrap(), 12);
        let mut rec = SnapshotRecord {
            format: SNAPSHOT_FORMAT.to_owned(),
            generation: 20,
            manifest_fingerprint: String::new(),
            tier: String::new(),
            base: BaseRecord {
                dir: BASE_IN_PLACE.to_owned(),
                manifest_fingerprint: String::new(),
                repos: Vec::new(),
            },
            overlay: None,
            manifest: None,
        };
        assert_eq!(next_generation(dir, Some(&rec)).unwrap(), 21);
        rec.generation = 3;
        assert_eq!(next_generation(dir, Some(&rec)).unwrap(), 12);
    }
}

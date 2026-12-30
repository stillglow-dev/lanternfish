//! An open generation as occurrence-level building blocks over base +
//! overlay (design `serving-incremental.md` §3).
//!
//! A server that runs its own ACL-before-k pipeline needs the merged
//! snapshot as plan / content / expand / visible-docs / lookup primitives,
//! with generation-wide ids whose semantics equal a from-scratch build of
//! the same manifest. [`Generation`] provides them; the merged search
//! ([`crate::Snapshot`]) is built on the same expander, so the incremental
//! property test covers both.
//!
//! **Ids.**
//! - [`GDoc`]: base docs `[0, nb)`, then overlay docs `[nb, nb + no)`. A
//!   blob lives in exactly one segment (I1), so a blob's `GDoc` is unique.
//! - [`LiveRef`]: the generation's live refs, in `overlay.json` order
//!   (manifest order), or the base ref table when there is no overlay.
//!   Deleted base refs have none.
//! - [`GPath`]: base path ids `[0, np)`, then the add paths no base path
//!   has, sorted. An add at a base path string reuses the base id, so
//!   `(LiveRef, GPath)` identifies a group.
//!
//! **Ranks.** [`Generation::ref_rank`] orders live refs by `(repo id,
//! name)` and [`Generation::path_rank`] orders paths by string, bytewise,
//! so sorting by `(ref_rank, path_rank)` is sorting by group key.
//!
//! **Visible docs are exact** ([`Generation::docs_of_refs`]): a superset
//! (keeping a base doc that only sits at a tombstoned path of a hidden base
//! ref) would let a hidden ref's old content change a visible query's
//! candidates, budget cut point and timing.
//!
//! **Pins.** [`Generation::open_current`] resolves `CURRENT` and pins
//! every segment it names atomically with respect to GC
//! ([`crate::locks`]); the pins live in the [`Segment`]s and drop with the
//! last `Arc`. [`Generation::open`] does not pin (writers, and callers that
//! hold the directory's lease for their whole run).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::{Lease, Manifest};
use lanternfish_nav::file::NavFile;
use roaring::RoaringBitmap;

use crate::catalog::{Expander, NO_NODE, TREE_BIT};
use crate::locks::{resolve_current, segment_name};
use crate::reader::{ContentVerify, Index, ReadOptions, VerifyCounters, VerifyTotals};
use crate::scheme::AnyScheme;
use crate::snapshot::{
    DocRef, OVERLAY_FILE, OverlayData, OverlayRecord, RefSource, SnapshotRecord,
    read_manifest_copy, read_record,
};

/// A generation-wide doc id.
pub type GDoc = u32;
/// A live ref id.
pub type LiveRef = u32;
/// A generation-wide path id.
pub type GPath = u32;

/// One open segment, with its reader pin (if it was opened pinned).
#[derive(Debug)]
pub struct Segment {
    name: String,
    key: String,
    /// The segment's index; `None` for an overlay without docs.
    index: Option<Index>,
    /// The overlay's ref table (overlay segments only).
    overlay: Option<OverlayData>,
    pin: Option<Arc<Lease>>,
    /// The segment's `nav.lfnav` as last read, keyed by the binding it was
    /// read under (docs/design/nav.md §7.3): a refresh that reuses this
    /// segment reuses the parsed file instead of reading it again.
    /// Availability is never cached here; each generation decides it
    /// from its own segments' files and its scheme.
    nav: Mutex<Option<NavCacheEntry>>,
}

/// A segment's cached nav file: the binding it was read under, and the
/// file (`None`: absent, corrupt or bound elsewhere).
type NavCacheEntry = ([u8; 32], Option<Arc<NavFile>>);

impl Segment {
    /// The segment's pin name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether this segment holds a reader pin.
    pub fn is_pinned(&self) -> bool {
        self.pin.is_some()
    }

    /// The segment's index (`None` for an overlay without docs).
    pub fn index(&self) -> Option<&Index> {
        self.index.as_ref()
    }

    /// This segment's nav file under `binding`: the cached one when it was
    /// read under the same binding, else `load()`, which is then cached.
    /// A published segment's files never change, so the binding only
    /// differs for a segment reused under another base (never in practice;
    /// it is re-read then). An `Err` from `load` (an I/O error, not an
    /// absent or refused file) is returned and **never cached**, so the
    /// next open reads again (LOW finding 6, design §18.5).
    pub(crate) fn nav_file(
        &self,
        binding: [u8; 32],
        load: impl FnOnce() -> anyhow::Result<Option<NavFile>>,
    ) -> anyhow::Result<Option<Arc<NavFile>>> {
        let mut c = self.nav.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((b, f)) = c.as_ref()
            && *b == binding
        {
            return Ok(f.clone());
        }
        let f = load()?.map(Arc::new);
        *c = Some((binding, f.clone()));
        Ok(f)
    }

    fn open_base(
        dir: &Path,
        rec: &SnapshotRecord,
        pin: Option<Arc<Lease>>,
        opts: &ReadOptions,
    ) -> Result<Self> {
        let index = Index::open_with(
            &dir.join(&rec.base.dir),
            Some(&rec.base.manifest_fingerprint),
            opts,
        )
        .with_context(|| format!("opening base segment {}", rec.base.dir))?;
        Ok(Segment {
            name: segment_name(&rec.base.dir)?,
            key: base_key(rec)?,
            index: Some(index),
            overlay: None,
            pin,
            nav: Mutex::new(None),
        })
    }

    fn open_overlay(
        dir: &Path,
        o: &OverlayRecord,
        rec: &SnapshotRecord,
        pin: Option<Arc<Lease>>,
        opts: &ReadOptions,
    ) -> Result<Self> {
        let seg = dir.join(&o.dir);
        let path = seg.join(OVERLAY_FILE);
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        ensure!(
            bytes.len() as u64 == o.data_len
                && blake3::hash(&bytes).to_hex().as_str() == o.data_blake3,
            "{}: length or BLAKE3 differs from CURRENT (overlay is corrupt)",
            path.display()
        );
        // BLAKE3 passed: a decoding failure is another writer's shape.
        let data: OverlayData =
            crate::refusal::decode_json(&bytes, crate::refusal::Artifact::Overlay, path.display())?;
        ensure!(
            data.manifest_fingerprint == rec.manifest_fingerprint
                && data.base_fingerprint == rec.base.manifest_fingerprint,
            "{}: overlay fingerprints differ from CURRENT",
            path.display()
        );
        let index = if o.docs == 0 {
            None
        } else {
            let ix = Index::open_with(&seg, Some(&rec.manifest_fingerprint), opts)
                .with_context(|| format!("opening overlay {}", seg.display()))?;
            ensure!(
                ix.n_docs() == o.docs,
                "overlay doc count differs from CURRENT"
            );
            Some(ix)
        };
        Ok(Segment {
            name: segment_name(&o.dir)?,
            key: overlay_key(rec, o)?,
            index,
            overlay: Some(data),
            pin,
            nav: Mutex::new(None),
        })
    }
}

fn base_key(rec: &SnapshotRecord) -> Result<String> {
    Ok(format!(
        "{}|{}",
        segment_name(&rec.base.dir)?,
        rec.base.manifest_fingerprint
    ))
}

fn overlay_key(rec: &SnapshotRecord, o: &OverlayRecord) -> Result<String> {
    Ok(format!(
        "{}|{}|{}|{}",
        segment_name(&o.dir)?,
        rec.manifest_fingerprint,
        rec.base.manifest_fingerprint,
        o.data_blake3
    ))
}

/// Open segments shared across generations (design §3.4): an update
/// reuses the base, so a refresh re-opens only the new overlay. Holds weak
/// references only: a segment (and its pin) lives as long as some
/// generation uses it.
#[derive(Debug, Default)]
pub struct SegmentCache {
    map: Mutex<HashMap<String, Weak<Segment>>>,
    /// How every segment opened through this cache reads (content
    /// verification, and the counters they all add to).
    opts: ReadOptions,
}

impl SegmentCache {
    /// An empty cache (first-read verification, no counters).
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty cache whose segments read with `verify` and count into a
    /// shared [`VerifyCounters`] ([`SegmentCache::verify_totals`]).
    pub fn with_verify(verify: ContentVerify) -> Self {
        SegmentCache {
            map: Mutex::default(),
            opts: ReadOptions {
                verify,
                counters: Some(Arc::new(VerifyCounters::default())),
                rules: None,
            },
        }
    }

    /// The read mode of this cache's segments.
    pub fn content_verify(&self) -> ContentVerify {
        self.opts.verify
    }

    /// The counters of every segment opened through this cache, ever (this
    /// process); zero without counters.
    pub fn verify_totals(&self) -> VerifyTotals {
        self.opts
            .counters
            .as_ref()
            .map(|c| c.totals())
            .unwrap_or_default()
    }

    fn get(&self, key: &str) -> Option<Arc<Segment>> {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, w| w.strong_count() > 0);
        m.get(key).and_then(Weak::upgrade)
    }

    fn put(&self, seg: &Arc<Segment>) {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(seg.key.clone(), Arc::downgrade(seg));
    }

    /// Live cached segments.
    pub fn len(&self) -> usize {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, w| w.strong_count() > 0);
        m.len()
    }

    /// No live cached segments.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Weak handles to the live cached segments (copied under the lock,
    /// which is released at once): what the scrub walks
    /// ([`crate::scrub`]). Holding them keeps no segment alive.
    pub fn segments(&self) -> Vec<Weak<Segment>> {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, w| w.strong_count() > 0);
        m.values().cloned().collect()
    }
}

/// A live ref of a [`Generation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRefInfo {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    pub name: String,
    /// Root tree at this generation (`None` for an index without
    /// `CURRENT`, which does not record it).
    pub root_tree: Option<String>,
    /// Occurrences the skip rules left out, by wire reason name (R114
    /// stage B). All or nothing per generation; `None`: unknown.
    pub skipped: Option<crate::build::SkipCounts>,
}

/// Where a live ref's occurrences come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Src {
    /// Exactly base ref `b`'s occurrences.
    Base(u32),
    /// Base ref `base`'s occurrences except tombstone set `tomb`, plus
    /// the ref's adds.
    Derived {
        base: Option<u32>,
        tomb: Option<u32>,
    },
}

/// The candidates of a query over a generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenPlan {
    /// Candidate docs, sorted (`None`: every doc).
    pub cands: Option<Vec<GDoc>>,
    /// Gram leaves in the plan (the base's; both segments share the
    /// scheme).
    pub grams: usize,
    /// Either segment's plan was a full scan.
    pub full_scan: bool,
}

/// An open generation: base, optional overlay, and the merged tables.
#[derive(Debug)]
pub struct Generation {
    dir: PathBuf,
    record: Option<SnapshotRecord>,
    base: Arc<Segment>,
    overlay: Option<Arc<Segment>>,
    nb: u32,
    live: Vec<LiveRefInfo>,
    src: Vec<Src>,
    /// Per base ref: the live refs reading it, with their tombstone set.
    derived: Vec<Vec<(LiveRef, Option<u32>)>>,
    tombs: Vec<HashSet<u32>>,
    /// Add paths no base path has, sorted, unique.
    extra_paths: Vec<String>,
    /// Per live ref: its adds as (path, doc), in overlay order.
    adds: Vec<Vec<(GPath, GDoc)>>,
    add_map: HashMap<(LiveRef, GPath), GDoc>,
    /// Base doc -> its adds, as (live ref, path).
    base_adds: HashMap<u32, Vec<(LiveRef, GPath)>>,
    /// Overlay doc (local id) -> its adds, as (live ref, path).
    ov_adds: Vec<Vec<(LiveRef, GPath)>>,
    ref_rank: Vec<u32>,
    path_rank: OnceLock<Vec<u32>>,
    blob_docs: OnceLock<HashMap<String, GDoc>>,
    /// Per live ref: base docs left only at its tombstoned paths.
    gone: OnceLock<Vec<RoaringBitmap>>,
    /// The generation's manifest copy, checked against the live refs.
    manifest: Option<Arc<Manifest>>,
}

impl Generation {
    /// Resolve `CURRENT` and pin every segment it names, atomically with
    /// respect to GC (design §2.2), reusing live segments from `cache`;
    /// then open the segments. Every file is mapped or read here, never
    /// lazily later. A failed open is an error, never a smaller generation.
    pub fn open_current(dir: &Path, cache: &SegmentCache) -> Result<Generation> {
        let mut reuse: HashMap<String, Arc<Segment>> = HashMap::new();
        let resolved = resolve_current(dir, |rec, name| {
            let key = if Some(name) == segment_name(&rec.base.dir).ok().as_deref() {
                base_key(rec).ok()?
            } else {
                overlay_key(rec, rec.overlay.as_ref()?).ok()?
            };
            let seg = cache.get(&key)?;
            let pin = seg.pin.clone()?;
            reuse.insert(name.to_owned(), seg);
            Some(pin)
        })?;
        let Some(crate::locks::Resolved {
            record: rec,
            mut pins,
            manifest,
        }) = resolved
        else {
            bail!(
                "{} has no CURRENT (an index built before snapshots); open it unpinned",
                dir.display()
            );
        };
        let ov_pin = (pins.len() > 1).then(|| pins.pop()).flatten();
        let base_pin = pins.pop();
        let base_name = segment_name(&rec.base.dir)?;
        let base = match reuse.remove(&base_name) {
            Some(s) => s,
            None => {
                let s = Arc::new(Segment::open_base(dir, &rec, base_pin, &cache.opts)?);
                cache.put(&s);
                s
            }
        };
        let overlay = match &rec.overlay {
            None => None,
            Some(o) => Some(match reuse.remove(&segment_name(&o.dir)?) {
                Some(s) => s,
                None => {
                    let s = Arc::new(Segment::open_overlay(dir, o, &rec, ov_pin, &cache.opts)?);
                    cache.put(&s);
                    s
                }
            }),
        };
        Self::assemble(dir, Some(rec), base, overlay)?.attach_manifest(manifest)
    }

    /// Open whatever generation `dir` holds, **without pins** (writers,
    /// and callers holding the directory's lease for their whole run). An
    /// index without `CURRENT` opens as its base alone. With `fingerprint`,
    /// the generation must answer for that manifest.
    pub fn open(dir: &Path, fingerprint: Option<&str>) -> Result<Generation> {
        Self::open_with(dir, fingerprint, &ReadOptions::default())
    }

    /// [`Generation::open`] reading with `opts` (the skip rules every
    /// segment must have been built under, among others).
    pub fn open_with(
        dir: &Path,
        fingerprint: Option<&str>,
        opts: &ReadOptions,
    ) -> Result<Generation> {
        let Some(rec) = read_record(dir)? else {
            let index = Index::open_with(dir, fingerprint, opts)?;
            let base = Arc::new(Segment {
                name: crate::locks::BASE_IN_PLACE_PIN.to_owned(),
                key: String::new(),
                index: Some(index),
                overlay: None,
                pin: None,
                nav: Mutex::new(None),
            });
            return Self::assemble(dir, None, base, None);
        };
        if let Some(fp) = fingerprint
            && fp != rec.manifest_fingerprint
        {
            bail!(
                "index was built from a different manifest (generation {} answers for \
                 fingerprint {}, not {fp}); update or rebuild it",
                rec.generation,
                rec.manifest_fingerprint
            );
        }
        let base = Arc::new(Segment::open_base(dir, &rec, None, opts)?);
        let overlay = match &rec.overlay {
            None => None,
            Some(o) => Some(Arc::new(Segment::open_overlay(dir, o, &rec, None, opts)?)),
        };
        let manifest = read_manifest_copy(dir, &rec)?;
        Self::assemble(dir, Some(rec), base, overlay)?.attach_manifest(manifest)
    }

    /// Attach the generation's manifest copy after checking it against
    /// the live refs: the same `(repo, ref)` set, and equal root trees
    /// (design §4). The fingerprint was checked when it was read.
    fn attach_manifest(mut self, m: Option<Manifest>) -> Result<Self> {
        let Some(m) = m else { return Ok(self) };
        let mut want: HashMap<(&str, &str), &str> = HashMap::new();
        for r in &m.repos {
            for rf in &r.refs {
                want.insert(
                    (r.repo_id.as_str(), rf.name.as_str()),
                    rf.root_tree.as_str(),
                );
            }
        }
        ensure!(
            want.len() == self.live.len(),
            "the manifest copy's refs differ from the generation's live refs"
        );
        for l in &self.live {
            let t = want
                .get(&(l.repo.as_str(), l.name.as_str()))
                .with_context(|| {
                    format!("live ref {} {} is not in the manifest copy", l.repo, l.name)
                })?;
            if let Some(rt) = &l.root_tree {
                ensure!(
                    rt == t,
                    "live ref {} {}: root tree differs from the manifest copy",
                    l.repo,
                    l.name
                );
            }
        }
        self.manifest = Some(Arc::new(m));
        Ok(self)
    }

    /// The manifest this generation answers for, when the generation
    /// carries a copy (design §4; `None` for records written before).
    pub fn manifest(&self) -> Option<&Manifest> {
        self.manifest.as_deref()
    }

    fn assemble(
        dir: &Path,
        record: Option<SnapshotRecord>,
        base: Arc<Segment>,
        overlay: Option<Arc<Segment>>,
    ) -> Result<Generation> {
        let bix = base
            .index
            .as_ref()
            .context("base segment without an index")?;
        let meta = bix.meta();
        let nb = bix.n_docs();
        let np = u32::try_from(meta.paths.len()).context("path count")?;
        if let Some(rec) = &record {
            // The record's base refs are the base index's ref table, in order.
            let recorded: Vec<(&str, &str)> = rec
                .base
                .repos
                .iter()
                .flat_map(|r| r.refs.iter().map(|f| (r.repo_id.as_str(), f.name.as_str())))
                .collect();
            let indexed: Vec<(&str, &str)> = meta
                .refs
                .iter()
                .map(|r| (meta.repos[r.repo as usize].as_str(), r.name.as_str()))
                .collect();
            ensure!(
                recorded == indexed,
                "CURRENT's base refs differ from the base index's"
            );
            if rec.overlay.is_none() {
                ensure!(
                    rec.manifest_fingerprint == rec.base.manifest_fingerprint,
                    "CURRENT has no overlay but another manifest than its base"
                );
            }
        }
        let n_base_refs = meta.refs.len();
        let mut derived: Vec<Vec<(LiveRef, Option<u32>)>> = vec![Vec::new(); n_base_refs];
        let mut tombs = Vec::new();
        let mut live = Vec::new();
        let mut src = Vec::new();
        let mut raw_adds: Vec<Vec<(&str, GDoc)>> = Vec::new();
        let ov_data = overlay.as_ref().and_then(|o| o.overlay.as_ref());
        let ov_index = overlay.as_ref().and_then(|o| o.index.as_ref());
        let n_ov = ov_index.map_or(0, Index::n_docs);
        nb.checked_add(n_ov).context("doc count overflows u32")?;
        if let Some(oi) = ov_index {
            ensure!(
                oi.scheme() == bix.scheme(),
                "overlay and base use different gram schemes"
            );
            // One snapshot, one set of verdicts (content-rules design §4).
            ensure!(
                oi.content_rules() == bix.content_rules(),
                "overlay and base were built under different skip rules"
            );
        }
        match ov_data {
            None => {
                let base_roots: Vec<Option<String>> = match &record {
                    Some(rec) => rec
                        .base
                        .repos
                        .iter()
                        .flat_map(|r| r.refs.iter().map(|f| Some(f.root_tree.clone())))
                        .collect(),
                    None => vec![None; n_base_refs],
                };
                for (b, r) in meta.refs.iter().enumerate() {
                    let b32 = u32::try_from(b).context("ref count")?;
                    live.push(LiveRefInfo {
                        repo: meta.repos[r.repo as usize].clone(),
                        name: r.name.clone(),
                        root_tree: base_roots[b].clone(),
                        skipped: r.skipped.clone(),
                    });
                    src.push(Src::Base(b32));
                    derived[b].push((b32, None));
                    raw_adds.push(Vec::new());
                }
            }
            Some(data) => {
                let mut seen = HashSet::new();
                for (s, r) in data.refs.iter().enumerate() {
                    let s = u32::try_from(s).context("ref count")?;
                    ensure!(
                        seen.insert((r.repo.as_str(), r.name.as_str())),
                        "overlay lists {} {} twice",
                        r.repo,
                        r.name
                    );
                    let check_base_ref = |b: u32| -> Result<()> {
                        let bm = meta
                            .refs
                            .get(b as usize)
                            .with_context(|| format!("overlay base ref {b} out of range"))?;
                        // Base occurrences never cross repos.
                        ensure!(
                            meta.repos[bm.repo as usize] == r.repo,
                            "overlay ref {} {} reads a base ref of another repo",
                            r.repo,
                            r.name
                        );
                        Ok(())
                    };
                    live.push(LiveRefInfo {
                        repo: r.repo.clone(),
                        name: r.name.clone(),
                        root_tree: Some(r.root_tree.clone()),
                        skipped: r.skipped.clone(),
                    });
                    let mut mine = Vec::new();
                    match &r.source {
                        RefSource::Base { base_ref } => {
                            check_base_ref(*base_ref)?;
                            derived[*base_ref as usize].push((s, None));
                            src.push(Src::Base(*base_ref));
                        }
                        RefSource::Derived {
                            base_ref,
                            tombstones,
                            adds,
                        } => {
                            let mut tomb = None;
                            if let Some(b) = base_ref {
                                check_base_ref(*b)?;
                                let set: HashSet<u32> = tombstones.iter().copied().collect();
                                ensure!(
                                    set.iter().all(|&p| p < np),
                                    "overlay tombstone out of range"
                                );
                                let t = u32::try_from(tombs.len()).context("tombstone sets")?;
                                tombs.push(set);
                                derived[*b as usize].push((s, Some(t)));
                                tomb = Some(t);
                            } else {
                                ensure!(tombstones.is_empty(), "tombstones without a base ref");
                            }
                            src.push(Src::Derived {
                                base: *base_ref,
                                tomb,
                            });
                            for a in adds {
                                let d = match a.doc {
                                    DocRef::Base(d) => {
                                        ensure!(d < nb, "overlay add of unknown base doc {d}");
                                        d
                                    }
                                    DocRef::Overlay(d) => {
                                        ensure!(d < n_ov, "overlay add of unknown overlay doc {d}");
                                        nb + d
                                    }
                                };
                                mine.push((a.path.as_str(), d));
                            }
                        }
                    }
                    raw_adds.push(mine);
                }
            }
        }
        // Add paths: base ids where the string exists, new ids otherwise.
        let mut extra: Vec<&str> = raw_adds
            .iter()
            .flatten()
            .map(|&(p, _)| p)
            .filter(|p| meta.paths.binary_search_by(|x| x.as_str().cmp(p)).is_err())
            .collect();
        extra.sort_unstable();
        extra.dedup();
        let extra_paths: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
        let gpath = |p: &str| -> Result<GPath> {
            Ok(match meta.paths.binary_search_by(|x| x.as_str().cmp(p)) {
                Ok(i) => i as u32,
                Err(_) => {
                    let i = extra_paths
                        .binary_search_by(|x| x.as_str().cmp(p))
                        .ok()
                        .context("add path missing from the path table")?;
                    np.checked_add(u32::try_from(i)?).context("path count")?
                }
            })
        };
        let mut adds = Vec::with_capacity(raw_adds.len());
        let mut add_map = HashMap::new();
        let mut base_adds: HashMap<u32, Vec<(LiveRef, GPath)>> = HashMap::new();
        let mut ov_adds: Vec<Vec<(LiveRef, GPath)>> = vec![Vec::new(); n_ov as usize];
        for (s, list) in raw_adds.iter().enumerate() {
            let s = s as u32;
            let mut mine = Vec::with_capacity(list.len());
            for &(p, d) in list {
                let gp = gpath(p)?;
                ensure!(
                    add_map.insert((s, gp), d).is_none(),
                    "overlay adds {} {} {p} twice",
                    live[s as usize].repo,
                    live[s as usize].name
                );
                if d < nb {
                    base_adds.entry(d).or_default().push((s, gp));
                } else {
                    ov_adds[(d - nb) as usize].push((s, gp));
                }
                mine.push((gp, d));
            }
            adds.push(mine);
        }
        // Skip counts are all or nothing per generation (R114 stage B): a
        // generation where any ref lacks them has none.
        if live.iter().any(|l| l.skipped.is_none()) {
            for l in &mut live {
                l.skipped = None;
            }
        }
        let mut order: Vec<u32> = (0..live.len() as u32).collect();
        order.sort_by(|&a, &b| {
            let (x, y) = (&live[a as usize], &live[b as usize]);
            (x.repo.as_str(), x.name.as_str()).cmp(&(y.repo.as_str(), y.name.as_str()))
        });
        let mut ref_rank = vec![0u32; order.len()];
        for (i, s) in order.into_iter().enumerate() {
            ref_rank[s as usize] = i as u32;
        }
        Ok(Generation {
            dir: dir.to_path_buf(),
            record,
            base,
            overlay,
            nb,
            live,
            src,
            derived,
            tombs,
            extra_paths,
            adds,
            add_map,
            base_adds,
            ov_adds,
            ref_rank,
            path_rank: OnceLock::new(),
            blob_docs: OnceLock::new(),
            gone: OnceLock::new(),
            manifest: None,
        })
    }

    /// The index directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `CURRENT` (`None` for an index without snapshots).
    pub fn record(&self) -> Option<&SnapshotRecord> {
        self.record.as_ref()
    }

    /// The generation number (0 without snapshots).
    pub fn number(&self) -> u64 {
        self.record.as_ref().map_or(0, |r| r.generation)
    }

    /// The fingerprint of the manifest this generation answers for.
    pub fn manifest_fingerprint(&self) -> &str {
        match &self.record {
            Some(r) => &r.manifest_fingerprint,
            None => &self.base_index().meta().manifest_fingerprint,
        }
    }

    /// The base segment.
    pub fn base_segment(&self) -> &Arc<Segment> {
        &self.base
    }

    /// The overlay segment, if any.
    pub fn overlay_segment(&self) -> Option<&Arc<Segment>> {
        self.overlay.as_ref()
    }

    /// The base index.
    pub fn base_index(&self) -> &Index {
        // `assemble` checked that the base has an index.
        self.base.index.as_ref().expect("base segment has an index")
    }

    /// The skip rules the generation was built under (its base's; an
    /// overlay under other rules never assembles).
    pub fn content_rules(&self) -> &lanternfish_core::SkipRules {
        self.base_index().content_rules()
    }

    /// The overlay docs' index, if there are any.
    pub fn overlay_index(&self) -> Option<&Index> {
        self.overlay.as_ref().and_then(|o| o.index.as_ref())
    }

    /// The overlay's ref table, if there is an overlay.
    pub fn overlay_data(&self) -> Option<&OverlayData> {
        self.overlay.as_ref().and_then(|o| o.overlay.as_ref())
    }

    /// The gram scheme (both segments', checked equal at open).
    pub fn scheme(&self) -> &AnyScheme {
        self.base_index().scheme()
    }

    /// Number of docs (base, then overlay).
    pub fn n_docs(&self) -> u32 {
        self.nb + self.overlay_index().map_or(0, Index::n_docs)
    }

    /// Number of base docs (`GDoc`s below it are base docs).
    pub fn n_base_docs(&self) -> u32 {
        self.nb
    }

    /// The live refs.
    pub fn live_refs(&self) -> &[LiveRefInfo] {
        &self.live
    }

    /// Canonical rank of a live ref, by (repo id, name) bytewise.
    pub fn ref_rank(&self, r: LiveRef) -> u32 {
        self.ref_rank[r as usize]
    }

    /// Number of path ids.
    pub fn n_paths(&self) -> u32 {
        (self.base_index().meta().paths.len() + self.extra_paths.len()) as u32
    }

    /// A path id's string.
    pub fn path(&self, p: GPath) -> Result<&str> {
        let paths = &self.base_index().meta().paths;
        let i = p as usize;
        if i < paths.len() {
            Ok(&paths[i])
        } else {
            self.extra_paths
                .get(i - paths.len())
                .map(String::as_str)
                .context("path id out of range")
        }
    }

    /// The id of a path string, if any indexed occurrence has it.
    pub fn path_id(&self, path: &str) -> Option<GPath> {
        let paths = &self.base_index().meta().paths;
        match paths.binary_search_by(|x| x.as_str().cmp(path)) {
            Ok(i) => Some(i as u32),
            Err(_) => self
                .extra_paths
                .binary_search_by(|x| x.as_str().cmp(path))
                .ok()
                .map(|i| (paths.len() + i) as u32),
        }
    }

    /// Canonical rank of a path id, by string bytewise.
    pub fn path_rank(&self, p: GPath) -> Result<u32> {
        let ranks = match self.path_rank.get() {
            Some(r) => r,
            None => {
                let built = self.build_path_ranks()?;
                self.path_rank.get_or_init(|| built)
            }
        };
        ranks
            .get(p as usize)
            .copied()
            .context("path id out of range")
    }

    fn build_path_ranks(&self) -> Result<Vec<u32>> {
        let base = &self.base_index().meta().paths;
        ensure!(
            base.windows(2).all(|w| w[0] < w[1]),
            "base path table is not sorted"
        );
        let n = base.len() + self.extra_paths.len();
        let mut rank = vec![0u32; n];
        let (mut i, mut j, mut r) = (0usize, 0usize, 0u32);
        while i < base.len() || j < self.extra_paths.len() {
            let take_base =
                j == self.extra_paths.len() || (i < base.len() && base[i] < self.extra_paths[j]);
            if take_base {
                rank[i] = r;
                i += 1;
            } else {
                rank[base.len() + j] = r;
                j += 1;
            }
            r += 1;
        }
        Ok(rank)
    }

    /// Plan `hir` on each segment; the candidates are the union (overlay
    /// ids shifted by the base doc count), `None` when either side scans
    /// everything.
    pub fn plan(&self, hir: &regex_syntax::hir::Hir) -> Result<GenPlan> {
        let pb = self.base_index().plan_and_eval(hir)?;
        let po = self
            .overlay_index()
            .map(|ix| ix.plan_and_eval(hir))
            .transpose()?;
        let full_scan = pb.full_scan || po.as_ref().is_some_and(|p| p.full_scan);
        let cands = match (pb.cands, po) {
            (None, _) => None,
            (Some(b), None) => Some(b),
            (Some(_), Some(p)) if p.cands.is_none() => None,
            (Some(mut b), Some(p)) => {
                b.extend(p.cands.unwrap_or_default().into_iter().map(|d| d + self.nb));
                Some(b)
            }
        };
        Ok(GenPlan {
            cands,
            grams: pb.grams,
            full_scan,
        })
    }

    /// A doc's content.
    pub fn content(&self, d: GDoc) -> Result<&[u8]> {
        if d < self.nb {
            self.base_index().content(d)
        } else {
            self.overlay_index()
                .context("doc out of range")?
                .content(d - self.nb)
        }
    }

    /// A doc's content length, without reading or checking the content.
    pub fn content_len(&self, d: GDoc) -> Result<u64> {
        if d < self.nb {
            self.base_index().content_len(d)
        } else {
            self.overlay_index()
                .context("doc out of range")?
                .content_len(d - self.nb)
        }
    }

    /// A doc's blob key (`"sha1:<hex>"`).
    pub fn blob_key(&self, d: GDoc) -> Result<&str> {
        let s = if d < self.nb {
            self.base_index().meta().blobs.get(d as usize)
        } else {
            self.overlay_index()
                .and_then(|ix| ix.meta().blobs.get((d - self.nb) as usize))
        };
        s.map(String::as_str).context("doc out of range")
    }

    /// The doc of a blob key, if the generation indexes that blob.
    pub fn doc_of_blob(&self, key: &str) -> Option<GDoc> {
        self.blob_docs
            .get_or_init(|| {
                let mut m = HashMap::new();
                for (i, b) in self.base_index().meta().blobs.iter().enumerate() {
                    m.insert(b.clone(), i as u32);
                }
                if let Some(ix) = self.overlay_index() {
                    for (i, b) in ix.meta().blobs.iter().enumerate() {
                        m.insert(b.clone(), self.nb + i as u32);
                    }
                }
                m
            })
            .get(key)
            .copied()
    }

    /// The adds that point at doc `d`, as `(LiveRef, GPath)`.
    pub fn adds_of(&self, d: GDoc) -> Result<&[(LiveRef, GPath)]> {
        if d < self.nb {
            Ok(self.base_adds.get(&d).map_or(&[][..], Vec::as_slice))
        } else {
            self.ov_adds
                .get((d - self.nb) as usize)
                .map(Vec::as_slice)
                .context("doc out of range")
        }
    }

    /// An expander from docs to `(LiveRef, GPath)` occurrences. It
    /// memoizes tree placements, so use one for all the docs of a query.
    pub fn expander(&self) -> Result<GenExpander<'_>> {
        Ok(GenExpander {
            g: self,
            ex: self.base_index().expander()?,
            buf: Vec::new(),
        })
    }

    /// The docs of base ref `b`, through its catalog (no path predicate,
    /// so deduplicating by node is exact).
    fn walk(&self, refs: impl IntoIterator<Item = u32>) -> Result<RoaringBitmap> {
        let cat = self.base_index().catalog()?;
        let mut seen = RoaringBitmap::new();
        let mut docs = RoaringBitmap::new();
        let mut stack = Vec::new();
        for r in refs {
            let root = cat.root(r);
            if root != NO_NODE && seen.insert(root) {
                stack.push(root);
            }
        }
        while let Some(n) = stack.pop() {
            for (_, child) in cat.entries(n)? {
                if child & TREE_BIT != 0 {
                    let c = child & !TREE_BIT;
                    if seen.insert(c) {
                        stack.push(c);
                    }
                } else {
                    docs.insert(child);
                }
            }
        }
        Ok(docs)
    }

    /// The base docs that live ref `s` no longer sees: those of its base
    /// ref left only at its tombstoned paths (empty for an unchanged ref
    /// or one without a base ref).
    pub fn gone(&self, s: LiveRef) -> Result<&RoaringBitmap> {
        let all = match self.gone.get() {
            Some(g) => g,
            None => {
                let built = self.build_gone()?;
                self.gone.get_or_init(|| built)
            }
        };
        all.get(s as usize).context("live ref out of range")
    }

    fn build_gone(&self) -> Result<Vec<RoaringBitmap>> {
        self.src
            .iter()
            .map(|src| match *src {
                Src::Derived {
                    base: Some(b),
                    tomb: Some(t),
                } => self.left_only_buried(b, t),
                _ => Ok(RoaringBitmap::new()),
            })
            .collect()
    }

    /// The base ref live ref `s` reads, and its tombstone set.
    pub(crate) fn base_of(&self, s: LiveRef) -> (Option<u32>, Option<u32>) {
        match self.src[s as usize] {
            Src::Base(b) => (Some(b), None),
            Src::Derived { base, tomb } => (base, tomb),
        }
    }

    /// The live refs that read base ref `b`, with their tombstone sets.
    pub(crate) fn readers_of(&self, b: u32) -> &[(LiveRef, Option<u32>)] {
        &self.derived[b as usize]
    }

    /// Whether tombstone set `t` holds base path `p`.
    pub(crate) fn buried(&self, t: u32, p: GPath) -> bool {
        self.tombs[t as usize].contains(&p)
    }

    pub(crate) fn buried_len(&self, t: u32) -> usize {
        self.tombs[t as usize].len()
    }

    pub(crate) fn buried_paths(&self, t: u32) -> impl Iterator<Item = GPath> + '_ {
        self.tombs[t as usize].iter().copied()
    }

    /// What the overlay adds to live ref `s`.
    pub(crate) fn adds_on(&self, s: LiveRef) -> &[(GPath, GDoc)] {
        &self.adds[s as usize]
    }

    /// An add that no update would write.
    #[cfg(test)]
    pub(crate) fn add_for_test(&mut self, s: LiveRef, p: GPath, d: GDoc) {
        self.adds[s as usize].push((p, d));
    }

    /// The docs with at least one occurrence on a live ref in `refs`,
    /// exactly (design §3.3):
    /// - an unchanged ref: its base ref's docs;
    /// - a derived ref with a base ref: those docs minus the ones left
    ///   only at its tombstoned paths ([`Generation::gone`]), plus its
    ///   adds' docs, subtracted per ref before the union;
    /// - a derived ref without one: its adds' docs.
    pub fn docs_of_refs(&self, refs: &RoaringBitmap) -> Result<RoaringBitmap> {
        let mut out = RoaringBitmap::new();
        let mut plain = Vec::new();
        let mut walks: HashMap<u32, RoaringBitmap> = HashMap::new();
        for s in refs {
            let src = *self
                .src
                .get(s as usize)
                .with_context(|| format!("live ref {s} out of range"))?;
            match src {
                Src::Base(b) => plain.push(b),
                Src::Derived { base: Some(b), .. } => {
                    if let std::collections::hash_map::Entry::Vacant(e) = walks.entry(b) {
                        e.insert(self.walk([b])?);
                    }
                    let mut w = walks[&b].clone();
                    w -= self.gone(s)?;
                    out |= w;
                }
                Src::Derived { base: None, .. } => {}
            }
            for &(_, d) in &self.adds[s as usize] {
                out.insert(d);
            }
        }
        out |= self.walk(plain)?;
        Ok(out)
    }

    /// The doc at `path` in base ref `b`'s tree, if indexed there.
    pub(crate) fn base_lookup(&self, b: u32, path: &str) -> Result<Option<u32>> {
        let cat = self.base_index().catalog()?;
        let mut node = cat.root(b);
        if node == NO_NODE || path.is_empty() {
            return Ok(None);
        }
        let segs: Vec<&str> = path.split('/').collect();
        for (i, seg) in segs.iter().enumerate() {
            let last = i + 1 == segs.len();
            let mut next = None;
            for (name, child) in cat.entries(node)? {
                if cat.name(name)? == *seg {
                    next = Some(child);
                    break;
                }
            }
            let Some(child) = next else {
                return Ok(None);
            };
            let is_tree = child & TREE_BIT != 0;
            match (last, is_tree) {
                (true, false) => return Ok(Some(child)),
                (true, true) | (false, false) => return Ok(None),
                (false, true) => node = child & !TREE_BIT,
            }
        }
        bail!("unreachable: path walk ended without a verdict")
    }

    /// The doc at `path` in live ref `r`, if indexed there. `None` means
    /// "not indexed", never "does not exist". Checks the ref's adds first
    /// (a modified path is both tombstoned and added; the add wins), then
    /// its tombstones, then its base ref's catalog.
    pub fn lookup(&self, r: LiveRef, path: &str) -> Result<Option<GDoc>> {
        let src = *self
            .src
            .get(r as usize)
            .with_context(|| format!("live ref {r} out of range"))?;
        let gp = self.path_id(path);
        if let Some(gp) = gp
            && let Some(&d) = self.add_map.get(&(r, gp))
        {
            return Ok(Some(d));
        }
        match src {
            Src::Base(b) => self.base_lookup(b, path),
            Src::Derived { base: None, .. } => Ok(None),
            Src::Derived {
                base: Some(b),
                tomb,
            } => {
                if let (Some(gp), Some(t)) = (gp, tomb)
                    && self.tombs[t as usize].contains(&gp)
                {
                    return Ok(None);
                }
                self.base_lookup(b, path)
            }
        }
    }

    /// Check every segment's content CRC (reads all content).
    pub fn verify_content(&self) -> Result<()> {
        self.base_index().verify_content()?;
        if let Some(ix) = self.overlay_index() {
            ix.verify_content()?;
        }
        Ok(())
    }
}

/// Expands [`GDoc`]s to `(LiveRef, GPath)` occurrences.
#[derive(Debug)]
pub struct GenExpander<'a> {
    g: &'a Generation,
    ex: Expander<'a>,
    buf: Vec<(u32, u32)>,
}

impl GenExpander<'_> {
    /// Append the occurrences of `d` to `out`, sorted by `(LiveRef,
    /// GPath)`:
    /// - a base doc: each base occurrence `(b, p)` goes to every live ref
    ///   that reads base ref `b`, unless `p` is in that ref's tombstones;
    ///   then the adds that point at it;
    /// - an overlay doc: its adds.
    ///
    /// A repeated `(LiveRef, GPath)` is an error (the overlay is
    /// inconsistent), never merged silently.
    pub fn occurrences(&mut self, d: GDoc, out: &mut Vec<(LiveRef, GPath)>) -> Result<()> {
        let (g, from) = (self.g, out.len());
        self.occurrences_as_listed(d, out)?;
        if let Some(w) = out[from..].windows(2).find(|w| w[0] == w[1]) {
            let lr = &g.live[w[0].0 as usize];
            bail!(
                "snapshot lists {} {} {} twice (overlay is inconsistent)",
                lr.repo,
                lr.name,
                g.path(w[0].1)?
            );
        }
        Ok(())
    }

    /// As [`occurrences`](Self::occurrences), with each repeated one as often as
    /// it is listed: for whoever finds out by itself which ref it is of, so that
    /// the other refs that have `d` can be read all the same.
    pub fn occurrences_as_listed(
        &mut self,
        d: GDoc,
        out: &mut Vec<(LiveRef, GPath)>,
    ) -> Result<()> {
        let g = self.g;
        let from = out.len();
        let adds = if d < g.nb {
            self.buf.clear();
            self.ex.occurrences(d, &mut self.buf)?;
            for &(b, p) in &self.buf {
                for &(s, t) in &g.derived[b as usize] {
                    if t.is_some_and(|t| g.tombs[t as usize].contains(&p)) {
                        continue;
                    }
                    out.push((s, p));
                }
            }
            g.base_adds.get(&d).map_or(&[][..], Vec::as_slice)
        } else {
            g.ov_adds
                .get((d - g.nb) as usize)
                .map(Vec::as_slice)
                .context("doc out of range")?
        };
        out.extend_from_slice(adds);
        out[from..].sort_unstable();
        Ok(())
    }
}

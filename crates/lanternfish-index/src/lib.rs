//! Lane **engine**: the P1 spike S1 (strategy §2, P1).
//!
//! - **Documents are unique blobs** ([`lanternfish_core::BlobKey`]); refs are
//!   path → blob manifests enumerated with [`lanternfish_core::walk_manifest`],
//!   which also applies the engine's [`lanternfish_core::SkipRules`].
//! - **Postings** are doc-only, ASCII case-folded trigrams ([`fold`]),
//!   delta-bitpacked in 128-doc blocks with skip entries, or Roaring when
//!   that is smaller; single-doc lists are inlined in the gram table ([`codec`]).
//! - **Gram table** is a sorted, mmapped array searched in place; postings
//!   and content are mmapped too ([`reader`], layout in [`format`]).
//! - **Planner**: a minimal Cox-style analysis of `regex_syntax::Hir`
//!   ([`plan`]); conjunctions intersect rarest first; no usable grams means a
//!   full scan (C7).
//! - **Verification** with `regex::bytes` on [`lanternfish_core::Query::effective_regex`]
//!   (ASCII-only per D3), whose literal prefilters (memchr / Teddy) run over
//!   the raw mmapped content ([`search`]).
//! - **Expansion** blob → (repo, ref, path, line) with the canonical line
//!   split, through a content-addressed tree catalog ([`catalog`], lever
//!   P2.5): refs are root trees, trees are shared across refs and repos, so
//!   an extra ref costs only its changed trees. Repo filters (C10) prune
//!   candidates with per-repo Roaring bitmaps.
//!
//! - **Gram schemes** ([`scheme`]): folded trigrams (format v1), or sparse
//!   n-grams ([`sparse`], lever P2.1, format v2) with a weight table trained
//!   by [`train`]. The reader takes the scheme from the index header.
//!
//! - **Incremental updates** ([`snapshot`], [`update`], lever P2.6-lite):
//!   an immutable base segment plus one overlay of tree-diff tombstones,
//!   added occurrences and never-seen blobs, published atomically through
//!   `CURRENT`; queries merge both. Compaction is a full rebuild.
//!
//! - **Nav sidecars** ([`nav`], docs/design/nav.md §6): with
//!   [`SpikeEngine::with_nav`], every segment gets a `nav.lfnav` of
//!   tree-sitter records beside its index files, written before publish;
//!   `lanternfish.idx` and `content.bin` are byte-identical with nav on or
//!   off.
//!
//! Not in the spike: static rank, ACLs.

pub mod bigram;
pub mod build;
pub mod catalog;
pub mod check;
pub mod codec;
pub mod crc;
pub mod fold;
pub mod format;
pub mod generation;
pub mod limits;
pub mod locks;
pub mod nav;
pub mod places;
pub mod plan;
pub mod reader;
pub mod refusal;
pub mod scheme;
pub mod scip;
pub mod scrub;
pub mod search;
pub mod snapshot;
pub mod sparse;
pub mod spill;
#[cfg(feature = "test-seams")]
pub mod tamper;
pub mod train;
pub mod update;

use std::path::Path;
use std::time::Instant;

use anyhow::Context;
use lanternfish_core::{
    Engine, IndexStats, Manifest, Query, SearchOpts, SearchResult, SkipRules, WalkEvent,
    walk_manifest_with_trees,
};

use scip::publish::{Published, Request, Run};

pub use build::{IndexBuilder, SkipCounts};
pub use reader::Index;
pub use snapshot::Snapshot;

/// Label for every latency number printed on the dev machine (defined in core).
pub use lanternfish_core::NON_GATING_LABEL;

/// Fingerprint of a manifest's content identity: repo ids, ref names and
/// commits (not mirror paths, which are resolved per machine). FNV-1a 64.
pub fn manifest_fingerprint(m: &Manifest) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |b: &[u8]| {
        for &x in b {
            h ^= u64::from(x);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    feed(m.tier.as_bytes());
    for r in &m.repos {
        feed(r.repo_id.as_bytes());
        feed(r.hash_algo.as_str().as_bytes());
        for rf in &r.refs {
            feed(rf.name.as_bytes());
            feed(rf.commit.as_bytes());
            feed(rf.root_tree.as_bytes());
        }
    }
    format!("fnv1a64:{h:016x}")
}

/// `CURRENT` of `dir`, refusing one that exists but cannot be read or
/// decoded: a writer never treats it as absent (it would rebuild in place
/// over a served directory).
pub fn read_current_strict(dir: &Path) -> anyhow::Result<Option<snapshot::SnapshotRecord>> {
    snapshot::read_record(dir).with_context(|| {
        format!(
            "{}: CURRENT exists but cannot be read; refusing to write over it (move the \
             index directory aside to start a fresh one)",
            dir.display()
        )
    })
}

/// The content rules the index in `index_dir` was built under (its current
/// generation's, read from the index metadata; a directory without
/// `CURRENT` is read as an in-place index). Every command that opens or
/// writes over an existing index uses these, never a default (review M3).
pub fn recorded_rules(index_dir: &Path) -> anyhow::Result<SkipRules> {
    let snap = Snapshot::open(index_dir, None)
        .with_context(|| format!("reading the content rules of {}", index_dir.display()))?;
    Ok(snap.as_generation().content_rules().clone())
}

/// Version of the index builder. Bump it with any change to how documents,
/// grams, postings or occurrences are built that could change an answer
/// without changing [`format::FORMAT_VERSION`].
pub const BUILDER_VERSION: &str = "lanternfish-index-2";

/// Provenance recorded in every index ([`build::Meta::build`]) and required
/// on open: the builder version, the fold mode and the fingerprint of the
/// skip rules the index was built under ([`SkipRules::fingerprint`]). The
/// binary header also records the fold mode, and
/// [`format::Header::decode`] rejects any other one; it is repeated here so
/// that one string names the build.
pub fn build_provenance(rules: &SkipRules) -> String {
    format!(
        "{BUILDER_VERSION}|fold={}|skip_rules={}",
        fold::FOLD_MODE_ASCII_LOWER,
        rules.fingerprint()
    )
}

/// [`build_provenance`] for a gram scheme: unchanged for trigrams, and with
/// the scheme id and `weight_table_hash` appended for any other scheme, so
/// an index never reopens under a different scheme or table.
pub fn build_provenance_for(rules: &SkipRules, scheme_id: u32, table_hash: u64) -> String {
    if scheme_id == scheme::SCHEME_TRIGRAM {
        build_provenance(rules)
    } else {
        format!(
            "{}|scheme={scheme_id}|table={table_hash:016x}",
            build_provenance(rules)
        )
    }
}

/// The spike engine (engine name `"lanternfish"`).
///
/// Builds with the scheme it was constructed with ([`SpikeEngine::legacy_d2`]:
/// trigrams); opening and searching always use the scheme recorded in the
/// index.
#[derive(Debug)]
pub struct SpikeEngine {
    scheme: scheme::AnyScheme,
    /// The skip rules builds and updates classify with
    /// ([`SkipRules::LEGACY_D2`] unless [`SpikeEngine::with_rules`]).
    rules: SkipRules,
    /// Memory and size bounds of builds (a memory budget of `None` uses
    /// [`spill::default_memory_budget`]).
    opts: limits::BuildOpts,
    /// Nav sidecars to build (`None`: none, exactly as before nav).
    nav: Option<nav::NavBuild>,
    index: Option<Snapshot>,
}

impl SpikeEngine {
    /// A new, unindexed trigram engine under [`SkipRules::LEGACY_D2`]
    /// (1 MiB): the frozen evaluation rules, not the daemon's 2 MiB
    /// default. Named so that no call site reads as "the default"; give
    /// other rules with [`SpikeEngine::with_rules`].
    pub fn legacy_d2() -> Self {
        Self::with_scheme(scheme::AnyScheme::Trigram, SkipRules::LEGACY_D2)
    }

    /// A new, unindexed engine that builds with `scheme` and classifies
    /// under `rules`.
    pub fn with_scheme(scheme: scheme::AnyScheme, rules: SkipRules) -> Self {
        SpikeEngine {
            scheme,
            rules,
            opts: limits::BuildOpts::default(),
            nav: None,
            index: None,
        }
    }

    /// Classify with `rules` in every `index`, `update` and `compact`.
    pub fn with_rules(mut self, rules: SkipRules) -> Self {
        self.rules = rules;
        self
    }

    /// The skip rules builds and updates classify with.
    pub fn rules(&self) -> &SkipRules {
        &self.rules
    }

    /// Build nav sidecars with every `index`, `update` and `compact`
    /// (docs/design/nav.md §6.3).
    pub fn with_nav(mut self, nav: nav::NavBuild) -> Self {
        self.nav = Some(nav);
        self
    }

    /// The nav build, if any.
    pub fn nav_build(&self) -> Option<&nav::NavBuild> {
        self.nav.as_ref()
    }

    /// Bound the postings held in RAM during a build to about `bytes`
    /// (the rest is spilled to disk; the index is the same).
    pub fn with_memory_budget(mut self, bytes: usize) -> Self {
        self.opts.memory_budget = Some(bytes);
        self
    }

    /// Bound what builds and updates take from repositories
    /// ([`limits`]).
    pub fn with_limits(mut self, limits: limits::IndexLimits) -> Self {
        self.opts.limits = limits;
        self
    }

    /// The scheme new builds use.
    pub fn build_scheme(&self) -> &scheme::AnyScheme {
        &self.scheme
    }

    /// The open index's base segment, if any (the whole index unless it
    /// has been updated incrementally; see [`SpikeEngine::snapshot`]).
    pub fn index_handle(&self) -> Option<&Index> {
        self.index.as_ref().map(Snapshot::base)
    }

    /// The open snapshot (base and overlay), if any.
    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.index.as_ref()
    }

    /// Open whatever generation `index_dir` currently holds, without a
    /// manifest check (crash-recovery inspection).
    pub fn open_current(&mut self, index_dir: &Path) -> anyhow::Result<&Snapshot> {
        self.index = None;
        Ok(self
            .index
            .insert(Snapshot::open_with_rules(index_dir, None, &self.rules)?))
    }

    /// Rebuild `manifest` from scratch over the snapshot in `index_dir`,
    /// which must have `CURRENT`: a new base segment, published atomically
    /// with the publish lock taken only around publish and GC, so readers
    /// keep resolving and serving the old generation for the whole build
    /// (design `serving-incremental.md` §2.3). The caller must **not** hold
    /// the directory's data-root lease. This is `lanternfish index` on a
    /// directory that already has a generation, next to a serving daemon.
    pub fn rebuild(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<IndexStats> {
        let rebuilt = self.rebuild_with_scip(manifest, index_dir, None);
        rebuilt.map(|(stats, _)| stats)
    }

    /// [`SpikeEngine::rebuild`] with precise data, as
    /// [`update::update_with_scip`].
    pub fn rebuild_with_scip(
        &mut self,
        manifest: &Manifest,
        index_dir: &Path,
        scip: Option<Request<'_>>,
    ) -> anyhow::Result<(IndexStats, Published)> {
        self.index = None;
        let _writer = locks::writer_lock(index_dir, "lanternfish index")?;
        self.rebuild_locked(manifest, index_dir, scip, locks::PublishMode::Acquire)
    }

    /// [`SpikeEngine::rebuild`] under the writer lock, with the publish lock
    /// held as `mode` says.
    fn rebuild_locked(
        &mut self,
        manifest: &Manifest,
        index_dir: &Path,
        scip: Option<Request<'_>>,
        mode: locks::PublishMode,
    ) -> anyhow::Result<(IndexStats, Published)> {
        read_current_strict(index_dir)?.with_context(|| {
            format!(
                "{} has no CURRENT; build it with `lanternfish index` first",
                index_dir.display()
            )
        })?;
        let nav = self.nav.as_ref();
        let made = update::rebuild_into_segment(
            index_dir,
            manifest,
            &self.scheme,
            &self.rules,
            &self.opts,
            update::Sidecars { nav, scip },
            mode,
        )?;
        self.index = Some(Snapshot::open_with_rules(
            index_dir,
            Some(&manifest_fingerprint(manifest)),
            &self.rules,
        )?);
        Ok(made)
    }

    /// Compact the index in `index_dir`, which must answer for `manifest`:
    /// a full rebuild into a new base segment, published atomically
    /// ([`update::compact`]).
    pub fn compact(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<IndexStats> {
        self.index = None;
        let stats = update::compact_within(
            index_dir,
            manifest,
            &self.rules,
            &self.opts,
            self.nav.as_ref(),
        )?;
        self.index = Some(Snapshot::open_with_rules(
            index_dir,
            Some(&manifest_fingerprint(manifest)),
            &self.rules,
        )?);
        Ok(stats)
    }

    /// Build `manifest` into `index_dir`. The caller holds the directory's
    /// exclusive data-root lease (the publish lock) for the whole call
    /// ([`locks::PublishMode::CallerHeld`]); a caller that does not, on a
    /// directory with `CURRENT`, uses [`SpikeEngine::rebuild`].
    ///
    /// - Without `CURRENT` (a fresh or pre-snapshot directory): an in-place
    ///   build of `.`, published as the first generation.
    /// - With `CURRENT`: a new base segment, published atomically
    ///   ([`SpikeEngine::rebuild`]'s path, design `serving-incremental.md`
    ///   §2.3). `CURRENT` is never removed, so a reader always finds the
    ///   old generation or the new one.
    ///
    /// A `CURRENT` that cannot be read is an error, never "no CURRENT": it
    /// is never deleted or rebuilt over.
    ///
    /// `scip` is the precise data to publish with it, as in
    /// [`update::update_with_scip`]. Nothing of it waits for another that has
    /// the staging directory, as the caller holds the publish lock.
    pub fn index_with_scip(
        &mut self,
        manifest: &Manifest,
        index_dir: &Path,
        scip: Option<Request<'_>>,
    ) -> anyhow::Result<(IndexStats, Published)> {
        self.index = None;
        std::fs::create_dir_all(index_dir)
            .with_context(|| format!("creating {}", index_dir.display()))?;
        let _writer = locks::writer_lock(index_dir, "lanternfish index")?;
        if read_current_strict(index_dir)?.is_some() {
            return self.rebuild_locked(manifest, index_dir, scip, locks::PublishMode::CallerHeld);
        }
        // The in-place build rewrites `.`: refuse while a reader pins the
        // in-place base (a pre-snapshot directory served unpinned cannot
        // be pinned; an interrupted first build left no CURRENT, so no
        // reader can have pinned it), and hold its pin exclusive until
        // the new base is published.
        let inplace_pin = if [format::INDEX_FILE, format::CONTENT_FILE]
            .iter()
            .any(|f| index_dir.join(f).exists())
        {
            let pin = locks::pin_path(index_dir, locks::BASE_IN_PLACE_PIN);
            Some(
                lanternfish_core::Lease::exclusive(&pin, "lanternfish index: rewriting in place")
                    .map_err(anyhow::Error::new)
                    .context("a reader pins the in-place base; rebuild refused")?,
            )
        } else {
            None
        };
        // A `CURRENT.tmp` a killed first build left behind names nothing.
        let tmp = index_dir.join(format!("{}.tmp", snapshot::CURRENT_FILE));
        if tmp.exists() {
            std::fs::remove_file(&tmp).with_context(|| format!("removing {}", tmp.display()))?;
        }
        // Never pair an old nav file with the new index (nav on or off):
        // the binding would also refuse it (design §6.3). Nor an old SCIP
        // table and its prepared files.
        nav::remove_files(index_dir)?;
        scip::table::remove_files(index_dir)?;
        scip::publish::clean_staging(index_dir);
        let mut scip = Run::begin(index_dir, scip, locks::PublishMode::CallerHeld);
        update::test_fault("index_inplace_start");
        let mut stats = build_any(&self.scheme, &self.rules, manifest, index_dir, &self.opts)?;
        if let Some(nb) = &self.nav {
            // A first build: an infrastructure failure publishes without
            // nav (O20); nothing flips, nav was never available.
            let fp = manifest_fingerprint(manifest);
            let report = nav::build_base(nb, index_dir, &fp, &nav::Reuse::default(), false)?;
            stats.extra.insert("nav".into(), report);
        }
        let base = index_dir.join(snapshot::BASE_IN_PLACE);
        scip.put(&scip::table::Segment::base(&base), None);
        update::fsync_index_dir(index_dir)?;
        update::test_fault("index_inplace_built");
        // Never reuse a number, even after an interrupted build.
        let generation = snapshot::next_generation(index_dir, None)?;
        let rec = snapshot::SnapshotRecord {
            format: snapshot::SNAPSHOT_FORMAT.to_owned(),
            generation,
            manifest_fingerprint: manifest_fingerprint(manifest),
            tier: manifest.tier.clone(),
            base: snapshot::BaseRecord::from_manifest(snapshot::BASE_IN_PLACE, manifest),
            overlay: None,
            manifest: Some(snapshot::write_manifest_copy(
                index_dir, generation, manifest,
            )?),
        };
        let mode = locks::PublishMode::CallerHeld;
        let (_, published) = update::publish_with_scip(index_dir, None, &rec, mode, scip)?;
        if let Some(pin) = inplace_pin {
            // As GC does: unlink while held (pin files are opened only under
            // the publish lock, which the caller holds exclusive).
            let lock = pin.lock_file().to_path_buf();
            if let Err(e) = std::fs::remove_file(&lock)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e).with_context(|| format!("removing {}", lock.display()));
            }
        }
        self.index = Some(Snapshot::open_with_rules(
            index_dir,
            Some(&manifest_fingerprint(manifest)),
            &self.rules,
        )?);
        Ok((stats, published))
    }
}

impl Engine for SpikeEngine {
    fn name(&self) -> &str {
        "lanternfish"
    }

    fn content_rules(&self) -> Option<&SkipRules> {
        Some(&self.rules)
    }

    /// [`SpikeEngine::index_with_scip`] without precise data.
    fn index(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<IndexStats> {
        let built = self.index_with_scip(manifest, index_dir, None);
        built.map(|(stats, _)| stats)
    }

    fn open(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<()> {
        self.index = None;
        self.index = Some(Snapshot::open_with_rules(
            index_dir,
            Some(&manifest_fingerprint(manifest)),
            &self.rules,
        )?);
        Ok(())
    }

    /// Incremental: see [`update::update`]. An index without `CURRENT`
    /// (built before snapshots) is rebuilt.
    fn update(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<IndexStats> {
        self.index = None;
        let Some(stats) = update::update_within(
            index_dir,
            manifest,
            &self.rules,
            &self.opts,
            self.nav.as_ref(),
        )?
        else {
            let mut stats = self.index(manifest, index_dir)?;
            stats
                .extra
                .insert("incremental".into(), serde_json::json!(false));
            return Ok(stats);
        };
        self.index = Some(Snapshot::open_with_rules(
            index_dir,
            Some(&manifest_fingerprint(manifest)),
            &self.rules,
        )?);
        Ok(stats)
    }

    fn search(&self, query: &Query, opts: &SearchOpts) -> anyhow::Result<SearchResult> {
        self.index
            .as_ref()
            .context("lanternfish: no index loaded (call index or open first)")?
            .search(query, opts)
    }

    fn search_stream(
        &self,
        query: &Query,
        opts: &SearchOpts,
        sink: &mut dyn lanternfish_core::HitSink,
    ) -> anyhow::Result<SearchResult> {
        self.index
            .as_ref()
            .context("lanternfish: no index loaded (call index or open first)")?
            .search_stream(query, opts, sink)
    }
}

/// Size and cost report of an index's tree catalog (strategy P2.5): section
/// bytes, counts, the marginal bytes of every extra ref against its per-ref
/// bytes, the flat (format 3/4) layout's bytes for comparison, and
/// expansion timings (non-gating on the dev box).
pub fn catalog_stats(idx: &Index) -> anyhow::Result<serde_json::Value> {
    use format::SectionKind as K;
    let meta = idx.meta();
    let t = Instant::now();
    let cat = idx.catalog()?;
    let upward_secs = t.elapsed().as_secs_f64();
    let mut sections = serde_json::Map::new();
    let mut catalog_section_bytes = 0u64;
    for (name, k) in [
        ("node_index", K::CatNodeIndex),
        ("entries", K::CatEntries),
        ("node_keys", K::CatNodeKeys),
        ("names", K::CatNames),
        ("dirs", K::CatDirs),
        ("files", K::CatFiles),
        ("ref_roots", K::CatRefRoots),
    ] {
        let n = idx.section_len(k)?;
        catalog_section_bytes += n;
        sections.insert(name.into(), serde_json::json!(n));
    }
    let refs_json = serde_json::to_vec(&meta.refs)?.len() as u64;
    let paths_json = serde_json::to_vec(&meta.paths)?.len() as u64;
    let catalog_bytes = catalog_section_bytes + refs_json + paths_json;
    let content_bytes = idx.section_len(K::Content)?;
    let ref_repo: Vec<u32> = meta.refs.iter().map(|r| r.repo).collect();
    let mut content_len = Vec::with_capacity(idx.n_docs() as usize);
    for d in 0..idx.n_docs() {
        content_len.push(idx.content_len(d)?);
    }
    let costs = catalog::ref_costs(
        &cat,
        &ref_repo,
        |r| serde_json::to_vec(&meta.refs[r as usize]).map_or(0, |v| v.len() as u64 + 1),
        |d| content_len[d as usize],
        |p| meta.paths[p as usize].len() as u64,
    )?;
    let occurrences: u64 = costs.iter().map(|c| c.occurrences).sum();
    // The flat layout: 8 bytes per occurrence, an 8-byte offset per doc
    // (plus one), and the same ref and path metadata.
    let flat_bytes = 8 * occurrences + 8 * (u64::from(idx.n_docs()) + 1) + refs_json + paths_json;
    let pct = |num: u64, den: u64| {
        if den == 0 {
            f64::NAN
        } else {
            100.0 * num as f64 / den as f64
        }
    };
    let extra: Vec<&catalog::RefCost> = costs
        .iter()
        .filter(|c| !c.first_of_repo && c.per_ref_bytes > 0)
        .collect();
    let dist = |f: &dyn Fn(&catalog::RefCost) -> f64| {
        let mut v: Vec<f64> = extra.iter().map(|c| f(c)).collect();
        v.sort_by(f64::total_cmp);
        let q = |p: f64| {
            if v.is_empty() {
                f64::NAN
            } else {
                v[((v.len() - 1) as f64 * p).round() as usize]
            }
        };
        serde_json::json!({
            "median_pct": q(0.5),
            "p90_pct": q(0.9),
            "p99_pct": q(0.99),
            "max_pct": q(1.0),
            "mean_pct": if v.is_empty() { f64::NAN } else { v.iter().sum::<f64>() / v.len() as f64 },
            "over_1pct": v.iter().filter(|x| **x > 1.0).count(),
        })
    };
    let cat_ratio = |c: &catalog::RefCost| pct(c.catalog_bytes, c.per_ref_bytes);
    let flat_ratio = |c: &catalog::RefCost| pct(c.flat_bytes, c.per_ref_bytes);
    let extra_cat: u64 = extra.iter().map(|c| c.catalog_bytes).sum();
    let extra_flat: u64 = extra.iter().map(|c| c.flat_bytes).sum();
    let extra_per_ref: u64 = extra.iter().map(|c| c.per_ref_bytes).sum();
    let worst: Vec<serde_json::Value> = {
        let mut w: Vec<&&catalog::RefCost> = extra.iter().collect();
        w.sort_by(|a, b| cat_ratio(b).total_cmp(&cat_ratio(a)));
        w.iter()
            .take(10)
            .map(|c| {
                let r = &meta.refs[c.ref_idx as usize];
                serde_json::json!({
                    "repo": meta.repos[r.repo as usize],
                    "ref": r.name,
                    "pct": cat_ratio(c),
                    "catalog_bytes": c.catalog_bytes,
                    "per_ref_bytes": c.per_ref_bytes,
                    "new_nodes": c.new_nodes,
                })
            })
            .collect()
    };

    // Expansion: every doc through one expander (memo shared), then cold
    // single-doc expansions of a doc sample, each with a fresh expander.
    let t = Instant::now();
    let mut ex = idx.expander()?;
    let mut buf = Vec::new();
    let mut expanded = 0u64;
    for d in 0..idx.n_docs() {
        buf.clear();
        ex.occurrences(d, &mut buf)?;
        expanded += buf.len() as u64;
    }
    let all_secs = t.elapsed().as_secs_f64();
    drop(ex);
    let n = idx.n_docs();
    let step = (n / 1000).max(1);
    let mut cold: Vec<f64> = Vec::new();
    let mut d = 0;
    while d < n {
        let t = Instant::now();
        let mut ex = idx.expander()?;
        buf.clear();
        ex.occurrences(d, &mut buf)?;
        cold.push(t.elapsed().as_secs_f64() * 1e6);
        d += step;
    }
    cold.sort_by(f64::total_cmp);
    let cq = |p: f64| {
        if cold.is_empty() {
            f64::NAN
        } else {
            cold[((cold.len() - 1) as f64 * p).round() as usize]
        }
    };
    Ok(serde_json::json!({
        "tier": meta.tier,
        "repos": meta.repos.len(),
        "refs": meta.refs.len(),
        "refs_with_nothing_indexed": costs.iter().filter(|c| c.occurrences == 0).count(),
        "docs": idx.n_docs(),
        "occurrences": occurrences,
        "nodes": cat.n_nodes(),
        "paths": meta.paths.len(),
        "sections": sections,
        "refs_json_bytes": refs_json,
        "paths_json_bytes": paths_json,
        "catalog_bytes": catalog_bytes,
        "flat_occurrence_bytes": flat_bytes,
        "content_bytes": content_bytes,
        "catalog_pct_of_unique_content": pct(catalog_bytes, content_bytes),
        "flat_pct_of_unique_content": pct(flat_bytes, content_bytes),
        "extra_refs": {
            "count": extra.len(),
            "catalog_bytes": extra_cat,
            "flat_bytes": extra_flat,
            "per_ref_bytes": extra_per_ref,
            "catalog_pct_of_per_ref": dist(&cat_ratio),
            "flat_pct_of_per_ref": dist(&flat_ratio),
            "worst_catalog": worst,
        },
        "expansion": {
            "label": NON_GATING_LABEL,
            "upward_build_secs": upward_secs,
            "all_docs_secs": all_secs,
            "all_docs_occurrences": expanded,
            "occurrences_per_sec": expanded as f64 / all_secs.max(1e-9),
            "cold_single_doc_us": {"samples": cold.len(), "p50": cq(0.5), "p99": cq(0.99), "max": cq(1.0)},
        },
    }))
}

/// Build an index of `manifest` into `index_dir` with any scheme.
pub(crate) fn build_any(
    scheme: &scheme::AnyScheme,
    rules: &SkipRules,
    manifest: &Manifest,
    index_dir: &Path,
    opts: &limits::BuildOpts,
) -> anyhow::Result<IndexStats> {
    match scheme.clone() {
        scheme::AnyScheme::Trigram => {
            build_with(scheme::TrigramScheme, rules, manifest, index_dir, opts)
        }
        scheme::AnyScheme::Sparse(s) => build_with(s, rules, manifest, index_dir, opts),
    }
}

/// Build an index of `manifest` into `index_dir` with `scheme`.
fn build_with<S: scheme::GramScheme>(
    scheme: S,
    rules: &SkipRules,
    manifest: &Manifest,
    index_dir: &Path,
    opts: &limits::BuildOpts,
) -> anyhow::Result<IndexStats> {
    let started = Instant::now();
    let describe = format!(
        "scheme_id={} max_gram_len={} table_hash={:016x}",
        scheme.scheme_id(),
        scheme.max_gram_len(),
        scheme.table_hash()
    );
    // Before anything is read: a repository over its bounds costs no build.
    let mut clock = limits::BuildClock::default();
    for r in &manifest.repos {
        let git = lanternfish_core::GitRepo::open(&r.mirror_path)?;
        clock.check_repo(&git, r, &opts.limits)?;
    }
    let mut b = IndexBuilder::with_scheme(index_dir, scheme, rules.clone())?;
    if let Some(bytes) = opts.memory_budget {
        b.set_memory_budget(bytes)?;
    }
    b.record_skip_counts()?;
    for r in &manifest.repos {
        b.add_repo(&r.repo_id);
    }
    // TODO: gram extraction runs inline in the (sequential) walk; move it to
    // a rayon pipeline behind the blob reader.
    // TODO: the walk lists every ref in full (`ls-tree -r -t`), so build
    // time still grows with refs x paths even though the catalog does not;
    // walk tree objects and skip subtrees already in the catalog (P2.5
    // update cost: O(changed trees) per ref).
    // The repository being read and when its time ends; the one that ran
    // out of it (the walk makes a text of a visitor's error).
    let mut now: Option<(&lanternfish_core::RepoEntry, Instant)> = None;
    let mut late = None;
    let walk = walk_manifest_with_trees(manifest, rules, |ev| {
        if let WalkEvent::Ref { repo, .. } = &ev
            && now.is_none_or(|(r, _)| r.repo_id != repo.repo_id)
        {
            let repo = manifest.repos.iter().find(|r| r.repo_id == repo.repo_id);
            now = repo.map(|r| (r, clock.until(r, &opts.limits)));
        }
        if let Some((repo, until)) = now
            && Instant::now() >= until
        {
            late = Some(repo);
            anyhow::bail!("a repository took too long");
        }
        match ev {
            WalkEvent::Ref { repo, rf } => {
                b.begin_ref(&repo.repo_id, &rf.name, repo.hash_algo, &rf.root_tree)
            }
            WalkEvent::Tree { path, oid } => b.add_tree(path, oid),
            WalkEvent::Entry(item) => {
                if let Some(content) = item.content {
                    b.add_doc(&item.occ.blob, content)?;
                }
                if let Some(r) = item.verdict.reason() {
                    b.count_skip(r)?;
                }
                let key = item.verdict.is_indexed().then_some(&item.occ.blob);
                b.add_entry(item.raw_path, key)
            }
        }
    });
    if let Some(repo) = late {
        return Err(limits::too_long(repo).into());
    }
    let walk = walk.context("walking manifest")?;
    let fp = manifest_fingerprint(manifest);
    let out = b.finish(&fp, &manifest.tier)?;
    let mut extra = std::collections::BTreeMap::new();
    extra.insert(
        "index_bytes_note".into(),
        serde_json::json!("lanternfish.idx only; content.bin excluded"),
    );
    extra.insert(
        "content_file_bytes".into(),
        serde_json::json!(out.content_bytes),
    );
    extra.insert(
        "postings_bytes".into(),
        serde_json::json!(out.postings_bytes),
    );
    extra.insert(
        "gram_table_bytes".into(),
        serde_json::json!(out.gram_table_bytes),
    );
    extra.insert("grams".into(), serde_json::json!(out.grams));
    extra.insert("roaring_lists".into(), serde_json::json!(out.roaring_lists));
    extra.insert("block_lists".into(), serde_json::json!(out.block_lists));
    extra.insert("inline_lists".into(), serde_json::json!(out.inline_lists));
    extra.insert("gram_scheme".into(), serde_json::json!(describe));
    extra.insert("spill_runs".into(), serde_json::json!(out.spill.runs));
    extra.insert(
        "spill_merged_runs".into(),
        serde_json::json!(out.spill.merged_runs),
    );
    extra.insert(
        "spill_bytes".into(),
        serde_json::json!(out.spill.spilled_bytes),
    );
    extra.insert("postings_pairs".into(), serde_json::json!(out.spill.pairs));
    extra.insert("catalog_nodes".into(), serde_json::json!(out.catalog_nodes));
    extra.insert(
        "catalog_entries".into(),
        serde_json::json!(out.catalog_entries),
    );
    extra.insert("catalog_dirs".into(), serde_json::json!(out.catalog_dirs));
    extra.insert("catalog_bytes".into(), serde_json::json!(out.catalog_bytes));
    extra.insert(
        "catalog_occurrences".into(),
        serde_json::json!(out.occurrences),
    );
    Ok(IndexStats {
        elapsed: started.elapsed(),
        repos: walk.repos,
        refs: walk.refs,
        occurrences: walk.occurrences,
        indexed_occurrences: walk.indexed_occurrences,
        unique_blobs: walk.unique_blobs,
        content_bytes: walk.content_bytes,
        index_bytes: out.index_bytes,
        skipped: walk.skipped,
        extra,
    })
}

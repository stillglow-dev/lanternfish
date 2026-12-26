//! The index seam (design §5.1): [`IndexSnapshot`] is one immutable,
//! published state of the index; [`SnapshotSource`] says which one is
//! current. [`SpikeSnapshot`] adapts one generation of the spike index
//! (base plus optional overlay, through `lanternfish_index`'s
//! `Generation`), built only from its public API. [`StaticSource`] serves
//! one pinned generation for the server's life; [`CurrentSource`] follows
//! `CURRENT` on [`GenerationSource::refresh`] (design
//! `serving-incremental.md` §5).
//!
//! This is the only module that names `lanternfish_index`. The catalog /
//! incremental work plugs in by implementing [`SnapshotSource`] (and, when
//! the format changes, [`IndexSnapshot`]); nothing else in the server
//! changes.
//!
//! **Pre-ACL values never leave the core.** Candidate sets, doc ids, ref and
//! path ids and ranks are internal: the core intersects them with the
//! principal's view before anything is counted, ordered or returned.

use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::{BlobKey, HashAlgo, Lease, Manifest, Query, SkipRules};
use lanternfish_index::generation::{GenExpander, Generation, SegmentCache};
pub use lanternfish_index::nav::NavLookup;
use lanternfish_index::nav::NavState;
use lanternfish_index::reader::ContentVerify;
use lanternfish_index::scheme::{AnyScheme, GramScheme};
use lanternfish_index::search::Verifier;
use lanternfish_index::sparse::{SparseScheme, WeightTable};
pub use lanternfish_nav::Grammar;
use roaring::RoaringBitmap;

/// A document: one unique blob in a snapshot. Internal; never serialized.
pub type DocId = u32;

/// One repo of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    /// Manifest `repo_id`.
    pub id: String,
    /// The default branch's ref id, if the snapshot has that ref.
    pub default_ref: Option<u32>,
    /// Object-hash algorithm.
    pub algo: HashAlgo,
    /// Bare mirror directory (for git reads; never in a response).
    pub mirror: PathBuf,
    /// This repo's ref ids, sorted by name.
    pub refs: Vec<u32>,
}

/// One ref of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefInfo {
    /// Index into [`IndexSnapshot::repos`].
    pub repo: u32,
    /// Full ref name.
    pub name: String,
    /// The pinned (peeled) commit.
    pub commit: String,
    /// The pinned commit's root tree.
    pub root_tree: String,
}

/// One `(ref, path)` occurrence of a doc. Internal ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Occ {
    /// Ref id.
    pub ref_id: u32,
    /// Path id (see [`IndexSnapshot::path`]).
    pub path_id: u32,
}

/// Finds the matching lines of a document, under the core line semantics
/// (contracts §3): 1-based line numbers and the byte range of each line.
pub trait LineMatcher: Send + Sync + fmt::Debug {
    /// Append every matching line of `content`, ascending.
    fn matching_lines(&self, content: &[u8], out: &mut Vec<(u64, Range<usize>)>);

    /// [`LineMatcher::matching_lines`], consulting `stop` as it goes.
    /// `false`: stopped, and `out` holds only part of the answer (the
    /// caller discards it). The default consults `stop` once, before the
    /// whole document.
    fn matching_lines_until(
        &self,
        content: &[u8],
        out: &mut Vec<(u64, Range<usize>)>,
        stop: &dyn Fn() -> bool,
    ) -> bool {
        if stop() {
            return false;
        }
        self.matching_lines(content, out);
        true
    }

    /// Whether [`LineMatcher::match_spans`] reports spans (lane
    /// `list-tree-cursor`, web-ui.md Q5). The default is `false`, and a
    /// search that asks for spans on such a matcher is refused for the
    /// whole answer before any document is read (`Ctx::run_spans`), as an
    /// alt backend refuses it: never an answer without them.
    fn reports_spans(&self) -> bool {
        false
    }

    /// Append the byte ranges of the matches in `line`, one matching line
    /// without its `\n`, ascending: the matches of the regex that
    /// verified the line, so a client can mark them without searching
    /// again (lane `list-tree-cursor`, web-ui.md Q5). Matches that start
    /// at or past `limit` may be left out (the caller shows none of them:
    /// `core::line_texts`). `false`: this matcher does not report spans
    /// (the default, with [`LineMatcher::reports_spans`] `false`); a
    /// matcher that reports spans returning `false` is an internal error.
    fn match_spans(&self, line: &[u8], limit: usize, out: &mut Vec<Range<usize>>) -> bool {
        let _ = (line, limit, out);
        false
    }
}

/// A compiled query against one snapshot.
#[derive(Debug)]
pub struct Plan {
    /// Pre-ACL candidate docs (`None` = all). **Internal**: never counted,
    /// logged per principal or budgeted before the ACL intersection.
    pub cands: Option<Vec<DocId>>,
    /// The verifier.
    pub matcher: Box<dyn LineMatcher>,
    /// Gram leaves in the plan (computed from the query alone).
    pub grams: usize,
    /// The plan is a full scan.
    pub full_scan: bool,
}

/// Expands docs to occurrences. One per query: implementations memoize.
pub trait OccExpander {
    /// Append every occurrence of `doc` (all refs; the core filters).
    fn occurrences(&mut self, doc: DocId, out: &mut Vec<Occ>) -> Result<()>;
}

/// A place of a doc: where it stands.
pub type Place = (Occ, DocId);

/// The places of a set of docs on a set of refs, and of no other ref
/// ([`IndexSnapshot::places`]).
pub trait Places {
    /// The next place, in canonical order ([`IndexSnapshot::group_order_key`]).
    fn next(&mut self) -> Result<Option<Place>>;
    /// The refs with more places than [`Places::next`] gave so far, in
    /// canonical order.
    fn rest(&mut self) -> Result<Vec<u32>>;
    /// Every place of one of the docs, in no particular order, until `f`
    /// answers false (then so does this).
    fn of_doc(&mut self, doc: DocId, f: &mut dyn FnMut(Occ) -> Result<bool>) -> Result<bool>;
}

/// [`IndexSnapshot::places`] made of [`IndexSnapshot::expander`]: it holds
/// every place, so it is for the small snapshots of tests.
struct HeldPlaces {
    /// Canonical order.
    all: Vec<Place>,
    at: usize,
}

impl Places for HeldPlaces {
    fn next(&mut self) -> Result<Option<Place>> {
        let p = self.all.get(self.at).copied();
        self.at += usize::from(p.is_some());
        Ok(p)
    }

    fn rest(&mut self) -> Result<Vec<u32>> {
        let mut v: Vec<u32> = self.all[self.at..].iter().map(|(o, _)| o.ref_id).collect();
        v.dedup();
        Ok(v)
    }

    fn of_doc(&mut self, doc: DocId, f: &mut dyn FnMut(Occ) -> Result<bool>) -> Result<bool> {
        for (o, d) in &self.all {
            if *d == doc && !f(*o)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// One immutable, published state of the index. Holding an `Arc` pins it
/// (its mmaps stay valid). See the module docs.
pub trait IndexSnapshot: Send + Sync + fmt::Debug + 'static {
    /// Internal generation. Moves on any publish. **Never exposed** (the
    /// response carries the view generation instead, design §7.2).
    fn internal_generation(&self) -> u64;
    /// The skip rules this snapshot was built under. Everything that
    /// classifies or discloses on its behalf (tree listings, `read_file`,
    /// compare, claims) uses these, never the process configuration, so a
    /// path the snapshot did not index is never called searchable
    /// (docs/design/content-rules.md §4).
    fn content_rules(&self) -> &SkipRules;
    /// Repos, by repo id.
    fn repos(&self) -> &[RepoInfo];
    /// Refs, by ref id.
    fn refs(&self) -> &[RefInfo];
    /// The repo with this exact `repo_id`.
    fn repo_by_id(&self, id: &str) -> Option<u32>;
    /// The ref of `repo` with this exact full name.
    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32>;

    /// Plan and compile a validated query.
    fn plan(&self, q: &Query) -> Result<Plan>;
    /// VB: the docs with at least one occurrence on one of `refs`.
    fn docs_of_refs(&self, refs: &RoaringBitmap) -> Result<Arc<RoaringBitmap>>;
    /// Raw content of a doc.
    fn content(&self, doc: DocId) -> Result<&[u8]>;
    /// A doc's content length, without reading (or checksumming) the
    /// content.
    fn content_len(&self, doc: DocId) -> Result<u64> {
        Ok(self.content(doc)?.len() as u64)
    }
    /// An occurrence expander. It holds every occurrence of a doc, on
    /// refs nobody asked for too: a request uses [`IndexSnapshot::places`].
    fn expander(&self) -> Result<Box<dyn OccExpander + '_>>;
    /// The places of `docs` on `refs`, as a stream. A snapshot that serves
    /// requests holds no list of them: one doc can have very many places.
    /// The default does hold them.
    fn places(&self, docs: &RoaringBitmap, refs: &RoaringBitmap) -> Result<Box<dyn Places + '_>> {
        let mut ex = self.expander()?;
        let mut buf = Vec::new();
        let mut all = Vec::new();
        for d in docs {
            buf.clear();
            ex.occurrences(d, &mut buf)?;
            for &o in buf.iter().filter(|o| refs.contains(o.ref_id)) {
                all.push((self.group_order_key(o)?, (o, d)));
            }
        }
        all.sort_unstable();
        Ok(Box::new(HeldPlaces {
            all: all.into_iter().map(|(_, p)| p).collect(),
            at: 0,
        }))
    }
    /// How many repos hold `doc` on a live ref, whoever may see them.
    /// **Internal**: read only by a ranked run under `open` whose table
    /// has a duplicate term.
    fn repo_count(&self, doc: DocId) -> Result<u64> {
        let mut buf = Vec::new();
        self.expander()?.occurrences(doc, &mut buf)?;
        let repos: RoaringBitmap = buf
            .iter()
            .map(|o| self.refs()[o.ref_id as usize].repo)
            .collect();
        Ok(repos.len())
    }
    /// The path string of a path id.
    fn path(&self, path_id: u32) -> Result<&str>;
    /// Canonical order key `(ref rank, path rank)`: comparing keys compares
    /// `(repo id, ref name, path)` bytewise. Ranks include invisible refs and
    /// paths, but the *relative* order of two visible items is the order of
    /// their strings, which does not depend on visibility (§5.3).
    fn group_order_key(&self, occ: Occ) -> Result<(u32, u32)>;

    /// The blob of a doc.
    fn blob_key(&self, doc: DocId) -> Result<BlobKey>;
    /// The doc of a blob, if indexed.
    fn doc_of_blob(&self, key: &BlobKey) -> Option<DocId>;
    /// The indexed doc at `path` on `ref_id`, if any. "Not indexed" is not
    /// "does not exist" (binary, large and other path-only entries are not
    /// in today's catalog, §5.4).
    fn lookup(&self, ref_id: u32, path: &str) -> Result<Option<DocId>>;

    /// Occurrences of `ref_id` the skip rules left out, by wire reason
    /// name (R114 stage B, `docs/design/skip-durable.md` §4.1). `None`:
    /// unknown (a generation without counts; all or nothing per
    /// generation).
    fn ref_skip_counts(&self, ref_id: u32) -> Option<&lanternfish_index::SkipCounts> {
        let _ = ref_id;
        None
    }

    /// What a D20 lease must not be forwarded across (builder, skip rules,
    /// gram scheme, tier; design `serving-incremental.md` §5.2). Internal:
    /// it only keys the lease table, and is never exposed.
    fn provenance(&self) -> &str {
        ""
    }

    /// The nav record of `(doc, grammar)` (docs/design/nav.md §6.5, §7.3).
    /// Only a visible group's doc and the grammar of that group's path are
    /// ever asked. Default: [`NavLookup::Unavailable`] (alt backends,
    /// memory seams, and snapshots opened without nav).
    fn nav(&self, doc: DocId, grammar: Grammar) -> NavLookup {
        let _ = (doc, grammar);
        NavLookup::Unavailable
    }

    /// Whether nav is available for this whole generation (§6.5). Fixed
    /// when the snapshot is opened. Default: false.
    fn nav_available(&self) -> bool {
        false
    }

    /// The live docs and their capped line count (ranking design §2.4,
    /// §3.2): `open` ranking's corpus statistics, a function of this
    /// generation's live refs only. **Internal**: read only by a ranked
    /// run under `open` whose table has corpus terms, never counted,
    /// logged or returned. The default computes it on every call (it reads
    /// every live doc's content); [`SpikeSnapshot`] computes it once per
    /// snapshot.
    fn live_stats(&self) -> Result<Arc<crate::rank::LiveStats>> {
        compute_live_stats(self)
    }
}

/// [`IndexSnapshot::live_stats`] from the snapshot's own primitives: the
/// docs of every live ref, exactly (`docs_of_refs`), and their capped
/// line counts.
pub fn compute_live_stats<S: IndexSnapshot + ?Sized>(
    snap: &S,
) -> Result<Arc<crate::rank::LiveStats>> {
    let all: RoaringBitmap = (0..u32::try_from(snap.refs().len()).context("ref count")?).collect();
    let docs = snap.docs_of_refs(&all)?;
    let mut lines = 0u64;
    for d in docs.iter() {
        let n = lanternfish_core::split_lines(snap.content(d)?).count() as u64;
        lines += n.min(crate::rank::DL_CAP);
    }
    Ok(Arc::new(crate::rank::LiveStats { docs, lines }))
}

/// Where snapshots come from.
pub trait SnapshotSource: Send + Sync + fmt::Debug {
    /// The current snapshot. A future source must not free a generation's
    /// files while any `Arc` to it is alive (the lease GC contract, §7.3).
    fn current(&self) -> Arc<dyn IndexSnapshot>;
}

// ------------------------------------------------------------ spike adapter

#[derive(Debug)]
struct SpikeMatcher(Verifier);

impl LineMatcher for SpikeMatcher {
    fn matching_lines(&self, content: &[u8], out: &mut Vec<(u64, Range<usize>)>) {
        self.0.matching_lines(content, out);
    }

    fn matching_lines_until(
        &self,
        content: &[u8],
        out: &mut Vec<(u64, Range<usize>)>,
        stop: &dyn Fn() -> bool,
    ) -> bool {
        self.0.matching_lines_until(content, out, stop)
    }

    fn reports_spans(&self) -> bool {
        true
    }

    fn match_spans(&self, line: &[u8], limit: usize, out: &mut Vec<Range<usize>>) -> bool {
        self.0.match_spans(line, limit, out);
        true
    }
}

struct SpikeExpander<'a> {
    ex: GenExpander<'a>,
    buf: Vec<(u32, u32)>,
}

impl OccExpander for SpikeExpander<'_> {
    fn occurrences(&mut self, doc: DocId, out: &mut Vec<Occ>) -> Result<()> {
        self.buf.clear();
        self.ex.occurrences(doc, &mut self.buf)?;
        out.extend(
            self.buf
                .iter()
                .map(|&(ref_id, path_id)| Occ { ref_id, path_id }),
        );
        Ok(())
    }
}

impl Places for lanternfish_index::places::Places<'_> {
    fn next(&mut self) -> Result<Option<Place>> {
        Ok(self
            .next()?
            .map(|(ref_id, path_id, doc)| (Occ { ref_id, path_id }, doc)))
    }

    fn rest(&mut self) -> Result<Vec<u32>> {
        self.rest()
    }

    fn of_doc(&mut self, doc: DocId, f: &mut dyn FnMut(Occ) -> Result<bool>) -> Result<bool> {
        lanternfish_index::places::Places::of_doc(self, doc, &mut |ref_id, path_id| {
            f(Occ { ref_id, path_id })
        })
    }
}

/// Entries kept in the VB cache before it is cleared.
const VB_CACHE_ENTRIES: usize = 64;

/// [`IndexSnapshot`] over one open generation of a spike index (design
/// `serving-incremental.md` §5.1): the base and, if any, the overlay,
/// through `lanternfish_index`'s [`Generation`] building blocks. Doc ids are
/// generation-wide, ref ids are the live refs, path ids are the
/// generation's, and the canonical order is the generation's string ranks,
/// so answers equal a from-scratch build of the same manifest. Ref commits
/// and mirrors come from the generation's manifest.
///
/// An open generation pins its segments when it was opened through
/// `CURRENT` ([`SpikeSnapshot::open_current`]): GC cannot remove them
/// while any `Arc` to this snapshot (a request, a D20 lease, the source)
/// is alive.
pub struct SpikeSnapshot {
    g: Generation,
    generation: u64,
    provenance: String,
    /// The rules the generation was built under (its provenance names
    /// them; the reader refused any other).
    content_rules: SkipRules,
    repos: Vec<RepoInfo>,
    refs: Vec<RefInfo>,
    repo_ids: HashMap<String, u32>,
    ref_names: HashMap<(u32, String), u32>,
    blob_docs: HashMap<BlobKey, DocId>,
    vb_cache: Mutex<HashMap<[u8; 32], Arc<RoaringBitmap>>>,
    /// The generation's nav files under the served nav scheme, read at
    /// open (`None`: served without nav).
    nav: Option<NavState>,
    /// `open` ranking's live-doc statistics, once computed
    /// ([`IndexSnapshot::live_stats`]).
    live_stats: Mutex<Option<Arc<crate::rank::LiveStats>>>,
}

impl fmt::Debug for SpikeSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpikeSnapshot")
            .field("generation", &self.generation)
            .field("repos", &self.repos.len())
            .field("refs", &self.refs.len())
            .field("docs", &self.g.n_docs())
            .finish()
    }
}

/// Refuse a gram scheme whose parameters could derive from the deployment's
/// own content. The plan (`explain_query` grams and full-scan flags), the
/// candidate set and so the budget cut point are functions of the scheme;
/// a weight table trained on this corpus (`lanternfish grams train` runs
/// over every repo, private ones included) would make them depend on
/// content the principal cannot see (design §'Determinism residual').
/// Accepted: trigram, and the sparse scheme with the crate's shipped
/// default table (trained off-deployment) or the content-free hashed
/// control table, at any `max_ngram_len`.
pub fn ensure_corpus_free_scheme(scheme: &AnyScheme) -> Result<()> {
    match scheme {
        AnyScheme::Trigram => Ok(()),
        AnyScheme::Sparse(s) => {
            let len = s.max_gram_len();
            let shipped = SparseScheme::default_trained(len)?.table_hash();
            let hashed = SparseScheme::new(WeightTable::hashed(), len)?.table_hash();
            ensure!(
                s.table_hash() == shipped || s.table_hash() == hashed,
                "index uses a sparse weight table ({}) that is neither the shipped default \
                 nor the hashed control; a table trained on the served corpus would let \
                 query plans and budgets depend on content a caller cannot see. Rebuild \
                 the index without --weights",
                scheme.describe()
            );
            Ok(())
        }
    }
}

/// Which manifest a generation is served with: its own copy when it carries
/// one (design §4), else `external`, which must then answer for it. An
/// `external` manifest given alongside a copy must answer for it too (an
/// operator's stale `--manifest` is refused, never served).
pub fn generation_manifest(g: &Generation, external: Option<&Manifest>) -> Result<Manifest> {
    let fp = g.manifest_fingerprint();
    if let Some(m) = external {
        let want = lanternfish_index::manifest_fingerprint(m);
        ensure!(
            want == fp,
            "the manifest given ({want}) is not the one the index's current generation \
             {} answers for ({fp}); pass the current manifest, or omit it when the \
             index records its own",
            g.number()
        );
    }
    match (g.manifest(), external) {
        (Some(copy), _) => Ok(copy.clone()),
        (None, Some(m)) => Ok(m.clone()),
        (None, None) => bail!(
            "generation {} of {} carries no manifest copy (written before generations \
             did); pass --manifest",
            g.number(),
            g.dir().display()
        ),
    }
}

impl SpikeSnapshot {
    /// Open the current generation of `index_dir`, which must answer for
    /// `manifest`, served with `manifest` (its mirror paths). Through
    /// `CURRENT` the generation is pinned; a directory without `CURRENT`
    /// (an index from before snapshots) opens unpinned, and the caller
    /// keeps writers out ([`StaticSource::open`] holds the directory's
    /// shared lease). `generation` is the internal generation reported.
    pub fn open(manifest: &Manifest, index_dir: &Path, generation: u64) -> Result<Self> {
        let fp = lanternfish_index::manifest_fingerprint(manifest);
        let g = if lanternfish_index::snapshot::read_record(index_dir)?.is_some() {
            Generation::open_current(index_dir, &SegmentCache::new())?
        } else {
            Generation::open(index_dir, Some(&fp))?
        };
        ensure!(
            g.manifest_fingerprint() == fp,
            "the index's current generation {} answers for another manifest ({}, not {fp}); \
             serve the current manifest",
            g.number(),
            g.manifest_fingerprint()
        );
        Self::from_generation(g, manifest, generation)
    }

    /// Resolve and pin `CURRENT` of `index_dir` (reusing `cache`'s live
    /// segments), served with [`generation_manifest`]. The internal
    /// generation is `CURRENT`'s number.
    pub fn open_current(
        index_dir: &Path,
        cache: &SegmentCache,
        external: Option<&Manifest>,
    ) -> Result<Self> {
        let g = Generation::open_current(index_dir, cache)?;
        let m = generation_manifest(&g, external)?;
        let n = g.number();
        Self::from_generation(g, &m, n)
    }

    /// Adapt an open generation, served with `manifest` (which must answer
    /// for it).
    pub fn from_generation(g: Generation, manifest: &Manifest, generation: u64) -> Result<Self> {
        ensure!(
            lanternfish_index::manifest_fingerprint(manifest) == g.manifest_fingerprint(),
            "manifest does not answer for the generation"
        );
        ensure_corpus_free_scheme(g.scheme())?;
        let live = g.live_refs();
        // Repos with at least one live ref, in manifest order.
        let mut repos: Vec<RepoInfo> = Vec::new();
        let mut repo_ids = HashMap::new();
        for m in &manifest.repos {
            if !live.iter().any(|l| l.repo == m.repo_id) {
                continue;
            }
            let i = u32::try_from(repos.len()).context("repo count")?;
            ensure!(
                repo_ids.insert(m.repo_id.clone(), i).is_none(),
                "duplicate repo {:?}",
                m.repo_id
            );
            repos.push(RepoInfo {
                id: m.repo_id.clone(),
                default_ref: None,
                algo: m.hash_algo,
                mirror: m.mirror_path.clone(),
                refs: Vec::new(),
            });
        }
        let mut refs = Vec::with_capacity(live.len());
        let mut ref_names = HashMap::new();
        for (i, l) in live.iter().enumerate() {
            let repo = *repo_ids
                .get(&l.repo)
                .with_context(|| format!("live ref repo {:?} is not in the manifest", l.repo))?;
            let m = manifest.repo(&l.repo).context("repo vanished")?;
            let e = m
                .refs
                .iter()
                .find(|e| e.name == l.name)
                .with_context(|| format!("live ref {:?} is not in the manifest", l.name))?;
            if let Some(rt) = &l.root_tree {
                ensure!(
                    *rt == e.root_tree,
                    "live ref {} {}: root tree differs from the manifest",
                    l.repo,
                    l.name
                );
            }
            refs.push(RefInfo {
                repo,
                name: l.name.clone(),
                commit: e.commit.clone(),
                root_tree: e.root_tree.clone(),
            });
            ensure!(
                ref_names
                    .insert(
                        (repo, l.name.clone()),
                        u32::try_from(i).context("ref count")?
                    )
                    .is_none(),
                "duplicate ref"
            );
        }
        ensure!(
            refs.len() == manifest.ref_count(),
            "the manifest has refs the generation does not"
        );
        for (i, repo) in repos.iter_mut().enumerate() {
            let m = manifest.repo(&repo.id).context("repo vanished")?;
            repo.default_ref = ref_names
                .get(&(i as u32, m.default_branch.clone()))
                .copied();
            let mut mine: Vec<u32> = (0..refs.len() as u32)
                .filter(|&r| refs[r as usize].repo == i as u32)
                .collect();
            mine.sort_by(|a, b| refs[*a as usize].name.cmp(&refs[*b as usize].name));
            repo.refs = mine;
        }
        let n = g.n_docs();
        let mut blob_docs = HashMap::with_capacity(n as usize);
        for d in 0..n {
            let b = g.blob_key(d)?;
            let key: BlobKey = b.parse().with_context(|| format!("bad blob key {b:?}"))?;
            ensure!(
                blob_docs.insert(key, d).is_none(),
                "blob {b} is in two docs (I1 violated)"
            );
        }
        let provenance = provenance_of(&g);
        let content_rules = g.content_rules().clone();
        Ok(SpikeSnapshot {
            g,
            generation,
            provenance,
            content_rules,
            repos,
            refs,
            repo_ids,
            ref_names,
            blob_docs,
            vb_cache: Mutex::new(HashMap::new()),
            nav: None,
            live_stats: Mutex::new(None),
        })
    }

    /// Serve this generation's nav files under nav scheme `scheme`
    /// (docs/design/nav.md §7.3): read and bound once, here, so a pinned
    /// generation's nav state never changes. The scheme and the
    /// availability bit join [`SpikeSnapshot::provenance`] (O19), so a
    /// lease is never forwarded across a nav-state change; without nav the
    /// provenance is unchanged. An I/O error reading a nav file fails
    /// the open (LOW finding 6, nav §18.5): a refresh then keeps the old
    /// generation, as for an unreadable index file, instead of serving
    /// this one as nav-unavailable (a provenance change at a publish that
    /// may be private-only).
    pub fn with_nav(mut self, scheme: [u8; 32]) -> Result<Self> {
        let st = NavState::open(&self.g, scheme)?;
        self.provenance = provenance_with_nav(provenance_of(&self.g), Some(&st));
        self.nav = Some(st);
        Ok(self)
    }

    /// The nav state, when served with nav.
    pub fn nav_state(&self) -> Option<&NavState> {
        self.nav.as_ref()
    }

    /// The open generation.
    pub fn generation(&self) -> &Generation {
        &self.g
    }

    /// What must not change for a lease to survive a refresh (design §5.2
    /// step 3): builder version and skip rules of every segment, the gram
    /// scheme and its table, and the tier. Operator-side only.
    pub fn provenance(&self) -> &str {
        &self.provenance
    }
}

fn provenance_of(g: &Generation) -> String {
    // The distinct builders of the segments (an overlay normally shares the
    // base's), so a generation with an overlay and one without compare
    // equal when nothing that changes answers differs.
    let mut builds = std::collections::BTreeSet::new();
    builds.insert(g.base_index().meta().build.as_str());
    if let Some(ov) = g.overlay_index() {
        builds.insert(ov.meta().build.as_str());
    }
    let tier = g
        .record()
        .map_or(g.base_index().meta().tier.as_str(), |r| r.tier.as_str());
    let builds: Vec<&str> = builds.into_iter().collect();
    format!(
        "builds={};scheme={};tier={tier}",
        builds.join(","),
        g.scheme().describe()
    )
}

/// `base` plus the nav scheme and availability bit, when nav is served.
fn provenance_with_nav(base: String, nav: Option<&NavState>) -> String {
    match nav {
        None => base,
        Some(st) => {
            let hex: String = st.scheme()[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("{base};nav={hex}:{}", u8::from(st.available()))
        }
    }
}

fn bitmap_key(refs: &RoaringBitmap) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish-server vb-cache v1");
    for r in refs {
        h.update(&r.to_le_bytes());
    }
    *h.finalize().as_bytes()
}

impl IndexSnapshot for SpikeSnapshot {
    fn internal_generation(&self) -> u64 {
        self.generation
    }

    fn content_rules(&self) -> &SkipRules {
        &self.content_rules
    }

    fn repos(&self) -> &[RepoInfo] {
        &self.repos
    }

    fn refs(&self) -> &[RefInfo] {
        &self.refs
    }

    fn ref_skip_counts(&self, ref_id: u32) -> Option<&lanternfish_index::SkipCounts> {
        self.g.live_refs().get(ref_id as usize)?.skipped.as_ref()
    }

    fn repo_by_id(&self, id: &str) -> Option<u32> {
        self.repo_ids.get(id).copied()
    }

    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32> {
        self.ref_names.get(&(repo, full.to_string())).copied()
    }

    fn plan(&self, q: &Query) -> Result<Plan> {
        let verifier = Verifier::new(q)?;
        let planned = self.g.plan(&q.hir()?)?;
        Ok(Plan {
            cands: planned.cands,
            matcher: Box::new(SpikeMatcher(verifier)),
            grams: planned.grams,
            full_scan: planned.full_scan,
        })
    }

    fn docs_of_refs(&self, refs: &RoaringBitmap) -> Result<Arc<RoaringBitmap>> {
        if let Some(max) = refs.max() {
            ensure!((max as usize) < self.refs.len(), "ref {max} out of range");
        }
        let key = bitmap_key(refs);
        if let Some(v) = self
            .vb_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok(v.clone());
        }
        // Exact (design §3.3): a derived ref's docs left only at its
        // tombstoned paths are not in it.
        let docs = Arc::new(self.g.docs_of_refs(refs)?);
        let mut c = self.vb_cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.len() >= VB_CACHE_ENTRIES {
            c.clear();
        }
        c.insert(key, docs.clone());
        Ok(docs)
    }

    fn content(&self, doc: DocId) -> Result<&[u8]> {
        self.g.content(doc)
    }

    fn content_len(&self, doc: DocId) -> Result<u64> {
        self.g.content_len(doc)
    }

    fn expander(&self) -> Result<Box<dyn OccExpander + '_>> {
        Ok(Box::new(SpikeExpander {
            ex: self.g.expander()?,
            buf: Vec::new(),
        }))
    }

    fn places(&self, docs: &RoaringBitmap, refs: &RoaringBitmap) -> Result<Box<dyn Places + '_>> {
        Ok(Box::new(self.g.places(docs, refs)?))
    }

    fn repo_count(&self, doc: DocId) -> Result<u64> {
        let repos: RoaringBitmap = self
            .g
            .refs_of_doc(doc)?
            .iter()
            .map(|s| self.refs[s as usize].repo)
            .collect();
        Ok(repos.len())
    }

    fn path(&self, path_id: u32) -> Result<&str> {
        self.g.path(path_id)
    }

    fn group_order_key(&self, occ: Occ) -> Result<(u32, u32)> {
        ensure!(
            (occ.ref_id as usize) < self.refs.len(),
            "ref id out of range"
        );
        Ok((self.g.ref_rank(occ.ref_id), self.g.path_rank(occ.path_id)?))
    }

    fn blob_key(&self, doc: DocId) -> Result<BlobKey> {
        Ok(self.g.blob_key(doc)?.parse()?)
    }

    fn doc_of_blob(&self, key: &BlobKey) -> Option<DocId> {
        self.blob_docs.get(key).copied()
    }

    fn lookup(&self, ref_id: u32, path: &str) -> Result<Option<DocId>> {
        ensure!((ref_id as usize) < self.refs.len(), "ref out of range");
        if path.is_empty() {
            return Ok(None);
        }
        self.g.lookup(ref_id, path)
    }

    fn provenance(&self) -> &str {
        &self.provenance
    }

    fn nav(&self, doc: DocId, grammar: Grammar) -> NavLookup {
        match &self.nav {
            Some(st) => st.lookup(&self.g, doc, grammar),
            None => NavLookup::Unavailable,
        }
    }

    fn nav_available(&self) -> bool {
        self.nav.as_ref().is_some_and(NavState::available)
    }

    fn live_stats(&self) -> Result<Arc<crate::rank::LiveStats>> {
        // TODO(ranking R2 follow-up): the design (§2.2) publishes N and
        // `avgdl` with the generation in a small `rank-stats` record. Here
        // they are computed on the first `open` ranked request of each
        // snapshot (every live doc's content is read once, off the request
        // clock) and kept for the snapshot's life; the values are the
        // same, but on T1 that first request pays a full content scan.
        // A failed computation is not cached, so the next request tries
        // again.
        let mut g = self.live_stats.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g.as_ref() {
            return Ok(s.clone());
        }
        let s = compute_live_stats(self)?;
        *g = Some(s.clone());
        Ok(s)
    }
}

/// One snapshot for the server's whole life. Through `CURRENT` it is
/// pinned (updates and compactions run while it serves, and GC leaves its
/// segments alone); an index without `CURRENT` (from before snapshots) is
/// opened under a shared lease on the index directory instead, so a
/// concurrent in-place `lanternfish index` fails with `LeaseError::Held`
/// rather than rewriting files under the mmaps.
#[derive(Debug)]
pub struct StaticSource {
    snap: Arc<dyn IndexSnapshot>,
    _lease: Option<Lease>,
}

impl StaticSource {
    /// Open `index_dir`'s current generation. `manifest` must answer for
    /// it; it may be omitted when the generation carries its own copy.
    pub fn open(manifest: Option<&Manifest>, index_dir: &Path) -> Result<Self> {
        Self::open_with_nav(manifest, index_dir, None)
    }

    /// [`StaticSource::open`], serving nav under `nav` (a nav scheme) when
    /// given ([`SpikeSnapshot::with_nav`]).
    pub fn open_with_nav(
        manifest: Option<&Manifest>,
        index_dir: &Path,
        nav: Option<[u8; 32]>,
    ) -> Result<Self> {
        let with = |s: SpikeSnapshot| match nav {
            Some(n) => s.with_nav(n),
            None => Ok(s),
        };
        if lanternfish_index::snapshot::read_record(index_dir)?.is_some() {
            let snap = with(SpikeSnapshot::open_current(
                index_dir,
                &SegmentCache::new(),
                manifest,
            )?)?;
            return Ok(StaticSource {
                snap: Arc::new(snap),
                _lease: None,
            });
        }
        let manifest = manifest.context("an index without CURRENT needs --manifest")?;
        let lease = Lease::shared(index_dir, "lanternfish-server")
            .map_err(|e| anyhow::anyhow!("index lease: {e}"))?;
        let snap = with(SpikeSnapshot::open(manifest, index_dir, 1)?)?;
        Ok(StaticSource {
            snap: Arc::new(snap),
            _lease: Some(lease),
        })
    }

    /// Serve an already-open snapshot (no lease; tests and embedders that
    /// hold their own).
    pub fn new(snap: Arc<dyn IndexSnapshot>) -> Self {
        StaticSource { snap, _lease: None }
    }
}

impl SnapshotSource for StaticSource {
    fn current(&self) -> Arc<dyn IndexSnapshot> {
        self.snap.clone()
    }
}

/// A source whose current snapshot can be swapped (tests; and the shape the
/// catalog work's publish step will take). Old snapshots stay alive while
/// any lease holds their `Arc`.
#[derive(Debug)]
pub struct SwappableSource {
    cur: Mutex<Arc<dyn IndexSnapshot>>,
}

impl SwappableSource {
    /// Start at `snap`.
    pub fn new(snap: Arc<dyn IndexSnapshot>) -> Self {
        SwappableSource {
            cur: Mutex::new(snap),
        }
    }

    /// Publish `snap` as current.
    pub fn publish(&self, snap: Arc<dyn IndexSnapshot>) {
        *self.cur.lock().unwrap_or_else(|e| e.into_inner()) = snap;
    }
}

impl SnapshotSource for SwappableSource {
    fn current(&self) -> Arc<dyn IndexSnapshot> {
        self.cur.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

// ------------------------------------------------------- generation source

/// Whether `dir` has `CURRENT` (an index written since snapshots).
pub fn has_current(dir: &Path) -> Result<bool> {
    Ok(lanternfish_index::snapshot::read_record(dir)?.is_some())
}

/// What a [`GenerationSource::refresh`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
    /// `CURRENT` still names the generation being served.
    Unchanged,
    /// A new generation is current. In-flight requests and D20 leases keep
    /// the one they hold.
    Published {
        /// Internal number of the generation now served (operator log only).
        generation: u64,
        /// Its provenance differs from the previous one's: the core drops
        /// every lease ([`crate::core::Core::refresh`]).
        provenance_changed: bool,
    },
}

/// A [`SnapshotSource`] whose current snapshot follows the index directory
/// (design `serving-incremental.md` §5.2).
pub trait GenerationSource: SnapshotSource {
    /// Look at `CURRENT` and, if it names a new generation, open, check and
    /// publish it. **A failed refresh keeps the old generation**: never a
    /// partial generation, never the base alone.
    fn refresh(&self) -> Result<Refresh>;
}

#[derive(Debug)]
struct Served {
    snap: Arc<SpikeSnapshot>,
}

/// Follows `CURRENT` of one index directory. Every generation it opens is
/// pinned ([`SpikeSnapshot::open_current`]) and kept alive by the `Arc`s
/// of requests and leases, so GC never removes a generation anyone still
/// reads; segments shared with the previous generation (the base, after
/// an update) are reused through one [`SegmentCache`].
#[derive(Debug)]
pub struct CurrentSource {
    dir: PathBuf,
    /// `--manifest`, re-read on refresh for a generation that carries no
    /// manifest copy (an index written before copies existed).
    manifest_path: Option<PathBuf>,
    cache: Arc<SegmentCache>,
    cur: Mutex<Served>,
    /// Serializes refreshes (a watch tick and a SIGHUP may race).
    refreshing: Mutex<()>,
    /// The nav scheme every generation is served with (`None`: no nav).
    nav: Option<[u8; 32]>,
}

impl CurrentSource {
    /// Open `dir`'s current generation. `manifest_path`, when given, must
    /// answer for it; it is needed only when the generation carries no
    /// manifest copy. Refused when `dir` has no `CURRENT`.
    pub fn open(dir: &Path, manifest_path: Option<&Path>) -> Result<Self> {
        Self::open_with_nav(dir, manifest_path, None)
    }

    /// [`CurrentSource::open`], serving every generation's nav under `nav`
    /// (a nav scheme) when given ([`SpikeSnapshot::with_nav`]).
    pub fn open_with_nav(
        dir: &Path,
        manifest_path: Option<&Path>,
        nav: Option<[u8; 32]>,
    ) -> Result<Self> {
        Self::open_with_verify(dir, manifest_path, nav, ContentVerify::FirstRead)
    }

    /// [`CurrentSource::open_with_nav`], every segment reading with
    /// `verify` (`[index] content_verify`) and counting into the cache's
    /// counters ([`CurrentSource::scrub_source`]).
    pub fn open_with_verify(
        dir: &Path,
        manifest_path: Option<&Path>,
        nav: Option<[u8; 32]>,
        verify: ContentVerify,
    ) -> Result<Self> {
        ensure!(
            lanternfish_index::snapshot::read_record(dir)?.is_some(),
            "{} has no CURRENT (an index from before snapshots): it cannot be \
             refreshed; rebuild it, or serve it without --watch-current",
            dir.display()
        );
        let external = manifest_path
            .map(|p| Manifest::load(p).with_context(|| format!("manifest {}", p.display())))
            .transpose()?;
        let cache = Arc::new(SegmentCache::with_verify(verify));
        let mut snap = SpikeSnapshot::open_current(dir, &cache, external.as_ref())?;
        if let Some(n) = nav {
            snap = snap.with_nav(n)?;
        }
        Ok(CurrentSource {
            dir: dir.to_path_buf(),
            manifest_path: manifest_path.map(Path::to_path_buf),
            cache,
            cur: Mutex::new(Served {
                snap: Arc::new(snap),
            }),
            refreshing: Mutex::new(()),
            nav,
        })
    }

    /// Whether the served generation is nav-available (operator log).
    pub fn nav_available(&self) -> bool {
        self.served().nav_available()
    }

    fn served(&self) -> Arc<SpikeSnapshot> {
        self.cur
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snap
            .clone()
    }

    /// Internal number of the generation served (operator log only).
    pub fn generation(&self) -> u64 {
        self.served().generation
    }

    /// Live segments of every generation still held (the source's, the
    /// requests' and the leases') (operator log only).
    pub fn live_segments(&self) -> usize {
        self.cache.len()
    }

    /// The open segments of every generation still held, for the
    /// background scrub (`lanternfish_index::scrub`; weak references only),
    /// with the read mode and the verification counters
    /// (`SegmentCache::verify_totals`).
    pub fn scrub_source(&self) -> Arc<SegmentCache> {
        self.cache.clone()
    }
}

impl SnapshotSource for CurrentSource {
    fn current(&self) -> Arc<dyn IndexSnapshot> {
        self.served()
    }
}

impl GenerationSource for CurrentSource {
    fn refresh(&self) -> Result<Refresh> {
        let _one = self.refreshing.lock().unwrap_or_else(|e| e.into_inner());
        let old = self.served();
        // Unchanged means the very record being served, not just its
        // number: a generation number names nothing on its own (an index
        // from before monotonic numbering, or a hand-restored directory,
        // can publish a number again).
        let same = |rec: &lanternfish_index::snapshot::SnapshotRecord| old.g.record() == Some(rec);
        // A cheap poll first: one small file read.
        match lanternfish_index::snapshot::read_record(&self.dir)? {
            Some(rec) if same(&rec) => return Ok(Refresh::Unchanged),
            Some(_) => {}
            None => bail!("{}: CURRENT disappeared", self.dir.display()),
        }
        let g = Generation::open_current(&self.dir, &self.cache)?;
        // Compare against what was actually resolved, not what was polled.
        if g.record().is_some_and(same) {
            return Ok(Refresh::Unchanged);
        }
        let external = match (g.manifest(), &self.manifest_path) {
            (Some(_), _) => None,
            (None, Some(p)) => Some(
                Manifest::load(p)
                    .with_context(|| format!("re-reading manifest {}", p.display()))?,
            ),
            (None, None) => None,
        };
        let m = generation_manifest(&g, external.as_ref())?;
        let n = g.number();
        let mut snap = SpikeSnapshot::from_generation(g, &m, n)?;
        // A nav read error fails the refresh: the old generation keeps
        // serving (LOW finding 6), and the next poll retries.
        if let Some(s) = self.nav {
            snap = snap.with_nav(s)?;
        }
        let provenance_changed = snap.provenance != old.provenance;
        self.cur.lock().unwrap_or_else(|e| e.into_inner()).snap = Arc::new(snap);
        Ok(Refresh::Published {
            generation: n,
            provenance_changed,
        })
    }
}

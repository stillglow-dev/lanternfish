//! Opening a spike index: everything is mmapped, metadata CRCs are checked,
//! and the gram table is binary-searched in place.

use std::collections::HashMap;
use std::fs::File;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, bail, ensure};
use lanternfish_core::SkipRules;
use memmap2::Mmap;
use roaring::RoaringBitmap;

use crate::build::Meta;
use crate::catalog::{CatalogRanges, CatalogView, Expander, Upward};
use crate::codec::{self, Encoding, Postings};
use crate::crc::crc32;
use crate::format::{
    CONTENT_FILE, DOC_ENTRY_LEN, DOC_SUM_LEN, FLAG_EXTERNAL, GRAM_ENTRY_LEN_U64, Header,
    INDEX_FILE, LEGACY_INDEX_ERROR, LEGACY_INDEX_FILE, SectionKind, doc_sum, has_doc_sums,
    read_u32, read_u64,
};
use crate::plan::GramQuery;
use crate::refusal::{Artifact, RebuildReason, decode_json, refuse};
use crate::scheme::{AnyScheme, GramKey, SCHEME_SPARSE};
use crate::sparse::SparseScheme;

/// One gram table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GramEntry {
    /// Gram key (a trigram key widened, or a sparse `u64` key).
    pub gram: u64,
    /// Document frequency.
    pub df: u32,
    /// Postings encoding.
    pub encoding: Encoding,
    /// Offset into the postings section, or the doc id for
    /// [`Encoding::Inline`].
    pub offset: u64,
    /// Byte length of the list.
    pub len: u32,
}

/// A document whose content does not match its per-document sum
/// ([`crate::format::SectionKind::DocSums`]): the index is corrupt, and
/// the bytes must not contribute to any answer. Returned (inside
/// `anyhow::Error`) by [`Index::content`]; find it with
/// `err.downcast_ref::<ContentCorrupt>()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentCorrupt {
    /// The doc id within its segment.
    pub doc: u32,
    /// The doc's blob key.
    pub blob: String,
}

impl std::fmt::Display for ContentCorrupt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the content of blob {} (doc {}) does not match its checksum: the index is \
             corrupt; no answer that reads it is given (compact the index to rebuild it from the mirrors, or rebuild it with `lanternfish index`)",
            self.blob, self.doc
        )
    }
}

impl std::error::Error for ContentCorrupt {}

/// The operator line for a corrupt document, at most once a minute per
/// process (shared by the server's query path and the scrub, so one
/// corruption is not logged twice). `found` says who found it. Names the
/// blob (a content hash) and the remedy, never a repo, path or query.
/// Returns whether it logged.
pub fn log_corrupt(c: &ContentCorrupt, found: &str) -> bool {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    if last.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
        return false;
    }
    *last = Some(Instant::now());
    eprintln!(
        "lanternfish: {found}: {c}. Every query that reads this document fails until the \
         index is compacted (`lanternfish compact`, or the daemon's next compaction) or \
         rebuilt. (Logged at most once a minute.)"
    );
    true
}

/// Whether [`Index::content`] checks per-document sums (`[index]
/// content_verify`, D40). Sums are written at index time either way, so
/// switching back to [`ContentVerify::FirstRead`] needs no rebuild.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContentVerify {
    /// Check a doc the first time it is read through a mapping (and let
    /// the scrub re-check). The default.
    #[default]
    FirstRead,
    /// Never hash on read: a corrupt content byte can then give a wrong
    /// answer marked complete, as before per-document sums. No bitsets
    /// are allocated and the scrub does not run.
    Off,
}

impl ContentVerify {
    /// `first-read` or `off`.
    pub fn as_str(self) -> &'static str {
        match self {
            ContentVerify::FirstRead => "first-read",
            ContentVerify::Off => "off",
        }
    }
}

impl std::str::FromStr for ContentVerify {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "first-read" => Ok(ContentVerify::FirstRead),
            "off" => Ok(ContentVerify::Off),
            o => bail!("content verification {o:?} is not first-read or off"),
        }
    }
}

/// Process-lifetime verification counters, shared by every segment opened
/// through one [`crate::generation::SegmentCache`] (operator signals; they
/// reset when the process restarts). Counts only, no names.
#[derive(Debug, Default)]
pub struct VerifyCounters {
    docs_verified: AtomicU64,
    bytes_verified: AtomicU64,
    read_failures: AtomicU64,
    scrub_docs: AtomicU64,
    scrub_bytes: AtomicU64,
    scrub_failures: AtomicU64,
}

/// A copy of [`VerifyCounters`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VerifyTotals {
    /// Docs whose first read matched their sum.
    pub docs_verified: u64,
    /// Their bytes.
    pub bytes_verified: u64,
    /// Docs found corrupt by a read (each doc once per mapping).
    pub read_failures: u64,
    /// Docs re-hashed by the scrub (a doc counts once per pass).
    pub scrub_docs: u64,
    /// Their bytes.
    pub scrub_bytes: u64,
    /// Docs found corrupt by the scrub and not already marked by a read.
    pub scrub_failures: u64,
}

impl VerifyTotals {
    /// Docs that failed verification, by either path.
    pub fn failures(&self) -> u64 {
        self.read_failures + self.scrub_failures
    }
}

impl VerifyCounters {
    /// The counts now.
    pub fn totals(&self) -> VerifyTotals {
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        VerifyTotals {
            docs_verified: l(&self.docs_verified),
            bytes_verified: l(&self.bytes_verified),
            read_failures: l(&self.read_failures),
            scrub_docs: l(&self.scrub_docs),
            scrub_bytes: l(&self.scrub_bytes),
            scrub_failures: l(&self.scrub_failures),
        }
    }
}

/// How an [`Index`] reads ([`Index::open_with`]).
#[derive(Debug, Clone, Default)]
pub struct ReadOptions {
    /// Per-document checks on read.
    pub verify: ContentVerify,
    /// Where to count (`None`: nowhere).
    pub counters: Option<std::sync::Arc<VerifyCounters>>,
    /// Skip rules the index must have been built under (`None`: any; the
    /// index is then served under the rules it records). An index built
    /// under other rules refuses to open.
    pub rules: Option<SkipRules>,
}

/// An open, read-only spike index.
#[derive(Debug)]
pub struct Index {
    main: Mmap,
    content: Option<Mmap>,
    header: Header,
    meta: Meta,
    /// [`Index::content_rules`].
    rules: SkipRules,
    scheme: AnyScheme,
    key_width: usize,
    entry_len: usize,
    grams: Range<usize>,
    postings: Range<usize>,
    docs: Range<usize>,
    catalog: CatalogRanges,
    n_nodes: u32,
    /// Upward catalog links, built on first expansion.
    upward: std::sync::OnceLock<Upward>,
    repo_docs: Vec<RoaringBitmap>,
    repo_lookup: HashMap<String, u32>,
    n_docs: u32,
    /// The [`SectionKind::DocSums`] section (`None` in formats 5 and 6).
    doc_sums: Option<Range<usize>>,
    /// Content bytes hashed by [`Index::content`] (a cost counter).
    hashed: AtomicU64,
    /// Content bytes hashed by [`Index::scrub_doc`] (a cost counter).
    scrubbed: AtomicU64,
    /// Per-mapping check state (one bit per doc; empty without sums). A
    /// doc's bit in `verified` is set after its bytes, read through *this*
    /// mapping, matched their sum; later reads through it skip the hash.
    /// A bit in `bad` is set on any mismatch (a read's or the scrub's) and
    /// is never cleared: the doc then fails every read through this
    /// mapping. Both live and die with the `Index` (its `Mmap`s): never
    /// keyed by path or generation, shared, persisted, or carried to
    /// another open of the same files.
    verified: Box<[AtomicU64]>,
    bad: Box<[AtomicU64]>,
    /// Sums present and [`ContentVerify::FirstRead`]: the one check
    /// [`Index::content`] makes before anything else.
    check: bool,
    counters: Option<std::sync::Arc<VerifyCounters>>,
    /// [`Index::canonical_ranks`], computed on first use.
    ranks: std::sync::OnceLock<(Vec<u32>, Vec<u32>)>,
}

fn bitset(n: u32) -> Box<[AtomicU64]> {
    (0..(n as usize).div_ceil(64))
        .map(|_| AtomicU64::new(0))
        .collect()
}

fn bit(b: &[AtomicU64], doc: u32) -> bool {
    b.get(doc as usize / 64)
        .is_some_and(|w| w.load(Ordering::Acquire) & (1 << (doc % 64)) != 0)
}

/// Set `doc`'s bit; whether it was clear before.
fn set_bit(b: &[AtomicU64], doc: u32) -> bool {
    b.get(doc as usize / 64)
        .is_some_and(|w| w.fetch_or(1 << (doc % 64), Ordering::AcqRel) & (1 << (doc % 64)) == 0)
}

fn clear_bit(b: &[AtomicU64], doc: u32) {
    if let Some(w) = b.get(doc as usize / 64) {
        w.fetch_and(!(1 << (doc % 64)), Ordering::AcqRel);
    }
}

/// Log, once per segment directory per process, that a segment predates
/// per-document sums and is served without them.
fn log_unsummed_once(dir: &Path, version: u32) {
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<std::path::PathBuf>>> =
        std::sync::Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen
        .get_or_insert_with(Default::default)
        .insert(dir.to_path_buf())
    {
        eprintln!(
            "lanternfish: {} is index format {version}, written before per-document checksums; \
             its content is served unchecked until an update or compaction rewrites it",
            dir.display()
        );
    }
}

fn map_file(path: &Path) -> Result<Option<Mmap>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let len = file
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    if len == 0 {
        return Ok(None);
    }
    // SAFETY: index files are written under a temporary name and renamed into
    // place once complete; nothing ever modifies a published file, so the
    // mapping stays valid and unchanged for the life of the `Mmap`.
    #[allow(unsafe_code)]
    let map = unsafe { Mmap::map(&file) }.with_context(|| format!("mmap {}", path.display()))?;
    Ok(Some(map))
}

/// The rules `meta` records: its [`Meta::content_rules`], or
/// [`SkipRules::LEGACY_D2`] exactly for an index from before the field.
/// A spec no rule set of this build produces fails closed.
fn recorded_rules(meta: &Meta) -> Result<SkipRules> {
    match &meta.content_rules {
        None => Ok(SkipRules::LEGACY_D2),
        Some(spec) => SkipRules::from_spec(spec).map_err(|e| {
            refuse(
                RebuildReason::ContentRules,
                anyhow::Error::new(e)
                    .context("index records content rules this build does not know; rebuild it"),
            )
        }),
    }
}

/// Refuse an index built from another manifest (when `fingerprint` is
/// given) or by another builder or gram scheme (always). The second is a
/// [`RebuildReason::Builder`] refusal (`want` is computed from the rules
/// the meta itself records, so it never differs for a config change); the
/// first is not: inside a generation the fingerprint comes from `CURRENT`,
/// which the same writer wrote, so a difference is damage (`refusal.rs`).
fn check_meta(meta: &Meta, fingerprint: Option<&str>, want: &str) -> Result<()> {
    if let Some(fp) = fingerprint
        && fp != meta.manifest_fingerprint
    {
        bail!(
            "index was built from a different manifest (fingerprint {} != {fp}); rebuild it",
            meta.manifest_fingerprint
        );
    }
    if meta.build != want {
        return Err(refuse(
            RebuildReason::Builder,
            anyhow!(
                "index was built by another builder or under other skip rules ({:?}, now \
                 {want:?}); rebuild it",
                meta.build
            ),
        ));
    }
    Ok(())
}

impl Index {
    /// Open the index in `dir`. If `fingerprint` is given, the index must
    /// have been built from a manifest with that fingerprint.
    pub fn open(dir: &Path, fingerprint: Option<&str>) -> Result<Index> {
        Self::open_with(dir, fingerprint, &ReadOptions::default())
    }

    /// [`Index::open`] with `opts` (content verification, counters).
    pub fn open_with(dir: &Path, fingerprint: Option<&str>, opts: &ReadOptions) -> Result<Index> {
        if !dir.join(INDEX_FILE).exists() && dir.join(LEGACY_INDEX_FILE).exists() {
            return Err(refuse(
                RebuildReason::FormatVersion,
                anyhow!("{}: {LEGACY_INDEX_ERROR}", dir.display()),
            ));
        }
        let main = map_file(&dir.join(INDEX_FILE))?
            .with_context(|| format!("{} is empty", dir.join(INDEX_FILE).display()))?;
        let header = Header::decode(&main)?;
        let mut ranges: HashMap<SectionKind, Range<usize>> = HashMap::new();
        for &kind in SectionKind::required(header.format_version) {
            let s = header.section(kind)?;
            if s.flags & FLAG_EXTERNAL != 0 {
                continue;
            }
            let start = usize::try_from(s.offset).context("section offset")?;
            let end = start
                .checked_add(usize::try_from(s.len).context("section length")?)
                .context("section overflow")?;
            ensure!(end <= main.len(), "section {kind:?} runs past end of file");
            ensure!(
                crc32(&main[start..end]) == s.crc,
                "section {kind:?} CRC mismatch (index is corrupt)"
            );
            ranges.insert(kind, start..end);
        }
        let take = |k: SectionKind| ranges.get(&k).cloned().context("missing section range");
        let content_section = header.section(SectionKind::Content)?;
        let content = map_file(&dir.join(CONTENT_FILE))?;
        let content_len = content.as_ref().map_or(0, |m| m.len() as u64);
        ensure!(
            content_len == content_section.len,
            "content file is {content_len} bytes, header says {}",
            content_section.len
        );

        // The scheme comes from the index itself, never from the caller: the
        // planner must cut queries with exactly the table the builder used.
        let scheme = match &header.scheme {
            None => AnyScheme::Trigram,
            Some(sh) => {
                ensure!(
                    sh.gram_scheme_id == SCHEME_SPARSE,
                    "unsupported gram scheme {}",
                    sh.gram_scheme_id
                );
                ensure!(
                    sh.prune_df == 0,
                    "index prunes long grams (prune_df={}); this reader does not support pruning",
                    sh.prune_df
                );
                let table = &main[take(SectionKind::WeightTable)?];
                AnyScheme::Sparse(SparseScheme::from_segment(
                    table,
                    sh.weight_table_hash,
                    sh.max_ngram_len as usize,
                )?)
            }
        };
        let key_width = header.scheme.map_or(4, |sh| sh.key_width as usize);
        let entry_len = header.gram_entry_len();
        // The section's CRC passed: a decoding failure is another writer's
        // shape (or, for non-JSON, a writer no release is: loud).
        let meta: Meta = decode_json(&main[take(SectionKind::Meta)?], Artifact::Meta, "meta")?;
        let rules = recorded_rules(&meta)?;
        check_meta(
            &meta,
            fingerprint,
            &crate::build_provenance_for(&rules, scheme.scheme_id(), scheme.table_hash()),
        )?;
        if let Some(want) = &opts.rules
            && *want != rules
        {
            bail!(
                "index was built under other skip rules ({:?}, required {:?}); rebuild it",
                rules.spec(),
                want.spec()
            );
        }
        let docs = take(SectionKind::Docs)?;
        ensure!(docs.len() % DOC_ENTRY_LEN == 0, "bad doc table");
        let n_docs = u32::try_from(docs.len() / DOC_ENTRY_LEN).context("doc count")?;
        ensure!(
            meta.blobs.len() == n_docs as usize,
            "blob/doc count mismatch"
        );
        let catalog = CatalogRanges {
            node_index: take(SectionKind::CatNodeIndex)?,
            entries: take(SectionKind::CatEntries)?,
            keys: take(SectionKind::CatNodeKeys)?,
            names: take(SectionKind::CatNames)?,
            dirs: take(SectionKind::CatDirs)?,
            files: take(SectionKind::CatFiles)?,
            ref_roots: take(SectionKind::CatRefRoots)?,
        };
        let (n_nodes, _) = catalog.validate(&main, meta.refs.len(), meta.paths.len())?;
        let grams = take(SectionKind::Grams)?;
        ensure!(grams.len() % entry_len == 0, "bad gram table");

        let rd = &main[take(SectionKind::RepoDocs)?];
        let n_repos = read_u32(rd, 0)? as usize;
        ensure!(n_repos == meta.repos.len(), "repo bitmap count mismatch");
        let mut repo_docs = Vec::with_capacity(n_repos);
        let mut at = 4usize;
        for _ in 0..n_repos {
            let len = usize::try_from(read_u64(rd, at)?).context("bitmap length")?;
            at += 8;
            let bytes = rd.get(at..at + len).context("truncated repo bitmaps")?;
            repo_docs.push(RoaringBitmap::deserialize_from(bytes).context("repo bitmap")?);
            at += len;
        }
        let repo_lookup = meta
            .repos
            .iter()
            .enumerate()
            .map(|(i, r)| (r.clone(), i as u32))
            .collect();
        let doc_sums = if has_doc_sums(header.format_version) {
            let r = take(SectionKind::DocSums)?;
            ensure!(
                r.len() == n_docs as usize * DOC_SUM_LEN,
                "per-document sum table has {} bytes for {n_docs} docs",
                r.len()
            );
            Some(r)
        } else {
            log_unsummed_once(dir, header.format_version);
            None
        };

        let check = doc_sums.is_some() && opts.verify == ContentVerify::FirstRead;
        let checked_docs = if check { n_docs } else { 0 };
        Ok(Index {
            postings: take(SectionKind::Postings)?,
            main,
            content,
            header,
            meta,
            rules,
            scheme,
            key_width,
            entry_len,
            grams,
            docs,
            catalog,
            n_nodes,
            upward: std::sync::OnceLock::new(),
            repo_docs,
            repo_lookup,
            n_docs,
            doc_sums,
            hashed: AtomicU64::new(0),
            scrubbed: AtomicU64::new(0),
            verified: bitset(checked_docs),
            bad: bitset(checked_docs),
            check,
            counters: opts.counters.clone(),
            ranks: std::sync::OnceLock::new(),
        })
    }

    /// Check the content file's CRC (reads all content).
    pub fn verify_content(&self) -> Result<()> {
        let s = self.header.section(SectionKind::Content)?;
        let got = crc32(self.content.as_deref().unwrap_or(&[]));
        ensure!(got == s.crc, "content CRC mismatch (index is corrupt)");
        Ok(())
    }

    /// Metadata.
    pub fn meta(&self) -> &Meta {
        &self.meta
    }

    /// The skip rules the index was built under (recorded in its
    /// metadata; checked against its provenance on open).
    pub fn content_rules(&self) -> &SkipRules {
        &self.rules
    }

    /// Canonical-order ranks: `.0[ref]` orders refs by (repo id, ref name)
    /// and `.1[path]` orders paths by path string, both bytewise, so
    /// sorting occurrences by `(ref rank, path rank)` is sorting them by
    /// [`lanternfish_core::GroupKey`]. Computed once, on first use.
    pub fn canonical_ranks(&self) -> (&[u32], &[u32]) {
        let (r, p) = self.ranks.get_or_init(|| {
            let m = &self.meta;
            let mut refs: Vec<u32> = (0..m.refs.len() as u32).collect();
            refs.sort_by(|&a, &b| {
                let (ra, rb) = (&m.refs[a as usize], &m.refs[b as usize]);
                (m.repos[ra.repo as usize].as_str(), ra.name.as_str())
                    .cmp(&(m.repos[rb.repo as usize].as_str(), rb.name.as_str()))
            });
            let mut paths: Vec<u32> = (0..m.paths.len() as u32).collect();
            paths.sort_by(|&a, &b| m.paths[a as usize].cmp(&m.paths[b as usize]));
            let invert = |order: Vec<u32>| {
                let mut rank = vec![0u32; order.len()];
                for (i, x) in order.into_iter().enumerate() {
                    rank[x as usize] = i as u32;
                }
                rank
            };
            (invert(refs), invert(paths))
        });
        (r, p)
    }

    /// Number of documents (unique blobs).
    pub fn n_docs(&self) -> u32 {
        self.n_docs
    }

    /// The gram scheme the index was built with (from its header).
    pub fn scheme(&self) -> &AnyScheme {
        &self.scheme
    }

    /// Index format version.
    pub fn format_version(&self) -> u32 {
        self.header.format_version
    }

    /// Number of distinct grams.
    pub fn n_grams(&self) -> usize {
        self.grams.len() / self.entry_len
    }

    /// Bytes of the gram table (the dictionary).
    pub fn gram_table_bytes(&self) -> usize {
        self.grams.len()
    }

    /// Byte length of a section (the content section's is the content file's).
    pub fn section_len(&self, kind: SectionKind) -> Result<u64> {
        Ok(self.header.section(kind)?.len)
    }

    /// Bytes of the postings section.
    pub fn postings_bytes(&self) -> usize {
        self.postings.len()
    }

    /// Repo index for a repo id.
    pub fn repo_index(&self, repo_id: &str) -> Option<u32> {
        self.repo_lookup.get(repo_id).copied()
    }

    /// Docs that occur (indexed) in a repo.
    pub fn repo_docs(&self, repo: u32) -> &RoaringBitmap {
        &self.repo_docs[repo as usize]
    }

    /// The `i`-th gram table entry.
    pub fn gram_entry(&self, i: usize) -> Result<GramEntry> {
        let b = &self.main[self.grams.clone()];
        let at = i * self.entry_len;
        ensure!(
            at + self.entry_len <= b.len(),
            "gram entry {i} out of range"
        );
        Ok(if self.entry_len == GRAM_ENTRY_LEN_U64 {
            GramEntry {
                gram: read_u64(b, at)?,
                df: read_u32(b, at + 8)?,
                encoding: Encoding::from_u8(b[at + 12])?,
                len: read_u32(b, at + 16)?,
                offset: read_u64(b, at + 24)?,
            }
        } else {
            GramEntry {
                gram: u64::from(read_u32(b, at)?),
                df: read_u32(b, at + 4)?,
                encoding: Encoding::from_u8(b[at + 8])?,
                len: read_u32(b, at + 12)?,
                offset: read_u64(b, at + 16)?,
            }
        })
    }

    /// Look a gram key up in the sorted table. The key type must match the
    /// index's key width (`u32` for trigram indexes, `u64` for sparse ones),
    /// and the key must come from [`Index::scheme`]: a width check cannot tell
    /// two sparse schemes apart, so this is crate-private (G1).
    pub(crate) fn lookup<K: GramKey>(&self, gram: K) -> Result<Option<GramEntry>> {
        ensure!(
            K::WIDTH == self.key_width,
            "{}-byte gram key looked up in an index with {}-byte keys",
            K::WIDTH,
            self.key_width
        );
        let b = &self.main[self.grams.clone()];
        let (mut lo, mut hi) = (0usize, self.n_grams());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let at = mid * self.entry_len;
            let g = K::read_le(&b[at..at + K::WIDTH]);
            match g.cmp(&gram) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return self.gram_entry(mid).map(Some),
            }
        }
        Ok(None)
    }

    /// The postings list of an entry.
    pub fn postings(&self, e: &GramEntry) -> Result<Postings<'_>> {
        if e.encoding == Encoding::Inline {
            ensure!(e.df == 1 && e.len == 0, "bad inline postings entry");
            let doc = u32::try_from(e.offset).context("inline doc id")?;
            ensure!(doc < self.n_docs, "inline doc id out of range");
            return Ok(Postings::Single(doc));
        }
        let p = &self.main[self.postings.clone()];
        let start = usize::try_from(e.offset).context("postings offset")?;
        let bytes = p
            .get(start..start + e.len as usize)
            .context("postings list out of range")?;
        let list = Postings::parse(e.encoding, bytes)?;
        ensure!(list.len() == e.df as usize, "postings df mismatch");
        Ok(list)
    }

    /// Evaluate a plan to candidate docs (ascending). `None` means every
    /// document is a candidate (the plan has no usable grams). Gram lists
    /// inside a conjunction are intersected rarest first.
    pub(crate) fn eval<K: GramKey>(&self, q: &GramQuery<K>) -> Result<Option<Vec<u32>>> {
        match q {
            GramQuery::All => Ok(None),
            GramQuery::Gram(g) => match self.lookup(*g)? {
                None => Ok(Some(Vec::new())),
                Some(e) => self.postings(&e)?.to_vec().map(Some),
            },
            GramQuery::Or(xs) => {
                let mut acc: Vec<u32> = Vec::new();
                for x in xs {
                    match self.eval(x)? {
                        None => return Ok(None),
                        Some(v) => acc = codec::union_sorted(&acc, &v),
                    }
                }
                Ok(Some(acc))
            }
            GramQuery::And(xs) => {
                let mut grams = Vec::new();
                let mut subs: Vec<Vec<u32>> = Vec::new();
                for x in xs {
                    if let GramQuery::Gram(g) = x {
                        match self.lookup(*g)? {
                            // A required gram that no document has: nothing matches.
                            None => return Ok(Some(Vec::new())),
                            Some(e) => grams.push(e),
                        }
                    } else if let Some(v) = self.eval(x)? {
                        if v.is_empty() {
                            return Ok(Some(v));
                        }
                        subs.push(v);
                    }
                }
                grams.sort_by_key(|e| e.df);
                subs.sort_by_key(Vec::len);
                // Start from the smallest input: the rarest gram or the
                // smallest sub-result.
                let start_with_sub = match (grams.first(), subs.first()) {
                    (None, None) => return Ok(None),
                    (Some(e), Some(s)) => (e.df as usize) > s.len(),
                    (None, Some(_)) => true,
                    (Some(_), None) => false,
                };
                let mut grams = grams.into_iter();
                let mut subs = subs.into_iter();
                let mut cands = if start_with_sub {
                    subs.next().unwrap_or_default()
                } else {
                    let e = grams.next().context("gram vanished")?;
                    self.postings(&e)?.to_vec()?
                };
                for s in subs {
                    if cands.is_empty() {
                        break;
                    }
                    cands = codec::intersect_sorted(&cands, &s);
                }
                for e in grams {
                    if cands.is_empty() {
                        break;
                    }
                    self.postings(&e)?.retain_in(&mut cands)?;
                }
                Ok(Some(cands))
            }
        }
    }

    /// Content of a doc, checked against its per-document sum (formats 7
    /// and 8) at its first read through this mapping: a mismatch is a
    /// [`ContentCorrupt`] error, never bytes, and the doc stays bad in
    /// this mapping. Later reads skip the hash (the scrub,
    /// [`crate::scrub`], re-checks). Every reader of content goes through
    /// here.
    pub fn content(&self, doc: u32) -> Result<&[u8]> {
        let bytes = self.content_unchecked(doc)?;
        if !self.check {
            return Ok(bytes);
        }
        if bit(&self.verified, doc) && !bit(&self.bad, doc) {
            // Steady state: two atomic loads. The scrub sets bad before it
            // clears verified, so between the two a doc is verified and
            // bad: the bad bit wins.
            return Ok(bytes);
        }
        if bit(&self.bad, doc) {
            return Err(self.corrupt(doc));
        }
        self.hashed.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        if !self.sum_matches(doc, bytes)? {
            if set_bit(&self.bad, doc)
                && let Some(c) = &self.counters
            {
                c.read_failures.fetch_add(1, Ordering::Relaxed);
            }
            return Err(self.corrupt(doc));
        }
        if set_bit(&self.verified, doc)
            && let Some(c) = &self.counters
        {
            c.docs_verified.fetch_add(1, Ordering::Relaxed);
            c.bytes_verified
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        // The scrub may have found this doc bad between the hash and the
        // set (the bytes changed under the mapping): its mark wins, and the
        // verified bit is taken back so the fast path above never serves
        // it.
        if bit(&self.bad, doc) {
            clear_bit(&self.verified, doc);
            return Err(self.corrupt(doc));
        }
        Ok(bytes)
    }

    /// The background scrub's check of one doc: hash its bytes as mapped
    /// now, whatever this mapping's check state. On a mismatch the doc is
    /// marked bad (every later read through this mapping fails with
    /// [`ContentCorrupt`]) and the error is returned. `Ok` without sums.
    pub fn scrub_doc(&self, doc: u32) -> Result<std::result::Result<u64, ContentCorrupt>> {
        let bytes = self.content_unchecked(doc)?;
        if !self.check {
            return Ok(Ok(0));
        }
        self.scrubbed
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        if let Some(c) = &self.counters {
            c.scrub_docs.fetch_add(1, Ordering::Relaxed);
            c.scrub_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        if self.sum_matches(doc, bytes)? {
            return Ok(Ok(bytes.len() as u64));
        }
        if set_bit(&self.bad, doc)
            && let Some(c) = &self.counters
        {
            c.scrub_failures.fetch_add(1, Ordering::Relaxed);
        }
        clear_bit(&self.verified, doc);
        Ok(Err(self.corrupt_value(doc)))
    }

    fn sum_matches(&self, doc: u32, bytes: &[u8]) -> Result<bool> {
        let sums = self.doc_sums.as_ref().context("no doc sums")?;
        let at = sums.start + doc as usize * DOC_SUM_LEN;
        let want = self
            .main
            .get(at..at + DOC_SUM_LEN)
            .context("doc out of range")?;
        Ok(doc_sum(bytes) == want)
    }

    fn corrupt_value(&self, doc: u32) -> ContentCorrupt {
        ContentCorrupt {
            doc,
            blob: self
                .meta
                .blobs
                .get(doc as usize)
                .cloned()
                .unwrap_or_default(),
        }
    }

    fn corrupt(&self, doc: u32) -> anyhow::Error {
        anyhow::Error::new(self.corrupt_value(doc))
    }

    fn content_unchecked(&self, doc: u32) -> Result<&[u8]> {
        let (off, len) = self.doc_entry(doc)?;
        if len == 0 {
            return Ok(&[]);
        }
        let c = self.content.as_deref().context("content file missing")?;
        c.get(off..off + len).context("content out of range")
    }

    fn doc_entry(&self, doc: u32) -> Result<(usize, usize)> {
        ensure!(doc < self.n_docs, "doc {doc} out of range");
        let b = &self.main[self.docs.clone()];
        let at = doc as usize * DOC_ENTRY_LEN;
        let off = usize::try_from(read_u64(b, at)?).context("content offset")?;
        let len = usize::try_from(read_u64(b, at + 8)?).context("content length")?;
        Ok((off, len))
    }

    /// Byte length of a doc's content, from the (CRC-checked) doc table,
    /// without reading or checking the content.
    pub fn content_len(&self, doc: u32) -> Result<u64> {
        Ok(self.doc_entry(doc)?.1 as u64)
    }

    /// This index has per-document sums (format 7 or 8; written whatever
    /// the read mode).
    pub fn has_doc_sums(&self) -> bool {
        self.doc_sums.is_some()
    }

    /// Test seam (`test-seams` builds only): set `doc`'s bad bit and leave
    /// its verified bit, the state between the scrub's two stores.
    #[cfg(feature = "test-seams")]
    pub fn test_mark_bad_only(&self, doc: u32) {
        set_bit(&self.bad, doc);
    }

    /// [`Index::content`] checks sums here: they exist and the read mode
    /// is [`ContentVerify::FirstRead`].
    pub fn checks_content(&self) -> bool {
        self.check
    }

    /// Content bytes hashed by [`Index::content`] since open (first
    /// reads through this mapping only).
    pub fn hashed_bytes(&self) -> u64 {
        self.hashed.load(Ordering::Relaxed)
    }

    /// Content bytes hashed by [`Index::scrub_doc`] since open.
    pub fn scrubbed_bytes(&self) -> u64 {
        self.scrubbed.load(Ordering::Relaxed)
    }

    /// The catalog, with its upward links (built on first use: one pass
    /// over the node entries).
    pub fn catalog(&self) -> Result<CatalogView<'_>> {
        let up = match self.upward.get() {
            Some(up) => up,
            None => {
                let built = Upward::build(
                    &self.main,
                    &self.catalog,
                    self.n_nodes,
                    self.n_docs,
                    u32::try_from(self.meta.refs.len()).context("ref count")?,
                )?;
                self.upward.get_or_init(|| built)
            }
        };
        CatalogView::new(&self.main, &self.catalog, self.n_nodes, up)
    }

    /// An expander from docs to `(ref, path)` occurrences. It memoizes tree
    /// placements, so use one for all the docs of a query.
    pub fn expander(&self) -> Result<Expander<'_>> {
        Ok(Expander::new(self.catalog()?))
    }

    /// The (ref index, path index) occurrences of a doc, sorted. For many
    /// docs, reuse one [`Index::expander`] instead.
    pub fn occurrences(&self, doc: u32) -> Result<Vec<(u32, u32)>> {
        let mut out = Vec::new();
        self.expander()?.occurrences(doc, &mut out)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(fp: &str, build: &str) -> Meta {
        Meta {
            manifest_fingerprint: fp.into(),
            build: build.into(),
            tier: "t".into(),
            repos: Vec::new(),
            refs: Vec::new(),
            paths: Vec::new(),
            blobs: Vec::new(),
            content_rules: None,
        }
    }

    /// An index from before `content_rules` existed reads as LEGACY_D2
    /// exactly, and its provenance still checks.
    #[test]
    fn missing_content_rules_read_as_legacy_d2() {
        let old: Meta = serde_json::from_str(
            r#"{"manifest_fingerprint":"fp","build":"b","tier":"t","repos":[],"refs":[],"paths":[],"blobs":[]}"#,
        )
        .unwrap();
        assert_eq!(old.content_rules, None);
        assert_eq!(recorded_rules(&old).unwrap(), SkipRules::LEGACY_D2);
        let legacy = crate::build_provenance(&SkipRules::LEGACY_D2);
        let m = meta("fp", &legacy);
        let rules = recorded_rules(&m).unwrap();
        check_meta(&m, None, &crate::build_provenance(&rules)).unwrap();
        // The field is written for every new index, and a LEGACY_D2 one
        // keeps the pre-lane provenance string byte for byte.
        assert!(legacy.ends_with(
            "skip_rules=d6e29726d1780111bdbfe267eb345762280c0757a10eb643e171fdb2b0c01d00"
        ));
    }

    /// The recorded rules must agree with the provenance: a spec edited to
    /// another cap (or one this build cannot produce) fails closed.
    #[test]
    fn recorded_rules_are_checked_against_provenance() {
        let two = SkipRules::with_max_content_bytes(2 << 20).unwrap();
        let mut m = meta("fp", &crate::build_provenance(&two));
        m.content_rules = Some(two.spec());
        let r = recorded_rules(&m).unwrap();
        assert_eq!(r, two);
        check_meta(&m, None, &crate::build_provenance(&r)).unwrap();
        m.content_rules = Some(SkipRules::LEGACY_D2.spec());
        let r = recorded_rules(&m).unwrap();
        assert!(check_meta(&m, None, &crate::build_provenance(&r)).is_err());
        m.content_rules = Some(lanternfish_core::RulesSpec {
            max_content_bytes: 0,
            binary_probe_len: 8192,
            always_index_content: vec![],
            never_index_content: vec![],
        });
        assert!(recorded_rules(&m).is_err());
        // Globs are recorded and checked the same way; a recorded pattern
        // that does not compile fails closed.
        let g = two
            .clone()
            .with_globs(vec!["big/**".into()], vec!["vendor/**".into()])
            .unwrap();
        let mut m = meta("fp", &crate::build_provenance(&g));
        m.content_rules = Some(g.spec());
        assert_eq!(recorded_rules(&m).unwrap(), g);
        check_meta(&m, None, &crate::build_provenance(&g)).unwrap();
        // The same cap without the globs is other rules.
        m.content_rules = Some(two.spec());
        let r = recorded_rules(&m).unwrap();
        assert!(check_meta(&m, None, &crate::build_provenance(&r)).is_err());
        let mut spec = g.spec();
        spec.never_index_content = vec!["src/{a".into()];
        m.content_rules = Some(spec);
        assert!(recorded_rules(&m).is_err());
    }

    /// A binary from before this lane decodes `Meta` ignoring the new
    /// field and requires `build == its own provenance`, which is
    /// `build_provenance(&LEGACY_D2)` (the old constant's fingerprint is
    /// pinned to the same value). This replays exactly that check: a
    /// LEGACY_D2 index from the new builder opens, a 2 MiB one is refused.
    /// (Reasoned from the unchanged `check_meta`; no old binary is run.)
    #[test]
    fn an_old_binary_fails_closed_on_a_new_index() {
        let old_want = crate::build_provenance(&SkipRules::LEGACY_D2);
        let two = SkipRules::with_max_content_bytes(2 << 20).unwrap();
        for (rules, opens) in [(SkipRules::LEGACY_D2, true), (two, false)] {
            let mut m = meta("fp", &crate::build_provenance(&rules));
            m.content_rules = Some(rules.spec());
            let json = serde_json::to_string(&m).unwrap();
            // The old `Meta` had no `content_rules` and no
            // `deny_unknown_fields`: the field is ignored.
            let mut v: serde_json::Value = serde_json::from_str(&json).unwrap();
            v.as_object_mut().unwrap().remove("content_rules");
            let as_old: Meta = serde_json::from_value(v).unwrap();
            assert_eq!(check_meta(&as_old, None, &old_want).is_ok(), opens);
        }
    }

    #[test]
    fn meta_provenance_is_required() {
        let rules = SkipRules::LEGACY_D2;
        let now = crate::build_provenance(&rules);
        check_meta(&meta("fp", &now), Some("fp"), &now).unwrap();
        check_meta(&meta("fp", &now), None, &now).unwrap();
        assert!(check_meta(&meta("other", &now), Some("fp"), &now).is_err());
        // A sparse index's provenance names its scheme and table.
        let sparse = crate::build_provenance_for(&rules, crate::scheme::SCHEME_SPARSE, 0xabc);
        assert!(sparse.starts_with(&now) && sparse.ends_with("table=0000000000000abc"));
        assert!(check_meta(&meta("fp", &sparse), None, &now).is_err());
        assert!(check_meta(&meta("fp", &now), None, &sparse).is_err());
        assert_eq!(
            crate::build_provenance_for(&rules, crate::scheme::SCHEME_TRIGRAM, 0),
            now
        );
        // Another builder or skip rules, or an index from before the field
        // existed (decoded as empty), never reopens, even unfingerprinted.
        for stale in ["lanternfish-index-0|fold=1|skip_rules=old", ""] {
            let err = check_meta(&meta("fp", stale), None, &now).unwrap_err();
            assert_eq!(
                crate::refusal::needs_rebuild(&err),
                Some(crate::refusal::RebuildReason::Builder)
            );
            let err = format!("{err:#}");
            assert!(err.contains("skip rules"), "{err}");
        }
        let old: Meta = serde_json::from_str(
            r#"{"manifest_fingerprint":"fp","tier":"t","repos":[],"refs":[],"paths":[],"blobs":[]}"#,
        )
        .unwrap();
        assert_eq!(old.build, "");
        assert!(now.contains(&rules.fingerprint()));
        // Another cap is other rules: it never reopens as this one.
        let two = SkipRules::with_max_content_bytes(2 << 20).unwrap();
        let err = format!(
            "{:#}",
            check_meta(&meta("fp", &crate::build_provenance(&two)), None, &now).unwrap_err()
        );
        assert!(err.contains("skip rules"), "{err}");
    }

    /// A directory still holding the pre-rename index file asks for a
    /// rebuild rather than reporting a missing file.
    #[test]
    fn legacy_index_dir_asks_for_a_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LEGACY_INDEX_FILE), b"TRIGREPI").unwrap();
        let err = format!("{:#}", Index::open(dir.path(), None).unwrap_err());
        assert!(err.contains("rebuild the index"), "{err}");
    }
}

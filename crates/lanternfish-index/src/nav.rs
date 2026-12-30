//! Nav sidecars in the index path (docs/design/nav.md §6, slice 2): the
//! `nav.lfnav` file of each segment, built by `index`, `update` and
//! `compact` before publish, and the generation-wide read side.
//!
//! **Build.** [`NavBuild`] carries the limits and the parse backend. A
//! segment's records are one per `(doc, grammar)` over the grammars of its
//! occurrences' **file names** ([`lanternfish_nav::grammar_of`] reads the
//! last path segment only):
//! - a base: from the catalog's tree entries (one pass over unique
//!   entries, not refs x paths);
//! - an overlay: from the adds. An add that points at a **base** doc under
//!   a grammar the base file lacks (`a.txt` renamed `a.go`) gets a
//!   `base_doc` record in the overlay file.
//!
//! Records are reused by `(BlobKey, grammar)` from the previous files of
//! the generation (the previous overlay for an update; the base and the
//! overlay for a compaction) when the nav scheme matches. `timeout` and
//! `crash` records are reused like any other: a `timeout` is re-parsed
//! only by a worker backend whose backstop is larger than the one the
//! record stores (§6.4, A5). The in-process backend never re-parses one
//! (it has no backstop, and a looping scanner would hang it: F16).
//!
//! **Availability is generation-wide** (§6.5): nav is available only if
//! every segment the generation names has a valid `nav.lfnav`, bound to
//! that segment, under the caller's nav scheme ([`NavView`]). The writers
//! use the same rule: an update builds overlay nav only when the current
//! generation is nav-available, so nav never turns on at an update
//! publish (As built C3).
//!
//! **Infrastructure failures** ([`lanternfish_nav::NavInfraError`]) never
//! degrade some blobs (A2, O20): a first build or a compaction of a
//! nav-unavailable generation publishes without nav; an update or a
//! compaction of a nav-available generation is not published (an error).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use lanternfish_nav::file::{self, NavFile};
use lanternfish_nav::{
    Grammar, NavInfraError, NavLimits, NavRecord, ParseBackend, ParseItem, Status, WorkerCommand,
    WorkerConfig, grammar_of, nav_scheme, parse_all,
};

use crate::catalog::TREE_BIT;
use crate::format::{Header, INDEX_FILE};
use crate::generation::{GDoc, Generation};
use crate::reader::Index;
use crate::scip::publish::{self, STAGING_DIR};
use crate::scip::table;
use crate::snapshot::{BASE_IN_PLACE, OVERLAY_FILE, OverlayData, RefSource, fsync, write_synced};

/// The nav file of a segment directory.
pub const NAV_FILE: &str = "nav.lfnav";
/// Its temporary name while it is written.
pub const NAV_TMP_FILE: &str = "nav.lfnav.tmp";

/// How to build nav sidecars: the deterministic limits (part of the nav
/// scheme) and where to parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavBuild {
    pub limits: NavLimits,
    pub backend: ParseBackend,
}

impl NavBuild {
    /// Default limits, `backend`.
    pub fn new(backend: ParseBackend) -> Self {
        NavBuild {
            limits: NavLimits::default(),
            backend,
        }
    }

    /// Default limits, in-process parsing (tests and the leak suite).
    pub fn in_process() -> Self {
        Self::new(ParseBackend::InProcess)
    }

    /// Default limits, worker processes started as `command` with the
    /// default [`WorkerConfig`].
    pub fn worker(command: WorkerCommand) -> Self {
        Self::new(ParseBackend::Worker(WorkerConfig::new(command)))
    }

    /// The nav scheme of these limits.
    pub fn scheme(&self) -> [u8; 32] {
        nav_scheme(&self.limits)
    }

    /// Whether a reused `timeout` record that ran under `backstop_ms` is
    /// parsed again: only by a worker backend with a larger backstop.
    fn retries_timeout(&self, backstop_ms: u32) -> bool {
        match &self.backend {
            ParseBackend::Worker(c) => c.backstop.as_millis() > u128::from(backstop_ms),
            ParseBackend::InProcess => false,
        }
    }
}

/// The bytes of `<seg>/lanternfish.idx`'s header and section table (the
/// header CRC covers both, and the table carries every section's CRC).
pub fn index_header_bytes(seg: &Path) -> Result<Vec<u8>> {
    let path = seg.join(INDEX_FILE);
    let mut f = fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
    // The longest header: the v2 fields and 64 sections (`Header::decode`).
    let mut buf = Vec::with_capacity(4096);
    f.by_ref()
        .take(4096)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {}", path.display()))?;
    let h = Header::decode(&buf).with_context(|| format!("decoding {}", path.display()))?;
    let n = Header::encoded_len_for(h.format_version, h.sections.len());
    buf.truncate(n);
    Ok(buf)
}

/// The binding of the base segment in `seg`.
pub fn base_binding(seg: &Path) -> Result<[u8; 32]> {
    Ok(file::base_binding(&index_header_bytes(seg)?))
}

/// The binding of an overlay segment in `seg` over `base`. `has_index`:
/// the overlay has index files (overlay docs).
pub fn overlay_binding(base: &[u8; 32], seg: &Path, has_index: bool) -> Result<[u8; 32]> {
    let json = fs::read(seg.join(OVERLAY_FILE))
        .with_context(|| format!("reading {}", seg.join(OVERLAY_FILE).display()))?;
    let header = if has_index {
        Some(index_header_bytes(seg)?)
    } else {
        None
    };
    Ok(file::overlay_binding(base, header.as_deref(), &json))
}

/// Read `<seg>/nav.lfnav` if it exists, parses and is bound to `binding`.
/// A missing file, or one that does not parse or is bound elsewhere (a
/// planted, corrupt or mispaired file, R13), is "absent" (`Ok(None)`),
/// with a log line when a file was there. Any **other** read error is an
/// `Err` (LOW finding 6, design §18.5): an environmental I/O error must
/// fail the open, as an unreadable index file does, never turn into a nav
/// state. Treated as absent, it would publish or serve a nav-unavailable
/// generation at whichever publish hit it, which may be private-only.
fn read_bound(seg: &Path, binding: &[u8; 32]) -> Result<Option<NavFile>> {
    let path = seg.join(NAV_FILE);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    Ok(match NavFile::parse(bytes) {
        Ok(f) if f.binding() == binding => Some(f),
        Ok(_) => {
            eprintln!(
                "lanternfish nav: {} is bound to another segment, treated as absent",
                path.display()
            );
            None
        }
        Err(e) => {
            eprintln!(
                "lanternfish nav: {}: {e}; treated as absent",
                path.display()
            );
            None
        }
    })
}

/// What a nav lookup found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavLookup {
    /// The record of `(doc, grammar)`.
    Record(NavRecord),
    /// The generation is not nav-available (served as `nav_unavailable`
    /// for every row; not counted per row).
    Unavailable,
    /// The generation is nav-available but has no record for this
    /// `(doc, grammar)`: a builder bug, served as `nav_unavailable`,
    /// counted ([`NavView::missing_records`]) and logged.
    Missing,
    /// The record did not decode against the doc's content: served as
    /// `nav_unavailable`, counted ([`NavView::invalid_records`]).
    Invalid,
}

/// The nav files of one generation, read once at open (§7.3: a pinned
/// generation's nav state never changes after this). Owned, so a server
/// snapshot can hold it next to its [`Generation`]; each file is shared
/// with its segment's cache ([`crate::generation::Segment`]), so a refresh
/// that reuses a segment does not read or check its file again.
/// Availability is decided here, per generation, from every segment's
/// file and the scheme: a cached file never decides it for another
/// generation.
#[derive(Debug)]
pub struct NavState {
    scheme: [u8; 32],
    base: Option<Arc<NavFile>>,
    /// `None` without an overlay.
    overlay: Option<Option<Arc<NavFile>>>,
    n_base_docs: GDoc,
    number: u64,
    missing: AtomicU64,
    invalid: AtomicU64,
}

impl NavState {
    /// Read and bind the nav files of `g`, for nav scheme `scheme`. A file
    /// that is missing, corrupt or bound elsewhere is absent. An I/O error
    /// (reading a nav file, or the index header or `overlay.json` a
    /// binding is computed from) fails the open (LOW finding 6, §18.5):
    /// a writer then publishes nothing and a server refresh keeps the old
    /// generation, so an environmental error never becomes a nav state.
    pub fn open(g: &Generation, scheme: [u8; 32]) -> Result<NavState> {
        let (base_rel, ov) = match g.record() {
            Some(r) => (r.base.dir.clone(), r.overlay.clone()),
            None => (BASE_IN_PLACE.to_owned(), None),
        };
        let base_dir = g.dir().join(&base_rel);
        let base_bind = base_binding(&base_dir)
            .with_context(|| format!("nav: base binding of {}", base_dir.display()))?;
        let base = g
            .base_segment()
            .nav_file(base_bind, || read_bound(&base_dir, &base_bind))?;
        let overlay = match ov {
            None => None,
            Some(o) => {
                let seg = g.dir().join(&o.dir);
                let b = overlay_binding(&base_bind, &seg, o.docs > 0)
                    .with_context(|| format!("nav: overlay binding of {}", seg.display()))?;
                Some(match g.overlay_segment() {
                    Some(s) => s.nav_file(b, || read_bound(&seg, &b))?,
                    None => None,
                })
            }
        };
        Ok(NavState {
            scheme,
            base,
            overlay,
            n_base_docs: g.n_base_docs(),
            number: g.number(),
            missing: AtomicU64::new(0),
            invalid: AtomicU64::new(0),
        })
    }

    /// The scheme this state was opened under.
    pub fn scheme(&self) -> &[u8; 32] {
        &self.scheme
    }

    /// Whether nav is available for the whole generation: every segment
    /// has a bound file under this state's scheme (§6.5).
    pub fn available(&self) -> bool {
        let ok = |f: &Option<Arc<NavFile>>| f.as_ref().is_some_and(|f| *f.scheme() == self.scheme);
        ok(&self.base) && self.overlay.as_ref().is_none_or(ok)
    }

    /// The base segment's bound file under this state's scheme.
    fn base_file(&self) -> Option<&NavFile> {
        self.base.as_deref().filter(|f| *f.scheme() == self.scheme)
    }

    /// The overlay's bound file under this state's scheme.
    fn overlay_file(&self) -> Option<&NavFile> {
        self.overlay
            .as_ref()
            .and_then(Option::as_deref)
            .filter(|f| *f.scheme() == self.scheme)
    }

    /// The record of `(d, grammar)` in `g`, which must be the generation
    /// this state was opened on (§6.5 lookup order): for a base doc, the
    /// overlay's `base_doc` records first, then the base file; for an
    /// overlay doc, the overlay file.
    pub fn lookup(&self, g: &Generation, d: GDoc, grammar: Grammar) -> NavLookup {
        if !self.available() {
            return NavLookup::Unavailable;
        }
        let nb = self.n_base_docs;
        let bytes = if d < nb {
            self.overlay_file()
                .and_then(|f| f.lookup(true, d, grammar))
                .or_else(|| self.base_file().and_then(|f| f.lookup(false, d, grammar)))
        } else {
            self.overlay_file()
                .and_then(|f| f.lookup(false, d - nb, grammar))
        };
        let Some(bytes) = bytes else {
            self.missing.fetch_add(1, Ordering::Relaxed);
            eprintln!(
                "lanternfish nav: no record for doc {d} ({}) in generation {}",
                grammar.name(),
                self.number
            );
            return NavLookup::Missing;
        };
        let len = match g.content_len(d) {
            Ok(n) => n,
            Err(_) => {
                self.invalid.fetch_add(1, Ordering::Relaxed);
                return NavLookup::Invalid;
            }
        };
        match NavRecord::decode(bytes, len) {
            Ok(r) => NavLookup::Record(r),
            Err(e) => {
                self.invalid.fetch_add(1, Ordering::Relaxed);
                eprintln!("lanternfish nav: doc {d} ({}): {e}", grammar.name());
                NavLookup::Invalid
            }
        }
    }

    /// Lookups that found no record on a nav-available generation.
    pub fn missing_records(&self) -> u64 {
        self.missing.load(Ordering::Relaxed)
    }

    /// Lookups whose record did not decode.
    pub fn invalid_records(&self) -> u64 {
        self.invalid.load(Ordering::Relaxed)
    }

    /// Bytes of the generation's bound nav files.
    pub fn file_bytes(&self) -> u64 {
        let b = self.base.as_ref().map_or(0, |f| f.byte_len() as u64);
        let o = self
            .overlay
            .as_ref()
            .and_then(Option::as_ref)
            .map_or(0, |f| f.byte_len() as u64);
        b + o
    }
}

/// A [`NavState`] together with the generation it was opened on (the
/// writers' and the CLI's form).
#[derive(Debug)]
pub struct NavView<'g> {
    g: &'g Generation,
    state: NavState,
}

impl<'g> NavView<'g> {
    /// [`NavState::open`] on `g`.
    pub fn open(g: &'g Generation, scheme: [u8; 32]) -> Result<NavView<'g>> {
        Ok(NavView {
            g,
            state: NavState::open(g, scheme)?,
        })
    }

    /// [`NavState::available`].
    pub fn available(&self) -> bool {
        self.state.available()
    }

    fn base_file(&self) -> Option<&NavFile> {
        self.state.base_file()
    }

    fn overlay_file(&self) -> Option<&NavFile> {
        self.state.overlay_file()
    }

    /// [`NavState::lookup`] on this view's generation.
    pub fn lookup(&self, d: GDoc, grammar: Grammar) -> NavLookup {
        self.state.lookup(self.g, d, grammar)
    }

    /// [`NavState::missing_records`].
    pub fn missing_records(&self) -> u64 {
        self.state.missing_records()
    }

    /// [`NavState::invalid_records`].
    pub fn invalid_records(&self) -> u64 {
        self.state.invalid_records()
    }

    /// [`NavState::file_bytes`].
    pub fn file_bytes(&self) -> u64 {
        self.state.file_bytes()
    }
}

/// Records available for reuse, by `(blob key, grammar code)`.
#[derive(Debug, Default)]
pub(crate) struct Reuse {
    map: HashMap<(String, u8), Vec<u8>>,
}

impl Reuse {
    /// Add every record of `f` (which must be under the build's scheme).
    /// `base_blobs` names the base docs (`base_doc` entries, and every
    /// entry of a base file); `local_blobs` the file's own docs.
    pub(crate) fn add(&mut self, f: &NavFile, base_blobs: &[String], local_blobs: &[String]) {
        for (e, rec) in f.entries() {
            let blobs = if e.base_doc { base_blobs } else { local_blobs };
            if let Some(b) = blobs.get(e.doc as usize) {
                self.map
                    .entry((b.clone(), e.grammar.code()))
                    .or_insert_with(|| rec.to_vec());
            }
        }
    }
}

/// One `(doc, grammar)` a segment needs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Need<'a> {
    pub doc: u32,
    pub grammar: Grammar,
    pub base_doc: bool,
    pub blob: &'a str,
    pub content: &'a [u8],
}

/// The `(doc, grammar)` pairs of a base index: every indexed tree entry's
/// name through [`grammar_of`].
pub(crate) fn base_pairs(ix: &Index) -> Result<BTreeSet<(u32, Grammar)>> {
    let cat = ix.catalog()?;
    let mut out = BTreeSet::new();
    let mut names: HashMap<u32, Option<Grammar>> = HashMap::new();
    for n in 0..cat.n_nodes() {
        for (name, child) in cat.entries(n)? {
            if child & TREE_BIT != 0 {
                continue;
            }
            let g = match names.get(&name) {
                Some(g) => *g,
                None => {
                    let g = grammar_of(cat.name(name)?);
                    names.insert(name, g);
                    g
                }
            };
            if let Some(g) = g {
                ensure_doc(child, ix.n_docs())?;
                out.insert((child, g));
            }
        }
    }
    Ok(out)
}

fn ensure_doc(d: u32, n: u32) -> Result<()> {
    if d >= n {
        bail!("catalog entry names doc {d} of {n}");
    }
    Ok(())
}

/// The needs of a base index.
pub(crate) fn base_needs(ix: &Index) -> Result<Vec<Need<'_>>> {
    let blobs = &ix.meta().blobs;
    let mut out = Vec::new();
    for (d, g) in base_pairs(ix)? {
        out.push(Need {
            doc: d,
            grammar: g,
            base_doc: false,
            blob: &blobs[d as usize],
            content: ix.content(d)?,
        });
    }
    Ok(out)
}

/// The needs of an overlay: its own docs under the grammars of their adds,
/// and base docs under add grammars the base file lacks.
pub(crate) fn overlay_needs<'a>(
    data: &OverlayData,
    base: &'a Index,
    base_file: &NavFile,
    overlay: Option<&'a Index>,
) -> Result<Vec<Need<'a>>> {
    let mut pairs: BTreeSet<(bool, u32, Grammar)> = BTreeSet::new();
    for r in &data.refs {
        let RefSource::Derived { adds, .. } = &r.source else {
            continue;
        };
        for a in adds {
            let Some(g) = grammar_of(&a.path) else {
                continue;
            };
            match a.doc {
                crate::snapshot::DocRef::Overlay(d) => {
                    pairs.insert((false, d, g));
                }
                crate::snapshot::DocRef::Base(d) => {
                    if base_file.lookup(false, d, g).is_none() {
                        pairs.insert((true, d, g));
                    }
                }
            }
        }
    }
    let mut out = Vec::with_capacity(pairs.len());
    for (base_doc, d, g) in pairs {
        let ix = if base_doc {
            base
        } else {
            overlay.context("an overlay doc without an overlay index")?
        };
        ensure_doc(d, ix.n_docs())?;
        out.push(Need {
            doc: d,
            grammar: g,
            base_doc,
            blob: &ix.meta().blobs[d as usize],
            content: ix.content(d)?,
        });
    }
    Ok(out)
}

/// Parsed and reused records, ready to write.
#[derive(Debug)]
pub(crate) struct Prepared {
    entries: Vec<file::Entry>,
    parsed: u64,
    reused: u64,
    reuse_rejected: u64,
    timeouts_retried: u64,
    parse_secs: f64,
    parse_callbacks: u64,
    stats: lanternfish_nav::ParseStats,
}

/// Start `nb`'s worker pool and retire it ([`lanternfish_nav::probe`]):
/// the eager start every nav build of a writer makes before anything else
/// (§18.5, LOW finding 5). No-op in process.
pub(crate) fn probe(nb: &NavBuild) -> std::result::Result<(), NavInfraError> {
    lanternfish_nav::probe(&nb.backend, &nb.limits)
}

/// Reuse what can be reused and parse the rest. `Ok(Err(_))` is an
/// infrastructure failure of the parse pool (the caller applies O20).
pub(crate) fn prepare(
    nb: &NavBuild,
    needs: &[Need<'_>],
    reuse: &Reuse,
) -> Result<std::result::Result<Prepared, NavInfraError>> {
    let started = Instant::now();
    let mut entries = Vec::with_capacity(needs.len());
    let mut todo: Vec<usize> = Vec::new();
    let (mut reused, mut rejected, mut retried) = (0u64, 0u64, 0u64);
    for (i, n) in needs.iter().enumerate() {
        let hit = reuse.map.get(&(n.blob.to_owned(), n.grammar.code()));
        let Some(bytes) = hit else {
            todo.push(i);
            continue;
        };
        match NavRecord::decode(bytes, n.content.len() as u64) {
            Ok(r) => {
                if let Status::Timeout { backstop_ms } = r.status
                    && nb.retries_timeout(backstop_ms)
                {
                    retried += 1;
                    todo.push(i);
                    continue;
                }
                reused += 1;
                entries.push(file::Entry {
                    doc: n.doc,
                    grammar: n.grammar,
                    base_doc: n.base_doc,
                    record: bytes.clone(),
                });
            }
            Err(_) => {
                rejected += 1;
                todo.push(i);
            }
        }
    }
    let items: Vec<ParseItem<'_>> = todo
        .iter()
        .map(|&i| ParseItem {
            grammar: needs[i].grammar,
            content: needs[i].content,
        })
        .collect();
    let out = if items.is_empty() {
        lanternfish_nav::ParseOutput {
            records: Vec::new(),
            parse_callbacks: Vec::new(),
            stats: Default::default(),
        }
    } else {
        match parse_all(&nb.backend, &nb.limits, &items) {
            Ok(o) => o,
            Err(e) => return Ok(Err(e)),
        }
    };
    for (&i, rec) in todo.iter().zip(&out.records) {
        let n = &needs[i];
        entries.push(file::Entry {
            doc: n.doc,
            grammar: n.grammar,
            base_doc: n.base_doc,
            record: rec.encode(),
        });
    }
    Ok(Ok(Prepared {
        entries,
        parsed: todo.len() as u64,
        reused,
        reuse_rejected: rejected,
        timeouts_retried: retried,
        parse_secs: started.elapsed().as_secs_f64(),
        parse_callbacks: out.parse_callbacks.iter().sum(),
        stats: out.stats,
    }))
}

/// Write `p` as `<seg>/nav.lfnav`: `nav.lfnav.tmp`, fsync, rename. The
/// caller fsyncs the directory before it publishes. Returns the
/// `IndexStats.extra.nav` report.
pub(crate) fn write(
    p: &Prepared,
    seg: &Path,
    scheme: &[u8; 32],
    binding: &[u8; 32],
) -> Result<serde_json::Value> {
    let bytes = file::encode(scheme, binding, &p.entries).context("encoding the nav file")?;
    let tmp = seg.join(NAV_TMP_FILE);
    write_synced(&tmp, &bytes)?;
    crate::update::test_fault("nav_tmp_written");
    crate::update::test_io_fault("nav_rename")
        .and_then(|()| fs::rename(&tmp, seg.join(NAV_FILE)))
        .with_context(|| format!("renaming {}", tmp.display()))?;
    crate::update::test_fault("nav_renamed");
    let mut by_status: BTreeMap<String, u64> = BTreeMap::new();
    for e in &p.entries {
        let s = NavRecord::decode(&e.record, u64::MAX)
            .map_or("invalid", |r| r.status.reason().unwrap_or("ok"));
        *by_status.entry(s.to_owned()).or_default() += 1;
    }
    Ok(serde_json::json!({
        "enabled": true,
        "written": true,
        "records": p.entries.len(),
        "base_doc_records": p.entries.iter().filter(|e| e.base_doc).count(),
        "parsed": p.parsed,
        "reused": p.reused,
        "reuse_rejected": p.reuse_rejected,
        "timeouts_retried": p.timeouts_retried,
        "by_status": by_status,
        "file_bytes": bytes.len(),
        "parse_secs": p.parse_secs,
        "parse_callbacks": p.parse_callbacks,
        "worker_spawns": p.stats.worker_spawns,
        "worker_retries": p.stats.retries,
        "workers_recycled": p.stats.recycled,
        "crash_storm": p.stats.crash_storm,
        "label": lanternfish_core::NON_GATING_LABEL,
    }))
}

/// The report when nav was enabled but no file was written.
pub(crate) fn not_written(reason: &str, infra: Option<&NavInfraError>) -> serde_json::Value {
    let mut v = serde_json::json!({
        "enabled": true,
        "written": false,
        "reason": reason,
    });
    if let Some(e) = infra {
        v["infra_error"] = serde_json::json!(format!("{:?}", e.kind));
        v["infra_detail"] = serde_json::json!(e.detail);
    }
    v
}

/// Remove `<dir>/nav.lfnav` and its `.tmp`, if present.
pub(crate) fn remove_files(dir: &Path) -> Result<bool> {
    let mut removed = false;
    for f in [NAV_FILE, NAV_TMP_FILE] {
        let p = dir.join(f);
        match fs::remove_file(&p) {
            Ok(()) => removed = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", p.display())),
        }
    }
    Ok(removed)
}

/// Build and write the nav file of a base segment in `seg` (a first build
/// or a compaction), reusing `reuse`. `strict`: an infrastructure failure
/// is an error (the generation being replaced is nav-available); otherwise
/// it leaves the segment without nav. Returns the report.
pub(crate) fn build_base(
    nb: &NavBuild,
    seg: &Path,
    fingerprint: &str,
    reuse: &Reuse,
    strict: bool,
) -> Result<serde_json::Value> {
    let ix = Index::open(seg, Some(fingerprint)).context("opening the new base for nav")?;
    let needs = base_needs(&ix)?;
    // The eager start (LOW finding 5): the pool starts whether or not any
    // need is left to parse, so whether this build has nav never depends
    // on the content holding a parseable blob that is not reused.
    let prepared = match probe(nb) {
        Ok(()) => prepare(nb, &needs, reuse)?,
        Err(e) => Err(e),
    };
    match prepared {
        Ok(p) => {
            let binding = base_binding(seg)?;
            write(&p, seg, &nb.scheme(), &binding)
        }
        Err(e) if strict => Err(anyhow::Error::new(e))
            .context("nav: the parse pool failed while rebuilding a nav-available generation; nothing was published"),
        Err(e) => {
            eprintln!("lanternfish nav: {e}; this generation is published without nav");
            Ok(not_written("infrastructure failure", Some(&e)))
        }
    }
}

/// Reuse sources of a generation under `view`'s scheme: its base file,
/// and its overlay file when `with_overlay`.
pub(crate) fn reuse_of(view: &NavView<'_>, with_overlay: bool) -> Reuse {
    let mut r = Reuse::default();
    let base_blobs = &view.g.base_index().meta().blobs;
    if let Some(f) = view.base_file() {
        r.add(f, base_blobs, base_blobs);
    }
    if with_overlay && let Some(f) = view.overlay_file() {
        let empty = Vec::new();
        let local = view.g.overlay_index().map_or(&empty, |ix| &ix.meta().blobs);
        r.add(f, base_blobs, local);
    }
    r
}

/// The base file of a view under its scheme (for overlay needs).
pub(crate) fn view_base_file<'a>(view: &'a NavView<'_>) -> Option<&'a NavFile> {
    view.base_file()
}

/// What [`strip`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StripReport {
    /// Files removed (`nav.lfnav`, `scip.lfscip`, `*.lfprep` and stray
    /// temporary files).
    pub removed: Vec<String>,
    /// Non-current segments skipped because a reader pins them.
    pub pinned: Vec<String>,
}

/// `lanternfish nav strip`: delete nav files from segments the current
/// generation does **not** name (unpublished or old ones), and stray
/// `nav.lfnav.tmp` files anywhere. Never touches a live segment's
/// `nav.lfnav` (§6.5: a published segment's nav state never changes).
/// The SCIP table, its prepared files and what a killed writer left of
/// either ([`table::files_in`]) are treated the same way, but for prepared
/// files in the index directory that a live segment's table names: they stay.
/// Of the staged files ([`crate::scip::publish::STAGING_DIR`]) go what a killed
/// writer left and those that a live segment's table names and has whole. That
/// loses nothing: the segment has its own link of the same file, and a publish
/// that asks for it takes it from there. The others wait for a publish.
/// Holds the writer lock, so no update or compaction is in flight, and
/// skips segments a reader pins.
pub fn strip(dir: &Path) -> Result<StripReport> {
    use crate::locks::{BASE_IN_PLACE_PIN, PublishGuard, PublishMode, pin_path, writer_lock};
    use crate::snapshot::{SEGMENTS_DIR, read_record};
    let _writer = writer_lock(dir, "lanternfish nav strip")?;
    let rec = read_record(dir)?;
    let mut out = StripReport::default();
    // Before the publish lock: it may wait.
    let staged = publish::strip_staging(dir, rec.as_ref())?;
    let staged = staged.iter().map(|n| format!("{STAGING_DIR}/{n}"));
    out.removed.extend(staged);
    let _g = PublishGuard::take(dir, PublishMode::Acquire, "lanternfish nav strip")?;
    let mut live: Vec<String> = Vec::new();
    if let Some(r) = &rec {
        live.push(r.base.dir.clone());
        if let Some(o) = &r.overlay {
            live.push(o.dir.clone());
        }
    } else {
        live.push(BASE_IN_PLACE.to_owned());
    }
    let mut cands: Vec<(String, String)> = Vec::new(); // (rel dir, pin name)
    cands.push((BASE_IN_PLACE.to_owned(), BASE_IN_PLACE_PIN.to_owned()));
    let segs = dir.join(SEGMENTS_DIR);
    if segs.is_dir() {
        for e in fs::read_dir(&segs).with_context(|| format!("listing {}", segs.display()))? {
            let name = e?.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with("ov-") || name.starts_with("base-") {
                cands.push((format!("{SEGMENTS_DIR}/{name}"), name.to_owned()));
            }
        }
    }
    for (rel, pin) in cands {
        let seg = dir.join(&rel);
        let is_live = live.contains(&rel);
        // A stray tmp is never read: remove it even in a live segment.
        let mut remove = |path: PathBuf| -> Result<()> {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            out.removed.push(format!("{rel}/{name}"));
            Ok(())
        };
        let nav_file = |name: &str| Some(seg.join(name)).filter(|p| p.exists());
        for tmp in nav_file(NAV_TMP_FILE)
            .into_iter()
            .chain(table::files_in(&seg, true)?)
        {
            remove(tmp)?;
        }
        if is_live {
            continue;
        }
        let mut files: Vec<PathBuf> = nav_file(NAV_FILE).into_iter().collect();
        files.extend(match &rec {
            Some(rec) if rel == BASE_IN_PLACE => table::unnamed_files_in(dir, rec)?,
            _ => table::files_in(&seg, false)?,
        });
        if files.is_empty() {
            continue;
        }
        match lanternfish_core::Lease::exclusive(&pin_path(dir, &pin), "lanternfish nav strip") {
            Ok(_held) => {
                for file in files {
                    remove(file)?;
                }
            }
            Err(lanternfish_core::LeaseError::Held { .. }) => out.pinned.push(rel),
            Err(e) => return Err(e.into()),
        }
    }
    fsync(dir)?;
    Ok(out)
}

/// Every `(doc, grammar)` an open generation's occurrences need, as
/// `(GDoc, grammar)`: the test oracle for "no lookup ever hits the
/// missing case" (§9.3), through the generation's own expander.
pub fn generation_pairs(g: &Generation) -> Result<BTreeSet<(GDoc, Grammar)>> {
    let mut out = BTreeSet::new();
    let mut ex = g.expander()?;
    let mut buf = Vec::new();
    for d in 0..g.n_docs() {
        buf.clear();
        ex.occurrences(d, &mut buf)?;
        for &(_, p) in &buf {
            if let Some(gr) = grammar_of(g.path(p)?) {
                out.insert((d, gr));
            }
        }
    }
    Ok(out)
}

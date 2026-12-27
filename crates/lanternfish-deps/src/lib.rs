//! # lanternfish-deps
//!
//! A static cross-repo dependency graph over a corpus manifest: which repos
//! publish which package coordinates, which modules depend on them, and how
//! each edge resolves. Design: `docs/design/depgraph.md`.
//!
//! Nothing here runs a build tool or package manager or evaluates build
//! scripts. Files are read from bare mirrors with `lanternfish_core::git` at the
//! manifest's pinned trees, size-checked before they are read, and handed to
//! pure [`EcosystemParser`]s.
//!
//! - [`model`]: coordinates, modules, publications, dependencies, provenance.
//! - [`parser`]: the parser trait, caps, path roles and file selection.
//! - [`jvm`], [`js`], [`gomod_cargo`], [`python_dotnet`]: one parser group each.
//! - [`gitlink`]: git submodule edges (`.gitmodules` paired with gitlinks).
//! - [`resolve`]: cross-repo resolution (phase 2) and fork clusters.
//! - [`audit`]: checks that every row cites a line that names it.
//! - [`version`]: the bounded version/range comparator behind compat notes.
//! - [`store`]: the SQLite graph store; [`query`]: the five agent queries;
//!   [`stats`]: the build report.

pub mod audit;
pub mod facts;
mod folders;
pub mod gitlink;
mod globs;
pub mod gomod_cargo;
pub mod js;
pub mod jvm;
mod members;
pub mod model;
mod nuget_published;
pub mod parser;
pub mod published;
pub mod python_dotnet;
mod python_env;
mod python_marker;
mod python_scopes;
pub mod query;
pub mod resolve;
pub mod shared;
pub mod stats;
pub mod store;
pub mod version;
mod work;

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result};
use lanternfish_core::git::child::{self, ChildLimits};
use lanternfish_core::{GitRepo, Manifest, RefEntry, RepoEntry, TreeEntry};

pub use model::{
    BasisFact, BuildSystem, Confidence, Constraint, Coordinate, DepSource, Dependency, DiagCode,
    Diagnostic, Ecosystem, Module, ModuleIdx, ModuleRole, Provenance, Publication, Published,
    PublishedForm, PublishedHow, Resolution, Scope, Severity, SnapshotId, name_error,
};
pub use parser::{
    EcosystemParser, FileKind, FileRequest, Gitlink, Limits, NeverIndexContent, ParseInput,
    ParseOutput, ParserGroup, Selection, SourceFile, classify_role, select_files,
};

use facts::locks::{LockCaps, LockContent, LockOccurrence, LockReason};
use facts::store::LockSink;

/// One instance of every parser group, in a fixed order.
pub fn default_parsers() -> Vec<Box<dyn EcosystemParser>> {
    vec![
        Box::new(jvm::JvmParser),
        Box::new(js::JsParser),
        Box::new(gomod_cargo::GoCargoParser),
        Box::new(python_dotnet::PythonDotnetParser),
        Box::new(gitlink::GitlinkParser),
    ]
}

/// The manifest's pinned entry for the repo's default branch.
pub fn default_ref(repo: &RepoEntry) -> Option<&RefEntry> {
    repo.refs.iter().find(|r| r.name == repo.default_branch)
}

/// The result of extracting one snapshot.
#[derive(Debug, Clone)]
pub struct SnapshotResult {
    /// Which snapshot.
    pub snapshot: SnapshotId,
    /// Files read, per parser group.
    pub files_read: BTreeMap<ParserGroup, usize>,
    /// Total bytes read (bounded by [`Limits::max_snapshot_bytes`]).
    pub bytes_read: u64,
    /// Everything extracted, across all groups.
    pub output: ParseOutput,
    /// Build-fact input (design build-facts §7, phase 1.5), resolved
    /// corpus-wide when the graph is written.
    pub facts: facts::FactsInput,
}

/// What an extraction is told beside the manifest.
#[derive(Debug, Clone)]
pub struct ExtractOptions {
    /// Caps on files.
    pub limits: Limits,
    /// Most lockfile edges per snapshot ([`LockCaps::snapshot_edges`]). The
    /// other caps on lockfiles are fixed.
    pub snapshot_edges: usize,
    /// Lockfiles that must not be read.
    pub never_index_content: NeverIndexContent,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        ExtractOptions {
            limits: Limits::DEFAULT,
            snapshot_edges: LockCaps::DEFAULT.snapshot_edges,
            never_index_content: NeverIndexContent::default(),
        }
    }
}

impl ExtractOptions {
    fn with_limits(limits: &Limits) -> Self {
        ExtractOptions {
            limits: *limits,
            ..ExtractOptions::default()
        }
    }
}

/// Make the lockfiles in a parser group's output exactly those it was
/// given: one that no reader took is not read, and an occurrence that names
/// another file or blob does not count.
fn own_locks(files: &[SourceFile], out: &mut ParseOutput) {
    let mut given: HashMap<&str, (&SourceFile, facts::locks::LockFormat, LockReason)> = files
        .iter()
        .filter_map(|f| {
            let (format, why) = parser::lock_format(&f.path)?;
            Some((f.path.as_str(), (f, format, why)))
        })
        .collect();
    out.locks.retain(|l| {
        given
            .get(l.path.as_str())
            .is_some_and(|(f, format, _)| f.blob_oid == l.blob_oid && *format == l.format)
    });
    for l in &out.locks {
        given.remove(l.path.as_str());
    }
    let mut unread: Vec<_> = given
        .into_values()
        .filter_map(|(f, _, why)| parser::unread_lock(&f.path, &f.blob_oid, why))
        .collect();
    unread.sort_by(|a, b| a.path.cmp(&b.path));
    out.locks.extend(unread);
}

/// See [`ParseInput::unread`].
fn unread_of<'p>(
    group: ParserGroup,
    entries: &[TreeEntry],
    given: impl IntoIterator<Item = &'p str>,
) -> Vec<String> {
    parser::unread_manifests(group, entries, given)
}

/// Move the graphs of a parser group's output into the database. Without a
/// sink they stay in memory, which is fine for a small corpus.
fn store_locks(out: &mut ParseOutput, sink: Option<&mut LockSink<'_>>) -> Result<()> {
    let Some(sink) = sink else { return Ok(()) };
    for l in &mut out.locks {
        if let LockContent::Graph(g) = &l.content {
            l.content = sink.store(&l.blob_oid, g)?;
        }
    }
    Ok(())
}

/// Take a parser group's lockfiles out of what is left of the snapshot's
/// edge budget, in path order. Each counts in full, whether or not its
/// content was stored before: the budget must not depend on what other
/// snapshots hold. One that does not fit is not read here and uses up
/// nothing. `out` is this snapshot's own copy, never the cached one.
fn charge_edges(out: &mut ParseOutput, left: &mut u64) {
    let mut order: Vec<usize> = (0..out.locks.len()).collect();
    order.sort_by(|a, b| out.locks[*a].path.cmp(&out.locks[*b].path));
    for i in order {
        let l = &mut out.locks[i];
        let edges = match &l.content {
            LockContent::NotRead => 0,
            LockContent::Graph(g) => g.edges.len() as u64,
            LockContent::Stored { edges, .. } => *edges,
        };
        match left.checked_sub(edges) {
            Some(rest) => *left = rest,
            None => l.drop_content(LockReason::SnapshotBudget),
        }
    }
}

/// Read the files only the facts pass wants ([`facts::extra_paths`]);
/// a missing or oversized blob is skipped.
fn read_fact_extras(
    git: &GitRepo,
    extras: &[(String, String)],
    limits: &Limits,
) -> Result<Vec<SourceFile>> {
    let mut out = Vec::new();
    if extras.is_empty() {
        return Ok(out);
    }
    let mut reader = git.blob_reader()?;
    for (path, oid) in extras {
        if let Some(bytes) = reader.read(oid)? {
            let cap = if path.ends_with("go.sum") {
                limits.max_lockfile_bytes
            } else {
                limits.max_manifest_bytes
            };
            if bytes.len() as u64 <= cap {
                out.push(SourceFile {
                    path: path.clone(),
                    blob_oid: oid.clone(),
                    kind: FileKind::Manifest,
                    bytes,
                });
            }
        }
    }
    Ok(out)
}

/// One snapshot from in-memory files, through every parser and the facts
/// pass, as [`extract_snapshot`] would read it from a mirror (tests).
#[cfg(test)]
pub(crate) fn snapshot_from_files(snapshot: &SnapshotId, spec: &[(&str, &str)]) -> SnapshotResult {
    let limits = Limits::DEFAULT;
    let owned = default_parsers();
    let oid = |p: &str, t: &str| {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in p.bytes().chain(t.bytes()) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        format!("b{h:x}")
    };
    let paths: Vec<&str> = spec.iter().map(|(p, _)| *p).collect();
    let mut output = ParseOutput::default();
    let mut jvm_files = Vec::new();
    let mut eco = facts::eco::EcoInput::default();
    let mut files_read = BTreeMap::new();
    for parser in &owned {
        let reqs = parser.detect(&paths);
        let mut files: Vec<SourceFile> = reqs
            .iter()
            .filter_map(|r| {
                let (_, t) = spec.iter().find(|(p, _)| *p == r.path)?;
                Some(SourceFile {
                    path: r.path.clone(),
                    blob_oid: oid(&r.path, t),
                    kind: r.kind,
                    bytes: t.as_bytes().to_vec(),
                })
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files_read.insert(parser.group(), files.len());
        // What no parser asks for.
        let entries = paths.iter().map(|p| TreeEntry {
            mode: lanternfish_core::EntryMode::Regular,
            oid: "0".into(),
            size: Some(1),
            path: p.as_bytes().to_vec(),
        });
        let entries: Vec<TreeEntry> = entries.collect();
        let given = files.iter().map(|f| &f.path[..]);
        let unread = parser::unread_manifests(parser.group(), &entries, given);
        let mut out = parser.parse(&ParseInput {
            snapshot,
            files: &files,
            unread: &unread,
            gitlinks: &[],
            symlinks: &[],
            superproject_url: "https://example.test/x.git",
            limits: &limits,
        });
        own_locks(&files, &mut out);
        if parser.group() == ParserGroup::Jvm {
            jvm_files.extend(files.iter().cloned());
        }
        if eco_group(parser.group()) {
            let extras: Vec<SourceFile> = if parser.group() == ParserGroup::GoCargo {
                spec.iter()
                    .filter(|(p, _)| p.ends_with("go.sum"))
                    .map(|(p, t)| SourceFile {
                        path: (*p).to_string(),
                        blob_oid: oid(p, t),
                        kind: FileKind::Lockfile,
                        bytes: t.as_bytes().to_vec(),
                    })
                    .collect()
            } else {
                Vec::new()
            };
            eco.extend(eco_piece(&files, extras, &out));
        }
        output.extend(out);
    }
    for (p, t) in spec {
        if let Some((_, why)) = parser::lock_format(p)
            && !output.locks.iter().any(|l| l.path == *p)
        {
            output.locks.extend(parser::unread_lock(p, &oid(p, t), why));
        }
    }
    let mut facts = facts_input(snapshot, &jvm_files, Vec::new(), &limits);
    let pairs: Vec<(String, String)> = spec
        .iter()
        .map(|(p, t)| ((*p).to_string(), oid(p, t)))
        .collect();
    let pairs = pairs.iter().map(|(p, o)| (p.as_str(), o.as_str()));
    eco.unparsed.extend(facts::eco::unparsed_from_paths(pairs));
    facts.eco = eco;
    SnapshotResult {
        snapshot: snapshot.clone(),
        files_read,
        bytes_read: 0,
        output,
        facts,
    }
}

/// Whether a parser group feeds the lockfile-ecosystem facts pass.
fn eco_group(g: ParserGroup) -> bool {
    matches!(
        g,
        ParserGroup::Js | ParserGroup::GoCargo | ParserGroup::PythonDotnet
    )
}

/// One parser group's lockfile-ecosystem summary (design build-facts
/// §2.3-§2.7) from its files plus the facts-only extras.
fn eco_piece(
    files: &[SourceFile],
    extras: Vec<SourceFile>,
    group: &ParseOutput,
) -> facts::eco::EcoInput {
    let mut ff: Vec<SourceFile> = files
        .iter()
        .filter(|f| facts::eco::wants(&f.path))
        .cloned()
        .collect();
    ff.extend(extras);
    facts::eco::EcoInput::from_files(&ff, group)
}

/// The JVM group's files of a snapshot plus the facts-only extras.
fn facts_input(
    snapshot: &SnapshotId,
    jvm_files: &[SourceFile],
    extras: Vec<SourceFile>,
    limits: &Limits,
) -> facts::FactsInput {
    let mut ff: Vec<SourceFile> = jvm_files.to_vec();
    ff.extend(extras);
    facts::FactsInput::from_files(snapshot, &ff, limits)
}

/// Extract one snapshot: list the pinned tree, select files under the caps,
/// read them through one `cat-file --batch` process, and run each parser
/// group once over its files.
pub fn extract_snapshot(
    repo: &RepoEntry,
    rf: &RefEntry,
    parsers: &[&dyn EcosystemParser],
    limits: &Limits,
) -> Result<SnapshotResult> {
    extract_fresh(
        repo,
        rf,
        parsers,
        &ExtractOptions::with_limits(limits),
        None,
    )
}

fn extract_fresh(
    repo: &RepoEntry,
    rf: &RefEntry,
    parsers: &[&dyn EcosystemParser],
    opts: &ExtractOptions,
    mut sink: Option<&mut LockSink<'_>>,
) -> Result<SnapshotResult> {
    let limits = &opts.limits;
    let snapshot = SnapshotId {
        repo_id: repo.repo_id.clone(),
        ref_name: rf.name.clone(),
        commit: rf.commit.clone(),
    };
    let git = GitRepo::open(&repo.mirror_path)
        .with_context(|| format!("open mirror for {}", repo.repo_id))?;
    let entries = git
        .ls_tree(&rf.root_tree)
        .with_context(|| format!("ls-tree {} {}", repo.repo_id, rf.root_tree))?;
    let Selection {
        selected,
        mut diagnostics,
        mut locks,
    } = select_files(&entries, parsers, limits, &opts.never_index_content);
    let links = parser::gitlinks(&entries);
    let symlinks = parser::symlinks(&entries);

    let mut per_parser: Vec<Vec<SourceFile>> = vec![Vec::new(); parsers.len()];
    let mut bytes_read = 0u64;
    if !selected.is_empty() {
        let mut reader = git.blob_reader()?;
        for sel in selected {
            match reader.read(&sel.blob_oid)? {
                // The tree listing gave the size the budget was checked
                // against; a blob that reads back larger is not trusted.
                Some(bytes)
                    if bytes.len() as u64 > limits.cap(sel.kind)
                        || bytes_read.saturating_add(bytes.len() as u64)
                            > limits.max_snapshot_bytes =>
                {
                    let why = if bytes.len() as u64 > limits.cap(sel.kind) {
                        LockReason::SizeCap
                    } else {
                        LockReason::SnapshotBudget
                    };
                    locks.extend(parser::unread_lock(&sel.path, &sel.blob_oid, why));
                    diagnostics.push(Diagnostic {
                        provenance: Provenance {
                            path: sel.path,
                            line: None,
                            blob_oid: sel.blob_oid,
                        },
                        severity: Severity::Warn,
                        code: DiagCode::SizeCap,
                        message: format!(
                            "{} bytes read back exceeds the {:?} cap of {} or the \
                             snapshot budget of {}",
                            bytes.len(),
                            sel.kind,
                            limits.cap(sel.kind),
                            limits.max_snapshot_bytes
                        ),
                    });
                }
                Some(bytes) => {
                    bytes_read += bytes.len() as u64;
                    per_parser[sel.parser].push(SourceFile {
                        path: sel.path,
                        blob_oid: sel.blob_oid,
                        kind: sel.kind,
                        bytes,
                    })
                }
                None => {
                    locks.extend(parser::unread_lock(
                        &sel.path,
                        &sel.blob_oid,
                        LockReason::MissingBlob,
                    ));
                    diagnostics.push(Diagnostic {
                        provenance: Provenance {
                            path: sel.path,
                            line: None,
                            blob_oid: sel.blob_oid,
                        },
                        severity: Severity::Warn,
                        code: DiagCode::MissingBlob,
                        message: "blob listed in the tree is missing from the mirror".into(),
                    });
                }
            }
        }
    }

    let jvm_files: Vec<SourceFile> = parsers
        .iter()
        .zip(&per_parser)
        .filter(|(p, _)| p.group() == ParserGroup::Jvm)
        .flat_map(|(_, fs)| fs.iter().cloned())
        .collect();
    let extras = read_fact_extras(&git, &facts::extra_paths(&entries, limits), limits)?;
    let mut facts = facts_input(&snapshot, &jvm_files, extras, limits);
    let (eco_extras, excluded) =
        facts::eco::extra_paths(&entries, limits, &opts.never_index_content);
    diagnostics.extend(excluded);
    let mut edges_left = opts.snapshot_edges as u64;

    let mut output = ParseOutput {
        diagnostics: diagnostics.into(),
        unread_locks: locks.into(),
        ..ParseOutput::default()
    };
    let mut files_read = BTreeMap::new();
    for (parser, files) in parsers.iter().zip(per_parser) {
        files_read.insert(parser.group(), files.len());
        let unread = unread_of(parser.group(), &entries, files.iter().map(|f| &f.path[..]));
        let mut out = parser.parse(&ParseInput {
            snapshot: &snapshot,
            files: &files,
            unread: &unread,
            gitlinks: &links,
            symlinks: &symlinks,
            superproject_url: &repo.clone_url,
            limits,
        });
        own_locks(&files, &mut out);
        store_locks(&mut out, sink.as_deref_mut())?;
        if eco_group(parser.group()) {
            let ex = if parser.group() == ParserGroup::GoCargo {
                read_fact_extras(&git, &eco_extras, limits)?
            } else {
                Vec::new()
            };
            facts.eco.extend(eco_piece(&files, ex, &out));
        }
        charge_edges(&mut out, &mut edges_left);
        output.extend(out);
    }
    let unparsed = facts::eco::unparsed_locks(&entries);
    facts.eco.unparsed.extend(unparsed);
    Ok(SnapshotResult {
        snapshot,
        files_read,
        bytes_read,
        output,
        facts,
    })
}

/// Counts of what per-ref extraction read and parsed, against the naive
/// cost of extracting every snapshot from scratch.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ExtractStats {
    /// Snapshots extracted.
    pub snapshots: u64,
    /// Files selected for reading, summed over snapshots: what a naive build
    /// reads and parses.
    pub naive_file_reads: u64,
    /// Bytes of those files.
    pub naive_bytes: u64,
    /// Parser-group invocations a naive build makes (every group, once per
    /// snapshot).
    pub naive_group_parses: u64,
    /// Blobs actually read from git.
    pub blob_reads: u64,
    /// Bytes actually read.
    pub bytes_read: u64,
    /// Parser-group invocations actually made (cache misses).
    pub group_parses: u64,
    /// Files handed to those invocations.
    pub file_parses: u64,
    /// Distinct `(repo, blob)` pairs handed to a parser.
    pub distinct_blobs_parsed: u64,
    /// Cache hits whose output was re-derived from scratch and compared
    /// ([`ExtractCache::verify_every`]); every one matched, or the build
    /// failed.
    pub verified: u64,
}

/// Caches for extracting many refs of the same repos: a parser group's
/// output is reused whenever the same repo, with the same clone URL, hands it
/// the same files (same paths, blobs and size classes), the same unread
/// manifests, the same gitlinks and the same symlinks under the same
/// [`Limits`]. Parsers read several files together (Maven parents, Gradle
/// catalogs, workspaces), so the unit of reuse is the group's whole input,
/// not a single blob; within it each blob is read at most once.
///
/// The inputs are kept as hashes of a fixed size: they name every link of the
/// tree, and there is one for each ref that differs in any of them. What is
/// noted of a tree can be as long: the notes of all refs, in the cache and in
/// the snapshots, are [`shared`].
#[derive(Debug, Default)]
pub struct ExtractCache {
    parses: HashMap<blake3::Hash, ParseOutput>,
    /// Build-fact inputs by the JVM group's key plus the facts-only extras.
    facts: HashMap<blake3::Hash, facts::FactsInput>,
    /// Lockfile-ecosystem summaries by group key plus the group's extras.
    eco: HashMap<blake3::Hash, facts::eco::EcoInput>,
    parsed_blobs: HashSet<(String, String)>,
    notes: shared::Pool<Diagnostic>,
    unread_locks: shared::Pool<LockOccurrence>,
    /// Running counts.
    pub stats: ExtractStats,
    /// When non-zero, every n-th snapshot is also extracted with
    /// [`extract_snapshot`] and must give exactly the same result.
    pub verify_every: u64,
}

impl ExtractCache {
    /// Let `out` hold what it has in common with other refs only once.
    fn share(&mut self, out: &mut ParseOutput) {
        out.diagnostics.share(&mut self.notes);
        out.unread_locks.share(&mut self.unread_locks);
    }
}

/// Hashes the parts of a cache key. Each text goes in after its length and
/// each list after the number of its items, so no two inputs give the same
/// bytes, whatever is in a path.
struct KeyHasher(blake3::Hasher);

impl KeyHasher {
    fn new() -> Self {
        KeyHasher(blake3::Hasher::new())
    }

    fn number(&mut self, n: usize) {
        self.0.update(&(n as u64).to_le_bytes());
    }

    fn text(&mut self, s: &str) {
        self.number(s.len());
        self.0.update(s.as_bytes());
    }

    fn finish(&self) -> blake3::Hash {
        self.0.finalize()
    }
}

/// The cache key of one parser group's input in one repo.
fn group_key(
    (repo, url): (&str, &str),
    limits: &Limits,
    group: ParserGroup,
    files: &[&parser::Selected],
    unread: &[String],
    links: &[Gitlink],
    symlinks: &[String],
) -> blake3::Hash {
    let mut k = KeyHasher::new();
    k.text(repo);
    k.text(url);
    let Limits {
        max_manifest_bytes,
        max_lockfile_bytes,
        max_files_per_snapshot,
        max_snapshot_bytes,
        max_facts_per_file,
        max_nesting,
        max_indirection,
        max_steps,
        max_managed_rows,
    } = *limits;
    for n in [max_manifest_bytes, max_lockfile_bytes, max_snapshot_bytes] {
        k.0.update(&n.to_le_bytes());
    }
    k.number(max_files_per_snapshot);
    k.number(max_facts_per_file);
    k.number(max_nesting);
    k.number(max_indirection);
    k.number(max_steps);
    k.number(max_managed_rows);
    k.text(&format!("{group:?}"));
    k.number(files.len());
    for f in files {
        k.text(&f.path);
        k.text(&f.blob_oid);
        k.text(match f.kind {
            FileKind::Lockfile => "l",
            FileKind::Manifest => "m",
        });
    }
    k.number(unread.len());
    for path in unread {
        k.text(path);
    }
    k.number(links.len());
    for l in links {
        k.text(&l.path);
        k.number(usize::from(l.is_text));
        k.text(&l.commit);
    }
    k.number(symlinks.len());
    for l in symlinks {
        k.text(l);
    }
    k.finish()
}

/// `group`, the key of a parser group's input, with the `(path, blob)` of
/// the files that only the facts pass reads.
fn key_with_extras(group: &blake3::Hash, extras: &[(String, String)]) -> blake3::Hash {
    let mut k = KeyHasher::new();
    k.0.update(group.as_bytes());
    k.number(extras.len());
    for (path, oid) in extras {
        k.text(path);
        k.text(oid);
    }
    k.finish()
}

/// [`extract_snapshot`] through an [`ExtractCache`]: the same result, but a
/// parser group whose input this repo already handed it is not re-read or
/// re-parsed. Size caps and the snapshot byte budget are decided from the
/// tree listing's sizes, exactly as the reads would decide them; a blob
/// that reads back at another size makes the snapshot fall back to
/// [`extract_snapshot`].
pub fn extract_snapshot_cached(
    repo: &RepoEntry,
    rf: &RefEntry,
    parsers: &[&dyn EcosystemParser],
    limits: &Limits,
    cache: &mut ExtractCache,
) -> Result<SnapshotResult> {
    extract_cached(
        repo,
        rf,
        parsers,
        &ExtractOptions::with_limits(limits),
        cache,
        None,
    )
}

fn extract_cached(
    repo: &RepoEntry,
    rf: &RefEntry,
    parsers: &[&dyn EcosystemParser],
    opts: &ExtractOptions,
    cache: &mut ExtractCache,
    mut sink: Option<&mut LockSink<'_>>,
) -> Result<SnapshotResult> {
    let limits = &opts.limits;
    cache.stats.snapshots += 1;
    let snapshot = SnapshotId {
        repo_id: repo.repo_id.clone(),
        ref_name: rf.name.clone(),
        commit: rf.commit.clone(),
    };
    let git = GitRepo::open(&repo.mirror_path)
        .with_context(|| format!("open mirror for {}", repo.repo_id))?;
    let entries = git
        .ls_tree(&rf.root_tree)
        .with_context(|| format!("ls-tree {} {}", repo.repo_id, rf.root_tree))?;
    let Selection {
        selected,
        mut diagnostics,
        mut locks,
    } = select_files(&entries, parsers, limits, &opts.never_index_content);
    let (eco_extras, excluded) =
        facts::eco::extra_paths(&entries, limits, &opts.never_index_content);
    diagnostics.extend(excluded);
    let links = parser::gitlinks(&entries);
    let symlinks = parser::symlinks(&entries);
    let size_of: HashMap<&str, u64> = entries
        .iter()
        .filter_map(|e| Some((e.path_str()?, e.size.unwrap_or(0))))
        .collect();

    // The read loop of `extract_snapshot`, decided on listed sizes.
    let mut kept: Vec<Vec<&parser::Selected>> = vec![Vec::new(); parsers.len()];
    let mut bytes_read = 0u64;
    for sel in &selected {
        let size = size_of.get(sel.path.as_str()).copied().unwrap_or(0);
        cache.stats.naive_file_reads += 1;
        cache.stats.naive_bytes += size;
        if size > limits.cap(sel.kind)
            || bytes_read.saturating_add(size) > limits.max_snapshot_bytes
        {
            let why = if size > limits.cap(sel.kind) {
                LockReason::SizeCap
            } else {
                LockReason::SnapshotBudget
            };
            locks.extend(parser::unread_lock(&sel.path, &sel.blob_oid, why));
            diagnostics.push(Diagnostic {
                provenance: Provenance {
                    path: sel.path.clone(),
                    line: None,
                    blob_oid: sel.blob_oid.clone(),
                },
                severity: Severity::Warn,
                code: DiagCode::SizeCap,
                message: format!(
                    "{size} bytes read back exceeds the {:?} cap of {} or the \
                     snapshot budget of {}",
                    sel.kind,
                    limits.cap(sel.kind),
                    limits.max_snapshot_bytes
                ),
            });
        } else {
            bytes_read += size;
            kept[sel.parser].push(sel);
        }
    }

    let mut output = ParseOutput {
        diagnostics: diagnostics.into(),
        unread_locks: locks.into(),
        ..ParseOutput::default()
    };
    cache.share(&mut output);
    let mut files_read = BTreeMap::new();
    let mut reader = None;
    let extras = facts::extra_paths(&entries, limits);
    let mut edges_left = opts.snapshot_edges as u64;
    let mut facts: Option<facts::FactsInput> = None;
    let mut eco = facts::eco::EcoInput::default();
    for (pi, parser) in parsers.iter().enumerate() {
        let files = &kept[pi];
        files_read.insert(parser.group(), files.len());
        cache.stats.naive_group_parses += 1;
        let unread = unread_of(parser.group(), &entries, files.iter().map(|f| &f.path[..]));
        let key = group_key(
            (&repo.repo_id, &repo.clone_url),
            limits,
            parser.group(),
            files,
            &unread,
            &links,
            &symlinks,
        );
        let jvm = parser.group() == ParserGroup::Jvm;
        let fkey = jvm.then(|| key_with_extras(&key, &extras));
        if let Some(f) = fkey.as_ref().and_then(|k| cache.facts.get(k)) {
            let mut f = f.clone();
            f.rebind(&snapshot);
            facts = Some(f);
        }
        let is_eco = eco_group(parser.group());
        let group_eco_extras: &[(String, String)] = if parser.group() == ParserGroup::GoCargo {
            &eco_extras
        } else {
            &[]
        };
        let ekey = is_eco.then(|| key_with_extras(&key, group_eco_extras));
        let mut need_eco = false;
        if let Some(ek) = &ekey {
            match cache.eco.get(ek) {
                Some(piece) => eco.extend(piece.clone()),
                None => need_eco = true,
            }
        }
        let need_facts = jvm && facts.is_none();
        if let (Some(out), false, false) = (cache.parses.get(&key), need_facts, need_eco) {
            let mut out = out.clone();
            charge_edges(&mut out, &mut edges_left);
            output.extend(out);
            continue;
        }
        let mut sources = Vec::with_capacity(files.len());
        for sel in files {
            if reader.is_none() {
                reader = Some(git.blob_reader()?);
            }
            let r = reader.as_mut().context("blob reader")?;
            let bytes = r.read(&sel.blob_oid)?;
            cache.stats.blob_reads += 1;
            let want = size_of.get(sel.path.as_str()).copied().unwrap_or(0);
            match bytes {
                Some(b) if b.len() as u64 == want => {
                    cache.stats.bytes_read += want;
                    sources.push(SourceFile {
                        path: sel.path.clone(),
                        blob_oid: sel.blob_oid.clone(),
                        kind: sel.kind,
                        bytes: b,
                    });
                }
                // Missing, or not the listed size: the plain path decides.
                _ => {
                    let mut fresh = extract_fresh(repo, rf, parsers, opts, sink)?;
                    cache.share(&mut fresh.output);
                    return Ok(fresh);
                }
            }
        }
        if let (true, Some(fk)) = (need_facts, fkey) {
            let extra_files = read_fact_extras(&git, &extras, limits)?;
            let f = facts_input(&snapshot, &sources, extra_files, limits);
            cache.facts.insert(fk, f.clone());
            facts = Some(f);
        }
        let eco_ex = if need_eco {
            read_fact_extras(&git, group_eco_extras, limits)?
        } else {
            Vec::new()
        };
        if need_facts || need_eco {
            if let Some(out) = cache.parses.get(&key) {
                if let (true, Some(ek)) = (need_eco, ekey) {
                    let piece = eco_piece(&sources, eco_ex, out);
                    cache.eco.insert(ek, piece.clone());
                    eco.extend(piece);
                }
                let mut out = out.clone();
                charge_edges(&mut out, &mut edges_left);
                output.extend(out);
                continue;
            }
        }
        cache.stats.group_parses += 1;
        cache.stats.file_parses += sources.len() as u64;
        for f in &sources {
            if cache
                .parsed_blobs
                .insert((repo.repo_id.clone(), f.blob_oid.clone()))
            {
                cache.stats.distinct_blobs_parsed += 1;
            }
        }
        let mut out = parser.parse(&ParseInput {
            snapshot: &snapshot,
            files: &sources,
            unread: &unread,
            gitlinks: &links,
            symlinks: &symlinks,
            superproject_url: &repo.clone_url,
            limits,
        });
        own_locks(&sources, &mut out);
        // Before the cache copies it: a graph must not be held per input.
        store_locks(&mut out, sink.as_deref_mut())?;
        if let (true, Some(ek)) = (need_eco, ekey) {
            let piece = eco_piece(&sources, eco_ex, &out);
            cache.eco.insert(ek, piece.clone());
            eco.extend(piece);
        }
        cache.share(&mut out);
        cache.parses.insert(key, out.clone());
        charge_edges(&mut out, &mut edges_left);
        output.extend(out);
    }
    let mut facts = facts.unwrap_or_else(|| facts::FactsInput::empty(&snapshot));
    eco.unparsed.extend(facts::eco::unparsed_locks(&entries));
    facts.eco = eco;
    let result = SnapshotResult {
        snapshot,
        files_read,
        bytes_read,
        output,
        facts,
    };
    if cache.verify_every > 0 && cache.stats.snapshots % cache.verify_every == 0 {
        let fresh = extract_fresh(repo, rf, parsers, opts, sink)?;
        anyhow::ensure!(
            fresh.output == result.output
                && fresh.facts == result.facts
                && fresh.files_read == result.files_read
                && fresh.bytes_read == result.bytes_read,
            "cached extraction of {}@{} differs from a fresh one",
            repo.repo_id,
            rf.name
        );
        cache.stats.verified += 1;
    }
    Ok(result)
}

/// Static history signals of a repo, for fork clustering (design §4.6).
///
/// Only **pinned** refs count (R44): a tag of the mirror the manifest does
/// not pin is never served, so no caller can see it, and nothing that
/// ranks, clusters or marks forks may depend on it. The tag signals are
/// derived from [`History::tag_times`] and the repo's pinned ref names by
/// [`History::recount`], so a view restricted to the refs one caller sees
/// recomputes them from that subset ([`RepoMeta::visible`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    /// The root commit of the default branch's first-parent chain: the
    /// start of the project's mainline. Forks keep it; a subtree merged in
    /// later sits off the first-parent chain and does not count.
    pub first_parent_root: Option<String>,
    /// Unix time of the oldest pinned tag (tagger date, or the commit date
    /// of a lightweight tag). Upstreams carry the release history from its
    /// start; forks begin tagging at the fork point.
    pub oldest_tag_time: Option<i64>,
    /// Pinned tags.
    pub tag_count: usize,
    /// Creator time of each pinned tag, by full ref name, read from the
    /// mirror when the mirror's tag still peels to the pinned commit.
    pub tag_times: BTreeMap<String, i64>,
}

impl History {
    /// Derive `oldest_tag_time` and `tag_count` from the pinned ref names
    /// `ref_names` and [`History::tag_times`].
    pub fn recount<'a>(&mut self, ref_names: impl IntoIterator<Item = &'a str>) {
        self.tag_count = 0;
        self.oldest_tag_time = None;
        for n in ref_names {
            if !n.starts_with("refs/tags/") {
                continue;
            }
            self.tag_count += 1;
            if let Some(&t) = self.tag_times.get(n) {
                self.oldest_tag_time = Some(self.oldest_tag_time.map_or(t, |o| o.min(t)));
            }
        }
    }
}

/// Most pinned tag names passed to one `for-each-ref` call.
const TAG_NAMES_PER_CALL: usize = 500;

fn is_hex_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Most bytes read from one git command here **[T]**: a line per root
/// commit, or per tag of one call.
const MAX_GIT_OUTPUT: u64 = 64 << 20;

fn git_stdout(mut cmd: std::process::Command) -> Result<String> {
    let out =
        child::output(&mut cmd, None, ChildLimits::INDEX, MAX_GIT_OUTPUT).context("run git")?;
    if !out.status.success() {
        anyhow::bail!(
            "git failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Read [`History`] from a bare mirror, read-only: `rev-list` and
/// `for-each-ref` only, through the hardened git of `lanternfish_core` (cleared
/// environment, `core.hooksPath=/dev/null`, no system or global config),
/// with explicit arguments and a validated commit id. Only the tags of
/// `pinned` count; a mirror tag that is not pinned, or no longer peels to
/// its pinned commit, contributes nothing (R44).
pub fn read_history(git: &GitRepo, commit: &str, pinned: &[RefEntry]) -> Result<History> {
    if !is_hex_oid(commit) {
        anyhow::bail!("not a commit id: {commit:?}");
    }
    let mut cmd = git.command();
    cmd.args([
        "rev-list",
        "--first-parent",
        "--max-parents=0",
        commit,
        "--",
    ]);
    let first_parent_root = git_stdout(cmd)?
        .lines()
        .map(str::trim)
        .find(|l| is_hex_oid(l))
        .map(str::to_string);
    let mut h = History {
        first_parent_root,
        ..History::default()
    };
    let want: HashMap<&str, &str> = pinned
        .iter()
        .filter(|r| r.name.starts_with("refs/tags/"))
        .map(|r| (r.name.as_str(), r.commit.as_str()))
        .collect();
    // Only the pinned tags are asked for, by exact name (a ref name holds
    // no glob character), so unpinned tags can neither be read nor crowd a
    // pinned one out of a line cap (R44).
    let mut names: Vec<&str> = want.keys().copied().collect();
    names.sort_unstable();
    for chunk in names.chunks(TAG_NAMES_PER_CALL) {
        let mut cmd = git.command();
        cmd.args([
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(*objectname)%00%(creatordate:unix)",
            "--",
        ]);
        cmd.args(chunk);
        let tags = git_stdout(cmd)?;
        for l in tags.lines() {
            let mut it = l.split('\0');
            let (Some(name), Some(obj), Some(peeled), Some(time)) =
                (it.next(), it.next(), it.next(), it.next())
            else {
                continue;
            };
            let Some(&pin) = want.get(name) else {
                continue;
            };
            if pin != obj && pin != peeled {
                continue;
            }
            if let Ok(t) = time.trim().parse::<i64>() {
                h.tag_times.insert(name.to_string(), t);
            }
        }
    }
    h.recount(pinned.iter().map(|r| r.name.as_str()));
    Ok(h)
}

/// What the resolver needs to know about a repo of the corpus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoMeta {
    /// Manifest repo id.
    pub repo_id: String,
    /// Clone URL (matched against git dependency specs).
    pub clone_url: String,
    /// Every pinned commit of the repo (fork clusters share commits).
    pub ref_commits: Vec<String>,
    /// The pinned ref names, parallel to `ref_commits`.
    pub ref_names: Vec<String>,
    /// The default branch (full ref name).
    pub default_branch: String,
    /// History signals read from the mirror (empty when unavailable).
    pub history: History,
}

impl RepoMeta {
    /// This repo as a caller who sees only the refs `sees_ref` admits:
    /// `None` when they see none of them. Pinned commits, ref names and tag
    /// signals come from the visible refs only; the first-parent root only
    /// when the default branch is visible (R44).
    pub fn visible(&self, sees_ref: impl Fn(&str) -> bool) -> Option<RepoMeta> {
        let keep: Vec<usize> = (0..self.ref_names.len())
            .filter(|&i| sees_ref(&self.ref_names[i]))
            .collect();
        if keep.is_empty() {
            return None;
        }
        let ref_names: Vec<String> = keep.iter().map(|&i| self.ref_names[i].clone()).collect();
        let ref_commits = keep
            .iter()
            .filter_map(|&i| self.ref_commits.get(i).cloned())
            .collect();
        let mut history = History {
            first_parent_root: self
                .history
                .first_parent_root
                .clone()
                .filter(|_| ref_names.contains(&self.default_branch)),
            tag_times: self
                .history
                .tag_times
                .iter()
                .filter(|(n, _)| ref_names.contains(n))
                .map(|(n, t)| (n.clone(), *t))
                .collect(),
            ..History::default()
        };
        history.recount(ref_names.iter().map(String::as_str));
        Some(RepoMeta {
            repo_id: self.repo_id.clone(),
            clone_url: self.clone_url.clone(),
            ref_commits,
            ref_names,
            default_branch: self.default_branch.clone(),
            history,
        })
    }
}

impl From<&RepoEntry> for RepoMeta {
    fn from(r: &RepoEntry) -> Self {
        RepoMeta {
            repo_id: r.repo_id.clone(),
            clone_url: r.clone_url.clone(),
            ref_commits: r.refs.iter().map(|f| f.commit.clone()).collect(),
            ref_names: r.refs.iter().map(|f| f.name.clone()).collect(),
            default_branch: r.default_branch.clone(),
            history: History::default(),
        }
    }
}

/// Everything extracted from a corpus, before cross-repo resolution.
#[derive(Debug, Clone, Default)]
pub struct Corpus {
    /// Every repo of the manifest that was selected (with or without a snapshot).
    pub repos: Vec<RepoMeta>,
    /// One snapshot per repo (the default branch, for the spike).
    pub snapshots: Vec<SnapshotResult>,
    /// Repos that have no pinned default branch.
    pub repos_without_default_ref: Vec<String>,
    /// Repos whose history signals could not be read, with the reason.
    pub history_unavailable: Vec<(String, String)>,
}

/// Extract the default branch of every repo of `manifest` (or of the repos
/// named in `only`), calling `progress` with each repo id.
pub fn extract_corpus(
    manifest: &Manifest,
    only: &[String],
    parsers: &[&dyn EcosystemParser],
    limits: &Limits,
    progress: impl FnMut(&str),
) -> Result<Corpus> {
    extract_corpus_with(manifest, only, parsers, limits, None, progress)
}

/// [`extract_corpus`], or with `all_refs` every pinned ref of each repo
/// (default branch first, then manifest order), one snapshot per
/// `(repo, ref)`, extracted through `all_refs`' [`ExtractCache`].
pub fn extract_corpus_with(
    manifest: &Manifest,
    only: &[String],
    parsers: &[&dyn EcosystemParser],
    limits: &Limits,
    all_refs: Option<&mut ExtractCache>,
    progress: impl FnMut(&str),
) -> Result<Corpus> {
    let opts = ExtractOptions::with_limits(limits);
    extract_corpus_into(manifest, only, parsers, &opts, all_refs, None, progress)
}

/// [`extract_corpus_with`], told more and with lockfile graphs handed to
/// `locks` as they are read. The corpus then belongs to that
/// [`store::GraphWriter`]. Without `locks` it holds every graph itself,
/// once per snapshot: only for small corpora.
pub fn extract_corpus_into(
    manifest: &Manifest,
    only: &[String],
    parsers: &[&dyn EcosystemParser],
    opts: &ExtractOptions,
    mut all_refs: Option<&mut ExtractCache>,
    mut locks: Option<&mut LockSink<'_>>,
    mut progress: impl FnMut(&str),
) -> Result<Corpus> {
    let mut corpus = Corpus::default();
    for repo in &manifest.repos {
        if !only.is_empty() && !only.contains(&repo.repo_id) {
            continue;
        }
        progress(&repo.repo_id);
        let mut meta = RepoMeta::from(repo);
        let Some(rf) = default_ref(repo) else {
            corpus.repos.push(meta);
            corpus.repos_without_default_ref.push(repo.repo_id.clone());
            continue;
        };
        match GitRepo::open(&repo.mirror_path)
            .map_err(anyhow::Error::from)
            .and_then(|g| read_history(&g, &rf.commit, &repo.refs))
        {
            Ok(h) => meta.history = h,
            Err(e) => corpus
                .history_unavailable
                .push((repo.repo_id.clone(), format!("{e:#}"))),
        }
        corpus.repos.push(meta);
        match all_refs.as_deref_mut() {
            None => {
                let s = extract_fresh(repo, rf, parsers, opts, locks.as_deref_mut())?;
                corpus.snapshots.push(s);
            }
            Some(cache) => {
                let rest = repo.refs.iter().filter(|r| r.name != rf.name);
                for r in std::iter::once(rf).chain(rest) {
                    let s = extract_cached(repo, r, parsers, opts, cache, locks.as_deref_mut())?;
                    corpus.snapshots.push(s);
                }
            }
        }
    }
    Ok(corpus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_core::git::git_cmd;

    /// Run hardened git in `dir` with a fixed identity and date.
    fn git(dir: &std::path::Path, date: u32, args: &[&str]) -> String {
        let mut cmd = git_cmd(dir);
        let when = format!("@{date} +0000");
        cmd.args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_AUTHOR_DATE", &when)
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_DATE", &when);
        git_stdout(cmd).unwrap().trim().to_string()
    }

    fn git_in(dir: &std::path::Path, args: &[&str], input: &[u8]) -> String {
        use std::io::Write;
        let mut cmd = git_cmd(dir);
        cmd.args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_AUTHOR_DATE", "@0 +0000")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_DATE", "@0 +0000")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Per-ref extraction through the cache: refs that share their manifests
    /// are parsed once, a ref that changes one is parsed again, and every
    /// snapshot equals a fresh extraction.
    #[test]
    fn cached_per_ref_extraction_equals_fresh_and_parses_less() {
        let dir =
            std::env::temp_dir().join(format!("lanternfish-deps-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut init = lanternfish_core::git::hardened_git();
        init.args(["init", "-q", "--bare"]).arg(&dir);
        git_stdout(init).unwrap();
        let blob = |c: &str| git_in(&dir, &["hash-object", "-w", "--stdin"], c.as_bytes());
        let tree = |files: &[(&str, &str)]| {
            let mut input = Vec::new();
            for (name, oid) in files {
                input.extend_from_slice(format!("100644 blob {oid}\t{name}\0").as_bytes());
            }
            git_in(&dir, &["mktree", "-z"], &input)
        };
        let pkg1 = blob(r#"{"name":"app","version":"1.0.0","dependencies":{"left-pad":"^1.0.0"}}"#);
        let pkg2 = blob(r#"{"name":"app","version":"2.0.0","dependencies":{"left-pad":"^2.0.0"}}"#);
        let readme1 = blob("one\n");
        let readme2 = blob("two\n");
        let trees = [
            (
                "refs/heads/main",
                tree(&[("README", &readme1), ("package.json", &pkg1)]),
            ),
            (
                "refs/tags/v1.0.1",
                tree(&[("README", &readme2), ("package.json", &pkg1)]),
            ),
            (
                "refs/tags/v1.0.0",
                tree(&[("README", &readme1), ("package.json", &pkg1)]),
            ),
            (
                "refs/tags/v2.0.0",
                tree(&[("README", &readme1), ("package.json", &pkg2)]),
            ),
        ];
        let refs: Vec<RefEntry> = trees
            .iter()
            .map(|(name, t)| {
                let commit = git_in(&dir, &["commit-tree", t, "-m", name], b"");
                RefEntry {
                    name: name.to_string(),
                    commit,
                    root_tree: t.clone(),
                }
            })
            .collect();
        let manifest = Manifest {
            format_version: 1,
            tier: "t".into(),
            repos: vec![RepoEntry {
                repo_id: "h/app".into(),
                host: "h".into(),
                clone_url: "https://h/app".into(),
                mirror_path: dir.clone(),
                hash_algo: lanternfish_core::HashAlgo::Sha1,
                default_branch: "refs/heads/main".into(),
                refs: refs.clone(),
            }],
        };
        let owned = default_parsers();
        let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
        let mut cache = ExtractCache {
            verify_every: 1,
            ..ExtractCache::default()
        };
        let c = extract_corpus_with(
            &manifest,
            &[],
            &parsers,
            &Limits::DEFAULT,
            Some(&mut cache),
            |_| {},
        )
        .unwrap();
        assert_eq!(c.snapshots.len(), 4);
        for (s, rf) in c.snapshots.iter().zip(&refs) {
            assert_eq!(s.snapshot.ref_name, rf.name);
            let fresh =
                extract_snapshot(&manifest.repos[0], rf, &parsers, &Limits::DEFAULT).unwrap();
            assert_eq!(s.output, fresh.output);
            assert_eq!(s.snapshot, fresh.snapshot);
        }
        assert!(!c.snapshots[0].output.dependencies.is_empty());
        let st = &cache.stats;
        assert_eq!((st.snapshots, st.verified), (4, 4));
        assert_eq!(st.naive_file_reads, 4);
        // package.json at pkg1 once, at pkg2 once.
        assert_eq!((st.blob_reads, st.distinct_blobs_parsed), (2, 2));
        // Five groups per snapshot naively (JVM, JS, Go/Cargo, Python/.NET,
        // gitlink); with the cache, the five of the first ref plus the JS
        // group of the ref that changes package.json.
        assert_eq!(st.naive_group_parses, 20);
        assert_eq!(st.group_parses, 6);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A bare repository whose refs all have the same package.json, `links`
    /// links and one more link each; the length of the cache in writing after
    /// all of them were extracted.
    fn written_cache(links: usize) -> usize {
        let dir = std::env::temp_dir().join(format!(
            "lanternfish-deps-cache-links-{links}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut init = lanternfish_core::git::hardened_git();
        init.args(["init", "-q", "--bare"]).arg(&dir);
        git_stdout(init).unwrap();
        let blob = |c: &str| git_in(&dir, &["hash-object", "-w", "--stdin"], c.as_bytes());
        let (package, target) = (blob("{}"), blob("x"));
        let link = |name: String| format!("120000 blob {target}\t{name}\0");
        let many: String = (0..links).map(|i| link(format!("l{i:06}"))).collect();
        let refs: Vec<RefEntry> = (0..4)
            .map(|n| {
                let tree = format!("{many}{}", link(format!("n{n}")));
                let tree = format!("{tree}100644 blob {package}\tpackage.json\0");
                let root_tree = git_in(&dir, &["mktree", "-z"], tree.as_bytes());
                RefEntry {
                    name: format!("refs/heads/b{n}"),
                    commit: git_in(&dir, &["commit-tree", &root_tree, "-m", "m"], b""),
                    root_tree,
                }
            })
            .collect();
        let repo = RepoEntry {
            repo_id: "h/app".into(),
            host: "h".into(),
            clone_url: "https://h/app".into(),
            mirror_path: dir.clone(),
            hash_algo: lanternfish_core::HashAlgo::Sha1,
            default_branch: "refs/heads/b0".into(),
            refs: refs.clone(),
        };
        let owned = default_parsers();
        let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
        let mut cache = ExtractCache::default();
        for rf in &refs {
            extract_snapshot_cached(&repo, rf, &parsers, &Limits::DEFAULT, &mut cache).unwrap();
        }
        // Each ref has its own entries: a link can change what a parser says.
        assert_eq!(cache.stats.group_parses, 4 * 5);
        assert_eq!(cache.parses.len(), 4 * 5);
        std::fs::remove_dir_all(&dir).unwrap();
        format!("{cache:?}").len()
    }

    /// What is kept for a ref does not grow with the links in its tree. The
    /// cache in writing has all its keys and all that it holds under them.
    #[test]
    fn the_cache_does_not_grow_with_the_links_of_a_tree() {
        let (few, many) = (written_cache(1), written_cache(2000));
        assert!(many < few + 1000, "{few} and {many}");
    }

    /// Inputs that differ in one thing alone have different keys.
    #[test]
    fn no_two_inputs_share_a_cache_key() {
        type Input = (
            Vec<(&'static str, &'static str, FileKind)>,
            Vec<&'static str>,
            Vec<(&'static str, &'static str)>,
            Vec<&'static str>,
        );
        let key_in = |repo: &str, group, (files, unread, links, symlinks): &Input| {
            let files: Vec<parser::Selected> = files
                .iter()
                .map(|(path, oid, kind)| parser::Selected {
                    parser: 0,
                    path: path.to_string(),
                    blob_oid: oid.to_string(),
                    kind: *kind,
                })
                .collect();
            let owned =
                |all: &[&str]| -> Vec<String> { all.iter().map(|p| p.to_string()).collect() };
            let links: Vec<Gitlink> = links
                .iter()
                .map(|(path, commit)| Gitlink {
                    path: path.to_string(),
                    is_text: true,
                    commit: commit.to_string(),
                })
                .collect();
            group_key(
                (repo, "u"),
                &Limits::DEFAULT,
                group,
                &files.iter().collect::<Vec<_>>(),
                &owned(unread),
                &links,
                &owned(symlinks),
            )
        };
        let key = |input: &Input| key_in("h/r", ParserGroup::Js, input);
        use FileKind::{Lockfile, Manifest};
        let base: Input = (
            vec![("f", "1", Manifest)],
            vec!["u"],
            vec![("g", "2")],
            vec!["s"],
        );
        let with = |change: &dyn Fn(&mut Input)| {
            let mut input = base.clone();
            change(&mut input);
            input
        };
        let all: Vec<Input> = vec![
            base.clone(),
            with(&|i| i.0[0].0 = "f2"),
            with(&|i| i.0[0].1 = "12"),
            with(&|i| i.0[0].2 = Lockfile),
            with(&|i| i.1[0] = "u2"),
            with(&|i| i.2[0].0 = "g2"),
            with(&|i| i.2[0].1 = "22"),
            with(&|i| i.3[0] = "s2"),
            // The same path in another list.
            (vec![], vec!["p"], vec![], vec![]),
            (vec![], vec![], vec![("p", "")], vec![]),
            (vec![], vec![], vec![], vec!["p"]),
            (vec![("p", "", Manifest)], vec![], vec![], vec![]),
            (vec![], vec![], vec![], vec![]),
            // One path, or two that read the same when put together.
            (vec![], vec!["ab"], vec![], vec![]),
            (vec![], vec!["a", "b"], vec![], vec![]),
            (vec![], vec!["", "ab"], vec![], vec![]),
            (vec![], vec!["a"], vec![], vec!["b"]),
            // Paths with the names of the lists, and with control characters.
            (vec![], vec!["links", "symlinks"], vec![], vec![]),
            (vec![], vec![], vec![], vec!["links", "symlinks"]),
            (vec![], vec!["links", "p\u{1}2"], vec![], vec![]),
            (vec![], vec![], vec![("p", "2"), ("links", "")], vec![]),
            (vec![("p\u{1}1", "2", Manifest)], vec![], vec![], vec![]),
            (vec![("p", "1\u{1}2", Manifest)], vec![], vec![], vec![]),
        ];
        for (i, a) in all.iter().enumerate() {
            assert_eq!(key(a), key(&a.clone()));
            for b in &all[i + 1..] {
                assert_ne!(key(a), key(b), "{a:?} and {b:?}");
            }
        }
        assert_ne!(key(&base), key_in("h/r2", ParserGroup::Js, &base));
        assert_ne!(key(&base), key_in("h/r", ParserGroup::Jvm, &base));

        // The files that only the facts pass reads, in the keys of its maps.
        let extras = |all: &[(&str, &str)]| {
            let all: Vec<(String, String)> = all
                .iter()
                .map(|(p, o)| (p.to_string(), o.to_string()))
                .collect();
            key_with_extras(&key(&base), &all)
        };
        let all = [
            extras(&[]),
            extras(&[("a", "1")]),
            extras(&[("b", "1")]),
            extras(&[("a", "2")]),
            extras(&[("a1", "")]),
            extras(&[("a", "1"), ("b", "1")]),
            key_with_extras(&key(&all[1]), &[]),
        ];
        for (i, a) in all.iter().enumerate() {
            assert!(!all[i + 1..].contains(a), "{i}");
        }
    }

    /// Nor do inputs that differ in one limit, or in whether the path of a
    /// submodule is text.
    #[test]
    fn a_cache_key_has_every_limit() {
        let key = |is_text: bool, change: &dyn Fn(&mut Limits)| {
            let mut limits = Limits::DEFAULT;
            change(&mut limits);
            let link = Gitlink {
                path: "g\u{FFFD}".into(),
                is_text,
                commit: "2".into(),
            };
            let group = ParserGroup::Js;
            group_key(("h/r", "u"), &limits, group, &[], &[], &[link], &[])
        };
        let all = [
            key(true, &|_| {}),
            key(false, &|_| {}),
            key(true, &|l| l.max_manifest_bytes += 1),
            key(true, &|l| l.max_lockfile_bytes += 1),
            key(true, &|l| l.max_files_per_snapshot += 1),
            key(true, &|l| l.max_snapshot_bytes += 1),
            key(true, &|l| l.max_facts_per_file += 1),
            key(true, &|l| l.max_nesting += 1),
            key(true, &|l| l.max_indirection += 1),
            key(true, &|l| l.max_steps += 1),
            key(true, &|l| l.max_managed_rows += 1),
        ];
        for (i, a) in all.iter().enumerate() {
            assert!(!all[i + 1..].contains(a), "{i}");
        }
    }

    /// Two refs with the same multi-module Maven tree (a local parent): the
    /// second reuses the first's cached parse, which must still equal a
    /// fresh extraction of that ref, so no published-form basis may name a
    /// ref of the repo's own snapshot.
    #[test]
    fn cached_maven_verdicts_name_no_ref_of_their_own_snapshot() {
        let dir =
            std::env::temp_dir().join(format!("lanternfish-deps-cache-mvn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut init = lanternfish_core::git::hardened_git();
        init.args(["init", "-q", "--bare"]).arg(&dir);
        git_stdout(init).unwrap();
        let blob = |c: &str| git_in(&dir, &["hash-object", "-w", "--stdin"], c.as_bytes());
        let tree = |entries: &[(&str, &str, &str)]| {
            let mut input = Vec::new();
            for (mode, name, oid) in entries {
                let kind = if *mode == "040000" { "tree" } else { "blob" };
                input.extend_from_slice(format!("{mode} {kind} {oid}\t{name}\0").as_bytes());
            }
            git_in(&dir, &["mktree", "-z"], &input)
        };
        let root = blob(
            "<project><groupId>org.x</groupId><artifactId>x-root</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>sub</module></modules></project>",
        );
        let sub = blob(
            "<project><parent><groupId>org.x</groupId><artifactId>x-root</artifactId><version>1</version></parent>\
             <artifactId>sub</artifactId><dependencies><dependency><groupId>org.y</groupId>\
             <artifactId>y</artifactId><version>2</version></dependency></dependencies></project>",
        );
        let sub_tree = tree(&[("100644", "pom.xml", &sub)]);
        let t = tree(&[("100644", "pom.xml", &root), ("040000", "sub", &sub_tree)]);
        let refs: Vec<RefEntry> = ["refs/heads/main", "refs/tags/v1"]
            .iter()
            .map(|name| RefEntry {
                name: name.to_string(),
                commit: git_in(&dir, &["commit-tree", &t, "-m", name], b""),
                root_tree: t.clone(),
            })
            .collect();
        let manifest = Manifest {
            format_version: 1,
            tier: "t".into(),
            repos: vec![RepoEntry {
                repo_id: "h/mvn".into(),
                host: "h".into(),
                clone_url: "https://h/mvn".into(),
                mirror_path: dir.clone(),
                hash_algo: lanternfish_core::HashAlgo::Sha1,
                default_branch: "refs/heads/main".into(),
                refs: refs.clone(),
            }],
        };
        let owned = default_parsers();
        let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
        let mut cache = ExtractCache {
            verify_every: 1,
            ..ExtractCache::default()
        };
        let c = extract_corpus_with(
            &manifest,
            &[],
            &parsers,
            &Limits::DEFAULT,
            Some(&mut cache),
            |_| {},
        )
        .unwrap();
        assert_eq!((cache.stats.snapshots, cache.stats.verified), (2, 2));
        for s in &c.snapshots {
            let d = s
                .output
                .dependencies
                .iter()
                .find(|d| d.coordinate.name == "org.y:y")
                .unwrap();
            let p = d.published.as_ref().unwrap();
            assert_eq!(p.form, PublishedForm::Confirmed);
            assert!(p.basis.is_empty(), "{p:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A mainline root, a second root merged in as a subtree (second
    /// parent), and lightweight tags on both: the first-parent root is the
    /// mainline's, and the oldest pinned tag is the subtree's.
    #[test]
    fn history_reads_the_first_parent_root_and_tags() {
        let dir =
            std::env::temp_dir().join(format!("lanternfish-deps-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut init = lanternfish_core::git::hardened_git();
        init.args(["init", "-q", "--bare"]).arg(&dir);
        git_stdout(init).unwrap();
        let tree = git(&dir, 0, &["mktree"]);
        let main_root = git(&dir, 1000, &["commit-tree", &tree, "-m", "main"]);
        let sub_root = git(&dir, 500, &["commit-tree", &tree, "-m", "subtree"]);
        let merge = git(
            &dir,
            2000,
            &[
                "commit-tree",
                &tree,
                "-p",
                &main_root,
                "-p",
                &sub_root,
                "-m",
                "merge",
            ],
        );
        git(&dir, 0, &["update-ref", "refs/tags/v1", &main_root]);
        git(&dir, 0, &["update-ref", "refs/tags/sub-v0", &sub_root]);
        // Neither of these counts (R44): a tag the manifest does not pin,
        // and a pinned tag the mirror has since moved off its pinned commit.
        let ancient = git(&dir, 10, &["commit-tree", &tree, "-m", "ancient"]);
        git(&dir, 0, &["update-ref", "refs/tags/unpinned", &ancient]);
        git(&dir, 0, &["update-ref", "refs/tags/moved", &ancient]);
        let pin = |name: &str, commit: &str| RefEntry {
            name: name.into(),
            commit: commit.into(),
            root_tree: tree.clone(),
        };
        let pinned = [
            pin("refs/heads/main", &merge),
            pin("refs/tags/moved", &main_root),
            pin("refs/tags/sub-v0", &sub_root),
            pin("refs/tags/v1", &main_root),
        ];

        let repo = GitRepo::open(&dir).unwrap();
        let h = read_history(&repo, &merge, &pinned).unwrap();
        assert_eq!(h.first_parent_root.as_deref(), Some(main_root.as_str()));
        // `moved` is pinned, so it counts, but its time is unknown.
        assert_eq!((h.oldest_tag_time, h.tag_count), (Some(500), 3));
        assert_eq!(
            h.tag_times.keys().collect::<Vec<_>>(),
            ["refs/tags/sub-v0", "refs/tags/v1"]
        );
        let h = read_history(&repo, &merge, &pinned[..1]).unwrap();
        assert_eq!((h.oldest_tag_time, h.tag_count), (None, 0));
        // Only a full commit id is ever passed to git.
        for bad in ["HEAD", "--all", "", &merge[..12]] {
            assert!(read_history(&repo, bad, &pinned).is_err(), "{bad:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

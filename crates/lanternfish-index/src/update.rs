//! Incremental updates and compaction of a [`Snapshot`] (lever P2.6-lite,
//! contracts section 13).
//!
//! An update computes the overlay of the new manifest against the base,
//! cumulatively (it replaces the previous overlay):
//! 1. A ref whose (repo, name) is in the base with the same root tree is
//!    read from the base unchanged.
//! 2. Any other ref is derived from a base ref of its repo (the same name,
//!    else the base's default branch): `git diff-tree -r --no-renames` of
//!    the two root trees. Changed and removed paths become tombstones;
//!    added and changed entries go through
//!    the caller's [`lanternfish_core::SkipRules`] (which must be the
//!    base's: an update under other rules fails with [`RulesChanged`]) and,
//!    when indexed, become
//!    adds. A ref with no base ref in its repo (or whose base tree is gone
//!    from the mirror) is listed in full (`ls-tree -r`).
//! 3. Blobs the base already has are referenced by base doc; never-seen
//!    blobs are indexed once into the overlay segment. A ref unchanged
//!    since the previous overlay reuses that overlay's entry, re-indexing
//!    its overlay blobs from the previous overlay's content (no git reads).
//! 4. The overlay segment and its `overlay.json` are fsynced, then
//!    `CURRENT` is published ([`crate::snapshot::publish`]); segments the
//!    new generation does not name are deleted afterwards, and any left by
//!    a crash are deleted by the next update.
//!
//! Compaction ([`compact`]) is a full rebuild of the current manifest into a
//! new base segment, published the same way.
//!
//! With a [`NavBuild`] ([`update_with_nav`], [`compact_with_nav`]) each new
//! segment also gets its `nav.lfnav`, written and fsynced before the
//! segment directory's fsync and `CURRENT` (docs/design/nav.md §6.3,
//! [`crate::nav`]). With a [`Request`] ([`update_with_scip`],
//! [`compact_with_scip`]) it then gets its prepared SCIP files and, last of
//! all, its table ([`crate::scip::publish`]).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::{
    BlobKey, BlobReader, Bounded, EntryMode, GitRepo, IndexStats, Manifest, SkipReason, SkipRules,
};

use lanternfish_core::git::child::{self, ChildLimits, LimitKind};
use lanternfish_core::{Lease, LeaseError};

use crate::build::{IndexBuilder, SkipCounts};
use crate::format::{CONTENT_FILE, INDEX_FILE};
use crate::limits::{BuildOpts, OverlayUse, check_repo};
use crate::locks::{
    BASE_IN_PLACE_PIN, PINS_DIR, PublishGuard, PublishMode, TRASH_PREFIX, pin_path,
    record_segments, writer_lock,
};
use crate::nav::{self, NavBuild, NavView};
use crate::reader::{ContentCorrupt, Index};
use crate::scheme::{AnyScheme, TrigramScheme};
use crate::scip::publish::{self, Published, Request, Run};
use crate::scip::table::{self, Segment};
use crate::snapshot::{
    Add, BASE_IN_PLACE, BaseRecord, CURRENT_FILE, DocRef, MANIFESTS_DIR, OVERLAY_FILE, OverlayData,
    OverlayRecord, OverlayRef, RefSource, SEGMENTS_DIR, SNAPSHOT_FORMAT, Snapshot, SnapshotRecord,
    fsync, is_manifest_copy_name, publish, read_record, write_manifest_copy, write_synced,
};
use crate::sparse::SparseScheme;

/// An update asked for other skip rules than the base was built under. An
/// overlay never mixes rules with its base; a full rebuild (`compact`) is
/// needed (docs/design/content-rules.md §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "the content rules changed since the base was built; compact (a full rebuild) instead of updating"
)]
pub struct RulesChanged;

/// Test-only: milliseconds to sleep between the durable steps of an update
/// or compaction, so that the crash test's kills land inside every step.
pub const TEST_PAUSE_ENV: &str = "LANTERNFISH_TEST_UPDATE_PAUSE_MS";

/// The test seams below are compiled in only with the `test-seams` feature,
/// which only builds with test targets enable (`cargo test`, `cargo build
/// --all-targets`: dev-dependency features unify); any build without test
/// targets ignores their environment variables.
pub const TEST_SEAMS: bool = cfg!(feature = "test-seams");

/// The loud start-up warning for a binary that carries the test seams (a
/// binary from a build with test targets), or `None`.
pub fn test_seams_warning(binary: &str) -> Option<String> {
    (TEST_SEAMS || lanternfish_nav::supervisor::TEST_SEAMS).then(|| {
        format!(
            "{binary} was built with a test-seams feature (lanternfish-index's or \
             lanternfish-nav's; a build with test targets): LANTERNFISH_TEST_* variables can \
             kill it, fail its writes or crash its nav workers. Never run this binary in \
             production; build without test targets."
        )
    })
}

/// Print [`test_seams_warning`] to stderr, if any.
pub fn warn_if_test_seams(binary: &str) {
    if let Some(w) = test_seams_warning(binary) {
        eprintln!("WARNING: {w}");
    }
}

/// Sleep for [`TEST_PAUSE_ENV`] milliseconds, if set (`test-seams` only).
#[cfg(feature = "test-seams")]
fn test_pause() {
    if let Some(ms) = std::env::var(TEST_PAUSE_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// Test-only: `LANTERNFISH_TEST_CRASH_AT=<n>` SIGKILLs the process when it
/// reaches its n-th fault point (counted from 0), before the point's pause.
pub const TEST_CRASH_AT_ENV: &str = "LANTERNFISH_TEST_CRASH_AT";

/// Test-only: when set, every fault point passed prints
/// `FAULT <n> <name>` on stderr, so a test can learn the points of a run.
pub const TEST_COUNT_FAULTS_ENV: &str = "LANTERNFISH_TEST_COUNT_FAULTS";

/// A named, numbered fault point at a durable step boundary of an update
/// or compaction. A no-op unless a test env var is set (the same exposure
/// as [`TEST_PAUSE_ENV`]; never reached on the query path). Then it
/// reports (`TEST_COUNT_FAULTS_ENV`), kills the process with SIGKILL (no
/// destructors, no unwinding: `kill -9` semantics) at the point chosen by
/// `TEST_CRASH_AT_ENV`, and applies the [`test_pause`].
pub(crate) fn test_fault(point: &'static str) {
    #[cfg(feature = "test-seams")]
    test_fault_impl(point);
    #[cfg(not(feature = "test-seams"))]
    let _ = point;
}

#[cfg(feature = "test-seams")]
fn test_fault_impl(point: &'static str) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let crash_at = std::env::var(TEST_CRASH_AT_ENV)
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    let count = std::env::var_os(TEST_COUNT_FAULTS_ENV).is_some();
    if crash_at.is_some() || count {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        if count {
            eprintln!("FAULT {n} {point}");
        }
        if crash_at == Some(n) {
            // SAFETY: kill(2) on our own pid with SIGKILL; no memory is touched.
            #[allow(unsafe_code)]
            unsafe {
                libc::kill(libc::getpid(), libc::SIGKILL);
            }
            // Delivery to the own process is not guaranteed to be synchronous
            // here, and a failed kill must not turn into a hang: abort ends
            // the run with SIGABRT, which the crash test rejects (it demands
            // signal 9).
            std::thread::sleep(std::time::Duration::from_secs(5));
            std::process::abort();
        }
    }
    test_pause();
}

/// Test-only: `LANTERNFISH_TEST_ENOSPC_AT=<n>` makes the n-th I/O fault
/// point a run passes (counted from 0) and every later one fail with
/// `ENOSPC`, as a disk that filled up and stays full would.
pub const TEST_ENOSPC_AT_ENV: &str = "LANTERNFISH_TEST_ENOSPC_AT";

/// A named, numbered I/O fault point just before a write (the same
/// exposure as [`test_fault`]: a no-op unless a test env var is set, never
/// on the query path). With [`TEST_COUNT_FAULTS_ENV`] it prints
/// `IOFAULT <n> <name>` on stderr; with [`TEST_ENOSPC_AT_ENV`] it fails
/// from the chosen point on.
pub(crate) fn test_io_fault(point: &'static str) -> std::io::Result<()> {
    #[cfg(feature = "test-seams")]
    return test_io_fault_impl(point);
    #[cfg(not(feature = "test-seams"))]
    {
        let _ = point;
        Ok(())
    }
}

#[cfg(feature = "test-seams")]
fn test_io_fault_impl(point: &'static str) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let at = std::env::var(TEST_ENOSPC_AT_ENV)
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    let count = std::env::var_os(TEST_COUNT_FAULTS_ENV).is_some();
    if at.is_some() || count {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        if count {
            eprintln!("IOFAULT {n} {point}");
        }
        if at.is_some_and(|a| n >= a) {
            return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
        }
    }
    Ok(())
}

/// The status of a [`DiffRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffStatus {
    /// `A`: only the new side exists.
    Added,
    /// `D`: only the old side exists.
    Deleted,
    /// `M`: both sides exist with the same mode class (content or
    /// permission change).
    Modified,
    /// `T`: both sides exist with different mode classes (e.g. file to
    /// symlink, file to gitlink).
    TypeChanged,
}

/// One side of a [`DiffRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DiffSide {
    /// Entry mode.
    pub mode: EntryMode,
    /// Object id (a blob, or a gitlink's commit), lowercase hex.
    pub oid: String,
}

/// One full record of `git diff-tree -r -z --raw --no-abbrev` output.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DiffRecord {
    /// Status.
    pub status: DiffStatus,
    /// The old side; `None` exactly for [`DiffStatus::Added`].
    pub old: Option<DiffSide>,
    /// The new side; `None` exactly for [`DiffStatus::Deleted`].
    pub new: Option<DiffSide>,
    /// Raw path bytes (may be non-UTF-8), never empty.
    pub path: Vec<u8>,
}

/// `S_IFMT` of a git mode: the class that tells `M` from `T`.
const MODE_CLASS: u32 = 0o170000;

/// Parse one record header, `:<mode> <mode> <oid> <oid> <status>`, and its
/// path. Strict: anything else is an error, never a dropped row.
fn parse_record(head: &[u8], path: &[u8]) -> Result<DiffRecord> {
    let head = std::str::from_utf8(head).context("diff-tree: non-UTF-8 record header")?;
    let rest = head
        .strip_prefix(':')
        .with_context(|| format!("diff-tree: unexpected record {head:?}"))?;
    let parts: Vec<&str> = rest.split(' ').collect();
    let [om, nm, oo, no, st] = parts.as_slice() else {
        bail!("diff-tree: unexpected record {head:?}");
    };
    ensure!(!path.is_empty(), "diff-tree: empty path after {head:?}");
    let mode_ok = |m: &str| m.len() == 6 && m.bytes().all(|b| (b'0'..=b'7').contains(&b));
    ensure!(
        mode_ok(om) && mode_ok(nm),
        "diff-tree: bad modes in {head:?}"
    );
    let hex_ok = |o: &str| {
        matches!(o.len(), 40 | 64) && o.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    ensure!(
        hex_ok(oo) && hex_ok(no) && oo.len() == no.len(),
        "diff-tree: bad object ids in {head:?}"
    );
    let side = |m: &str, o: &str| -> Result<Option<DiffSide>> {
        let zero_mode = m == "000000";
        let zero_oid = o.bytes().all(|b| b == b'0');
        match (zero_mode, zero_oid) {
            (true, true) => Ok(None),
            (false, false) => Ok(Some(DiffSide {
                mode: EntryMode::from_octal(m)
                    .with_context(|| format!("diff-tree: mode in {head:?}"))?,
                oid: o.to_owned(),
            })),
            _ => bail!("diff-tree: a side is half absent in {head:?}"),
        }
    };
    let (old, new) = (side(om, oo)?, side(nm, no)?);
    let class = |s: &Option<DiffSide>| s.as_ref().map(|s| s.mode.bits() & MODE_CLASS);
    let status = match (*st, &old, &new) {
        ("A", None, Some(_)) => DiffStatus::Added,
        ("D", Some(_), None) => DiffStatus::Deleted,
        ("M", Some(_), Some(_)) if class(&old) == class(&new) => DiffStatus::Modified,
        ("T", Some(_), Some(_)) if class(&old) != class(&new) => DiffStatus::TypeChanged,
        _ => bail!(
            "diff-tree: status {st:?} disagrees with its sides, or is unexpected, for {:?}",
            String::from_utf8_lossy(path)
        ),
    };
    Ok(DiffRecord {
        status,
        old,
        new,
        path: path.to_vec(),
    })
}

/// Parse `git diff-tree -r -z --raw --no-abbrev` output into full records
/// (contracts section 13). Strict:
/// - each record is `:<mode> <mode> <oid> <oid> <A|D|M|T>`, NUL, a
///   non-empty path, NUL;
/// - an absent side has mode `000000` and an all-zero id, and only `A`
///   (old) or `D` (new) has one;
/// - both ids are lowercase hex of the same length (40 or 64);
/// - `M` keeps the mode class and `T` changes it;
/// - any other status (`C`, `R`, `U`, `X`), a truncated record or a
///   missing path is an error, never a dropped row.
pub fn parse_diff_tree_records(out: &[u8]) -> Result<Vec<DiffRecord>> {
    let mut records = Vec::new();
    let mut rest = out;
    while !rest.is_empty() {
        let h = rest
            .iter()
            .position(|&b| b == 0)
            .context("diff-tree: truncated record header")?;
        let head = &rest[..h];
        rest = &rest[h + 1..];
        let p = rest.iter().position(|&b| b == 0).with_context(|| {
            format!(
                "diff-tree: no NUL-terminated path after {:?}",
                String::from_utf8_lossy(head)
            )
        })?;
        records.push(parse_record(head, &rest[..p])?);
        rest = &rest[p + 1..];
    }
    Ok(records)
}

/// Most bytes of a tree diff that no other bound is set for.
const DIFF_BYTES: u64 = 512 << 20;

/// Full-record tree diff of `old` against `new` (root tree OIDs), renames
/// off, gitlinks compared by id.
pub fn diff_tree_records(git: &GitRepo, old: &str, new: &str) -> Result<Vec<DiffRecord>> {
    diff_records_within(git, old, new, DIFF_BYTES)
}

/// [`diff_tree_records`] of at most `bytes` as git writes them: more is
/// [`lanternfish_core::Error::GitLimit`].
fn diff_records_within(git: &GitRepo, old: &str, new: &str, bytes: u64) -> Result<Vec<DiffRecord>> {
    let mut cmd = git.command();
    cmd.args([
        "diff-tree",
        "-r",
        "-z",
        "--raw",
        "--no-renames",
        "--no-abbrev",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=none",
        old,
        new,
    ]);
    let out = child::output(&mut cmd, None, ChildLimits::INDEX, bytes)
        .context("running git diff-tree")?;
    ensure!(
        out.status.success(),
        "git diff-tree {old} {new} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    parse_diff_tree_records(&out.stdout)
}

/// One entry of a tree diff (or of a full listing, as all additions): the
/// part of a [`DiffRecord`] an update needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The path existed on the old side (status D, M or T).
    pub old: bool,
    /// The old side's mode and object id (status D, M or T): what the
    /// per-ref skip counts subtract (R114 stage B).
    pub old_side: Option<(EntryMode, String)>,
    /// The new side's mode and object id (status A, M or T).
    pub new: Option<(EntryMode, String)>,
    /// Raw path bytes.
    pub path: Vec<u8>,
}

impl From<DiffRecord> for Change {
    fn from(r: DiffRecord) -> Self {
        Change {
            old: r.old.is_some(),
            old_side: r.old.map(|s| (s.mode, s.oid)),
            new: r.new.map(|s| (s.mode, s.oid)),
            path: r.path,
        }
    }
}

/// Parse `git diff-tree -r -z --raw --no-abbrev` output
/// ([`parse_diff_tree_records`], reduced to [`Change`]s).
pub fn parse_diff_tree(out: &[u8]) -> Result<Vec<Change>> {
    Ok(parse_diff_tree_records(out)?
        .into_iter()
        .map(Change::from)
        .collect())
}

/// Tree diff of `old` against `new` (root tree OIDs), renames off, of at
/// most `bytes` ([`diff_records_within`]).
fn diff_trees(git: &GitRepo, old: &str, new: &str, bytes: u64) -> Result<Vec<Change>> {
    Ok(diff_records_within(git, old, new, bytes)?
        .into_iter()
        .map(Change::from)
        .collect())
}

/// Every non-tree entry of `root` as an addition; `None` when there are
/// more than `most`.
fn list_all(git: &GitRepo, root: &str, most: u64) -> Result<Option<Vec<Change>>> {
    let mut out = Vec::new();
    let mut over = false;
    let r = git.ls_tree_each(root, false, |e| {
        over = out.len() as u64 == most;
        if !over {
            out.push(Change {
                old: false,
                old_side: None,
                new: Some((e.mode, e.oid)),
                path: e.path,
            });
        }
        Ok(!over)
    });
    if over {
        return Ok(None);
    }
    r?;
    Ok(Some(out))
}

/// Whether `e` is a git child that wrote more than its reader takes.
fn over_output(e: &anyhow::Error) -> bool {
    use lanternfish_core::Error::GitLimit;
    let is = |c: &(dyn std::error::Error + 'static)| {
        matches!(
            c.downcast_ref(),
            Some(GitLimit {
                kind: LimitKind::Output,
                ..
            })
        )
    };
    e.chain().any(is)
}

/// An index builder for the base's scheme.
#[derive(Debug)]
enum AnyBuilder {
    Trigram(IndexBuilder<TrigramScheme>),
    Sparse(IndexBuilder<SparseScheme>),
}

impl AnyBuilder {
    fn new(
        dir: &Path,
        scheme: &AnyScheme,
        rules: &SkipRules,
        memory_budget: Option<usize>,
    ) -> Result<Self> {
        let mut b = match scheme {
            AnyScheme::Trigram => AnyBuilder::Trigram(IndexBuilder::new(dir, rules.clone())?),
            AnyScheme::Sparse(s) => {
                AnyBuilder::Sparse(IndexBuilder::with_scheme(dir, s.clone(), rules.clone())?)
            }
        };
        if let Some(bytes) = memory_budget {
            match &mut b {
                AnyBuilder::Trigram(b) => b.set_memory_budget(bytes)?,
                AnyBuilder::Sparse(b) => b.set_memory_budget(bytes)?,
            }
        }
        Ok(b)
    }

    fn add_doc(&mut self, key: &BlobKey, content: &[u8]) -> Result<u32> {
        match self {
            AnyBuilder::Trigram(b) => b.add_doc(key, content),
            AnyBuilder::Sparse(b) => b.add_doc(key, content),
        }
    }

    fn finish(self, fp: &str, tier: &str) -> Result<crate::build::BuildOutput> {
        match self {
            AnyBuilder::Trigram(b) => b.finish(fp, tier),
            AnyBuilder::Sparse(b) => b.finish(fp, tier),
        }
    }
}

/// Fsync an index's two files and its directory.
pub(crate) fn fsync_index_dir(dir: &Path) -> Result<()> {
    for f in [INDEX_FILE, CONTENT_FILE] {
        fsync(&dir.join(f))?;
    }
    fsync(dir)
}

fn remove_path(p: &Path) -> Result<()> {
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("stat {}", p.display())),
        Ok(m) if m.is_dir() => {
            fs::remove_dir_all(p).with_context(|| format!("removing {}", p.display()))
        }
        Ok(_) => fs::remove_file(p).with_context(|| format!("removing {}", p.display())),
    }
}

/// What one [`collect_garbage`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Entries unlinked from the namespace (`CURRENT.tmp`, segments moved
    /// to `trash-*`, stale pin files).
    pub removed: u64,
    /// Garbage segments left in place because a reader pins them; the next
    /// writer retries.
    pub pinned: u64,
}

/// Unlink everything an update or compaction may have left that `rec` does
/// not name, honouring reader pins (design `serving-incremental.md` §2.4):
/// `CURRENT.tmp`; unnamed `segments/ov-*` and `segments/base-*`; the
/// in-place base files once the base lives in a segment, but for prepared
/// files that a live segment's SCIP table names; what a killed writer left
/// among the staged files, which is not counted; and pin files of segments
/// that are gone. A file that was staged is not garbage, whoever may want it:
/// only a publish that has it, or is told that it is given up or to sweep what
/// an ended process left, and `nav strip` remove one ([`crate::scip::publish`]).
/// Runs only under the publish lock held exclusive (`_guard`).
///
/// A garbage segment is unlinked only after GC takes its pin exclusive (a
/// pinned one is skipped and counted in [`GcReport::pinned`]): it is
/// renamed to `segments/trash-<name>-<gen>`, and its pin's lock file is
/// unlinked while still held. The trash itself is deleted by
/// [`remove_trash`], after the publish lock is released.
pub fn collect_garbage(
    dir: &Path,
    rec: &SnapshotRecord,
    _guard: &PublishGuard,
) -> Result<GcReport> {
    let mut r = GcReport::default();
    let tmp = dir.join(format!("{CURRENT_FILE}.tmp"));
    if tmp.exists() {
        remove_path(&tmp)?;
        r.removed += 1;
    }
    publish::clean_staging(dir);
    let keep = record_segments(rec)?;
    // Garbage candidates: pin name -> the paths that make it up.
    let mut cands: std::collections::BTreeMap<String, Vec<PathBuf>> = Default::default();
    let segs = dir.join(SEGMENTS_DIR);
    if segs.is_dir() {
        for e in fs::read_dir(&segs).with_context(|| format!("listing {}", segs.display()))? {
            let e = e?;
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            if !(name.starts_with("ov-") || name.starts_with("base-")) {
                continue;
            }
            if keep.iter().any(|k| k == name) {
                continue;
            }
            cands.entry(name.to_owned()).or_default().push(e.path());
        }
    }
    if rec.base.dir != BASE_IN_PLACE {
        let mut files: Vec<PathBuf> = [INDEX_FILE, CONTENT_FILE, nav::NAV_FILE]
            .into_iter()
            .flat_map(|f| [f.to_owned(), format!("{f}.tmp")])
            .map(|n| dir.join(n))
            .filter(|p| p.exists())
            .collect();
        files.extend(table::unnamed_files_in(dir, rec)?);
        if !files.is_empty() {
            cands.insert(BASE_IN_PLACE_PIN.to_owned(), files);
        }
    }
    // Pin files whose segment is gone (a kill between the move to trash
    // and the unlink, or a reader that pinned a since-collected segment).
    let pins = dir.join(PINS_DIR);
    if pins.is_dir() {
        for e in fs::read_dir(&pins).with_context(|| format!("listing {}", pins.display()))? {
            let name = e?.file_name();
            let Some(name) = name.to_str().and_then(|n| n.strip_suffix(".lock")) else {
                continue;
            };
            if !keep.iter().any(|k| k == name) {
                cands.entry(name.to_owned()).or_default();
            }
        }
    }
    // Unnamed manifest copies need no pin: a reader loads its copy whole
    // while it holds the publish lock shared, which this GC excludes.
    let mdir = dir.join(MANIFESTS_DIR);
    if mdir.is_dir() {
        let named = rec.manifest.as_ref().map(|m| m.path.as_str());
        for e in fs::read_dir(&mdir).with_context(|| format!("listing {}", mdir.display()))? {
            let e = e?;
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            let rel = format!("{MANIFESTS_DIR}/{name}");
            if Some(rel.as_str()) == named {
                continue;
            }
            if is_manifest_copy_name(name) || name.ends_with(".tmp") {
                remove_path(&e.path())?;
                r.removed += 1;
            }
        }
    }
    for (name, paths) in cands {
        let pin = match Lease::exclusive(&pin_path(dir, &name), "lanternfish GC") {
            Ok(l) => l,
            Err(LeaseError::Held { .. }) => {
                r.pinned += 1;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if !paths.is_empty() {
            let trash = unique_trash(&segs, &name, rec.generation)?;
            if name == BASE_IN_PLACE_PIN {
                fs::create_dir_all(&trash)
                    .with_context(|| format!("creating {}", trash.display()))?;
                for p in &paths {
                    let file = p.file_name().context("in-place base file name")?;
                    test_io_fault("trash_rename")
                        .and_then(|()| fs::rename(p, trash.join(file)))
                        .with_context(|| format!("moving {} to trash", p.display()))?;
                    test_fault("trash_file_moved");
                }
            } else {
                for p in &paths {
                    test_io_fault("trash_rename")
                        .and_then(|()| fs::rename(p, &trash))
                        .with_context(|| format!("moving {} to trash", p.display()))?;
                }
            }
            r.removed += 1;
            test_fault("trash_moved");
        } else {
            r.removed += 1;
        }
        // Unlink while held: pin files are opened only under the publish
        // lock, which this GC holds exclusive.
        let lock = pin.lock_file().to_path_buf();
        match fs::remove_file(&lock) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", lock.display())),
        }
        drop(pin);
    }
    Ok(r)
}

/// A fresh `segments/trash-<name>-<gen>[-<n>]` path.
fn unique_trash(segs: &Path, name: &str, generation: u64) -> Result<PathBuf> {
    fs::create_dir_all(segs).with_context(|| format!("creating {}", segs.display()))?;
    for n in 0..1000u32 {
        let leaf = if n == 0 {
            format!("{TRASH_PREFIX}{name}-{generation}")
        } else {
            format!("{TRASH_PREFIX}{name}-{generation}-{n}")
        };
        let p = segs.join(leaf);
        if fs::symlink_metadata(&p).is_err() {
            return Ok(p);
        }
    }
    bail!("no free trash name for {name} in {}", segs.display())
}

/// Delete every `segments/trash-*` entry. No lock is needed: `CURRENT`
/// never names one, and readers pin only what `CURRENT` names. Run it
/// after releasing the publish lock, so a large delete never blocks
/// readers. Returns the number of entries deleted.
pub fn remove_trash(dir: &Path) -> Result<u64> {
    let segs = dir.join(SEGMENTS_DIR);
    let mut n = 0;
    if !segs.is_dir() {
        return Ok(0);
    }
    for e in fs::read_dir(&segs).with_context(|| format!("listing {}", segs.display()))? {
        let e = e?;
        if e.file_name()
            .to_str()
            .is_some_and(|s| s.starts_with(TRASH_PREFIX))
        {
            remove_path(&e.path())?;
            n += 1;
            test_fault("trash_removed");
        }
    }
    Ok(n)
}

/// GC under a short publish window, then trash removal outside it:
/// the cleanup a writer runs before it builds.
fn clean_before_build(dir: &Path, cur: &SnapshotRecord, mode: PublishMode) -> Result<GcReport> {
    let g = PublishGuard::take(dir, mode, "lanternfish writer: cleanup")?;
    let mut r = collect_garbage(dir, cur, &g)?;
    // A nav, SCIP table or prepared file being written into the in-place
    // base by a killed writer (collect_garbage handles the in-place files
    // once the base has left the root). Never a live file.
    if cur.base.dir == BASE_IN_PLACE {
        let tmp = dir.join(nav::NAV_TMP_FILE);
        if tmp.exists() {
            remove_path(&tmp)?;
            r.removed += 1;
        }
        for tmp in table::files_in(dir, true)? {
            // Regular files, so not `remove_path`: it takes directories too.
            fs::remove_file(&tmp).with_context(|| format!("removing {}", tmp.display()))?;
            r.removed += 1;
        }
    }
    drop(g);
    remove_trash(dir)?;
    Ok(r)
}

/// Publish `rec` under the publish lock, after checking that `CURRENT`
/// still names `expected` (the generation the writer read under its writer
/// lock), then collect garbage, release the lock and delete the trash.
/// Returns the bytes written and the GC report.
pub(crate) fn publish_and_collect(
    dir: &Path,
    expected: Option<u64>,
    rec: &SnapshotRecord,
    mode: PublishMode,
) -> Result<(u64, GcReport)> {
    // The work is finished: wait out a momentary reader rather than
    // discard it (review L1).
    let g = PublishGuard::take_to_publish(dir, mode, "lanternfish writer: publishing")?;
    let now = read_record(dir)?.map(|r| r.generation);
    ensure!(
        now == expected,
        "CURRENT changed under the writer lock (generation {now:?}, expected {expected:?}); \
         another writer ignored the lock"
    );
    let bytes = publish(dir, rec)?;
    test_fault("after_publish");
    let gc = collect_garbage(dir, rec, &g)?;
    drop(g);
    test_fault("after_gc");
    remove_trash(dir)?;
    Ok((bytes, gc))
}

/// [`publish_and_collect`], and what became of the precise data. A failure can
/// come after `CURRENT` was replaced: then `scip` is published all the same.
pub(crate) fn publish_with_scip(
    dir: &Path,
    expected: Option<u64>,
    rec: &SnapshotRecord,
    mode: PublishMode,
    scip: Run<'_>,
) -> Result<((u64, GcReport), Published)> {
    match publish_and_collect(dir, expected, rec, mode) {
        Ok(done) => Ok((done, scip.finish())),
        Err(e) => {
            scip.failed(rec.generation);
            Err(e)
        }
    }
}

/// What an update writes, until it is published. Dropped before that, it removes
/// it: nothing names it, and when the volume is full the next writer that would
/// clean up may be long in coming. A failure to remove it is left to that one.
struct Unpublished<'a> {
    dir: &'a Path,
    /// The generation that `CURRENT` named at the start.
    before: u64,
    /// The overlay and the manifest copy.
    made: [PathBuf; 2],
}

impl Drop for Unpublished<'_> {
    fn drop(&mut self) {
        // The writer lock is held, so only this update can have replaced it. A
        // publish can fail after that, or it cannot be told: then all stays.
        let is_before =
            matches!(read_record(self.dir), Ok(Some(rec)) if rec.generation == self.before);
        if is_before {
            for path in &self.made {
                let _ = remove_path(path);
            }
        }
    }
}

/// Counters of one update.
#[derive(Debug, Default)]
struct Counters {
    refs_unchanged: u64,
    refs_derived: u64,
    refs_reused: u64,
    refs_listed_in_full: u64,
    diff_fallbacks: u64,
    diff_entries: u64,
    tombstones: u64,
    adds: u64,
    adds_base_docs: u64,
    blobs_read: u64,
    new_docs: u64,
    new_content_bytes: u64,
    copied_docs: u64,
    /// Docs of the previous overlay that failed their sum and were read
    /// from the mirror instead.
    corrupt_docs_reread: u64,
    /// Old-side blobs read to classify a changed or removed skipped entry
    /// for the per-ref skip counts.
    old_side_reads: u64,
    /// Derived refs whose skip counts were taken from a full listing
    /// because an old-side blob could not be read.
    count_fallbacks: u64,
}

/// One blob as far as the [`Resolver`] has seen it.
#[derive(Debug, Clone, Copy)]
struct BlobState {
    size: u64,
    /// The content part of the verdict: `None` when `Index`, else binary
    /// or LFS. A blob drained over the largest cap is `None` here: its
    /// size decides first, at every path.
    content: Option<SkipReason>,
    /// The blob's doc, once an occurrence within its cap needed it.
    doc: Option<DocRef>,
}

/// Resolves entries to docs, indexing never-seen blobs into the overlay.
struct Resolver<'a> {
    rules: SkipRules,
    base_index: &'a Index,
    base_blob: HashMap<&'a str, u32>,
    prev_blob: HashMap<&'a str, u32>,
    prev_index: Option<&'a Index>,
    /// What is known of each blob seen: its size, the content part of its
    /// verdict, and its doc once it has one. The full verdict is per
    /// occurrence: the size cap depends on the path (D42 globs).
    cache: HashMap<BlobKey, BlobState>,
    builder: Option<AnyBuilder>,
    builder_dir: PathBuf,
    scheme: AnyScheme,
    memory_budget: Option<usize>,
    new_docs: u32,
    c: Counters,
}

impl Resolver<'_> {
    fn add_new(&mut self, key: &BlobKey, content: &[u8]) -> Result<DocRef> {
        if self.builder.is_none() {
            fs::create_dir_all(&self.builder_dir)
                .with_context(|| format!("creating {}", self.builder_dir.display()))?;
            self.builder = Some(AnyBuilder::new(
                &self.builder_dir,
                &self.scheme,
                &self.rules,
                self.memory_budget,
            )?);
        }
        let b = self.builder.as_mut().context("no overlay builder")?;
        let d = b.add_doc(key, content)?;
        self.new_docs += 1;
        self.c.new_docs += 1;
        self.c.new_content_bytes += content.len() as u64;
        Ok(DocRef::Overlay(d))
    }

    /// The doc of an entry, or `None` if the skip rules exclude this
    /// occurrence. The verdict is per occurrence (its path's cap); what is
    /// cached per blob is its size and content verdict only, so a blob
    /// indexed at one path is never handed to an occurrence its own rules
    /// exclude (docs/design/content-rules.md §6.1).
    fn resolve(
        &mut self,
        mode: EntryMode,
        path: &[u8],
        key: &BlobKey,
        reader: &mut BlobReader,
    ) -> Result<Option<DocRef>> {
        Ok(self.classify(mode, path, key, reader)?.1)
    }

    /// [`Resolver::resolve`], with the reason the occurrence is left out
    /// (`None` with a doc when it is indexed).
    fn classify(
        &mut self,
        mode: EntryMode,
        path: &[u8],
        key: &BlobKey,
        reader: &mut BlobReader,
    ) -> Result<(Option<SkipReason>, Option<DocRef>)> {
        let cap = match self.rules.path_cap(mode, path) {
            Err(v) => {
                ensure!(!v.is_indexed(), "path-classified as indexed");
                return Ok((v.reason(), None));
            }
            Ok(cap) => cap,
        };
        if let Some(st) = self.cache.get(key) {
            if st.size > cap {
                return Ok((Some(SkipReason::TooLarge), None));
            }
            if let Some(r) = st.content {
                return Ok((Some(r), None));
            }
            if let Some(d) = st.doc {
                return Ok((None, Some(d)));
            }
            // Content-indexable and within this path's cap, but no
            // occurrence so far was: index it now.
        }
        let key_str = key.to_string();
        // A base doc was indexed under the same rules (an update never
        // mixes rules), so its content verdict is `Index`; its size is in
        // the doc table.
        if let Some(d) = self.base_blob.get(key_str.as_str()).copied() {
            let size = self.base_index.content_len(d)?;
            let doc = Some(DocRef::Base(d));
            self.cache.insert(
                key.clone(),
                BlobState {
                    size,
                    content: None,
                    doc,
                },
            );
            return Ok(if size > cap {
                (Some(SkipReason::TooLarge), None)
            } else {
                (None, doc)
            });
        }
        // A blob of the previous overlay is copied from it, its sum checked.
        // Not from an overlay without per-document sums (format 5 or 6):
        // its bytes cannot be checked, and a copy would give them a fresh
        // sum. Not from a doc that fails its sum: that is disk corruption,
        // logged and counted, and the blob is read from the mirror instead,
        // so a corrupt overlay never stops publishing.
        let copied = match (self.prev_blob.get(key_str.as_str()), self.prev_index) {
            (Some(&d), Some(prev)) if prev.has_doc_sums() => match prev.content(d) {
                Ok(c) => Some(c.to_vec()),
                Err(e) if e.downcast_ref::<ContentCorrupt>().is_some() => {
                    self.c.corrupt_docs_reread += 1;
                    eprintln!(
                        "lanternfish update: {e}; reading the blob from the mirror instead \
                         (the corrupt overlay is replaced by this update)"
                    );
                    None
                }
                Err(e) => return Err(e),
            },
            _ => None,
        };
        let (content, from_prev) = match copied {
            Some(c) => (Some(c), true),
            None => {
                self.c.blobs_read += 1;
                // No path indexes content over the rules' largest cap: such
                // a blob is drained, never held (it is untrusted input).
                match reader
                    .read_key_bounded(key, self.rules.max_effective_cap())?
                    .with_context(|| format!("missing blob {key}"))?
                {
                    Bounded::Content(c) => (Some(c), false),
                    Bounded::TooLarge(size) => {
                        self.cache.insert(
                            key.clone(),
                            BlobState {
                                size,
                                content: None,
                                doc: None,
                            },
                        );
                        return Ok((Some(SkipReason::TooLarge), None));
                    }
                }
            }
        };
        let content = content.context("no content")?;
        let size = content.len() as u64;
        let content_reason = self.rules.content_verdict(size, &content).reason();
        let doc = if content_reason.is_none() && size <= cap {
            if from_prev {
                self.c.copied_docs += 1;
            }
            Some(self.add_new(key, &content)?)
        } else {
            None
        };
        self.cache.insert(
            key.clone(),
            BlobState {
                size,
                content: content_reason,
                doc,
            },
        );
        Ok(if size > cap {
            (Some(SkipReason::TooLarge), None)
        } else if let Some(r) = content_reason {
            (Some(r), None)
        } else {
            (None, doc)
        })
    }

    /// Why an entry is left out (`Ok(Some(None))`: it is indexed), without
    /// indexing anything; `Ok(None)` when its blob cannot be read. Used for
    /// the **old side** of a changed or removed entry of a base ref, and
    /// for a ref recounted from a full listing. Exact per
    /// occurrence under content globs: the path decides steps 1 to 6, the
    /// blob (cached) steps 7 and 8 (R114 stage B, design §4.1).
    fn entry_reason(
        &mut self,
        mode: EntryMode,
        path: &[u8],
        key: &BlobKey,
        reader: &mut BlobReader,
    ) -> Result<Option<Option<SkipReason>>> {
        let cap = match self.rules.path_cap(mode, path) {
            Err(v) => return Ok(Some(v.reason())),
            Ok(cap) => cap,
        };
        let st = match self.cache.get(key) {
            Some(st) => *st,
            None => {
                let key_str = key.to_string();
                let st = if let Some(d) = self.base_blob.get(key_str.as_str()).copied() {
                    BlobState {
                        size: self.base_index.content_len(d)?,
                        content: None,
                        doc: Some(DocRef::Base(d)),
                    }
                } else {
                    self.c.old_side_reads += 1;
                    match reader.read_key_bounded(key, self.rules.max_effective_cap())? {
                        None => return Ok(None),
                        Some(Bounded::TooLarge(size)) => BlobState {
                            size,
                            content: None,
                            doc: None,
                        },
                        Some(Bounded::Content(c)) => BlobState {
                            size: c.len() as u64,
                            content: self.rules.content_verdict(c.len() as u64, &c).reason(),
                            doc: None,
                        },
                    }
                };
                self.cache.insert(key.clone(), st);
                st
            }
        };
        Ok(Some(if st.size > cap {
            Some(SkipReason::TooLarge)
        } else {
            st.content
        }))
    }
}

/// Update the snapshot in `dir` to `manifest`. `None` when `dir` has no
/// `CURRENT` (an index from before snapshots): the caller rebuilds.
/// Without nav: [`update_with_nav`] with `None`.
pub fn update(
    dir: &Path,
    manifest: &Manifest,
    rules: &SkipRules,
    memory_budget: Option<usize>,
) -> Result<Option<IndexStats>> {
    update_with_nav(dir, manifest, rules, memory_budget, None)
}

/// [`update`], building the overlay's nav file with `nav` when the current
/// generation is nav-available under `nav`'s scheme (docs/design/nav.md
/// §6.5; otherwise no nav work is done). An infrastructure failure of the
/// parse pool is then an error and nothing is published (§5, O20).
pub fn update_with_nav(
    dir: &Path,
    manifest: &Manifest,
    rules: &SkipRules,
    memory_budget: Option<usize>,
    nav: Option<&NavBuild>,
) -> Result<Option<IndexStats>> {
    update_within(dir, manifest, rules, &BuildOpts::budget(memory_budget), nav)
}

/// [`update_with_nav`] with bounds of the caller's. A repository over them
/// is [`lanternfish_core::Error::GitLimit`]; changes that do not fit an
/// overlay are [`crate::limits::OverlayFull`], which names a repository that changed.
/// Nothing is published then.
pub fn update_within(
    dir: &Path,
    manifest: &Manifest,
    rules: &SkipRules,
    opts: &BuildOpts,
    nav: Option<&NavBuild>,
) -> Result<Option<IndexStats>> {
    let updated = update_with_scip(dir, manifest, rules, opts, nav, None)?;
    Ok(updated.map(|(stats, _)| stats))
}

/// [`update_within`], publishing the precise data of `scip` with the new
/// generation ([`crate::scip::publish`]). Without a request the generation has
/// none, and nothing that is staged is touched. No error comes of it: what
/// went wrong is in [`Published`].
pub fn update_with_scip(
    dir: &Path,
    manifest: &Manifest,
    rules: &SkipRules,
    opts: &BuildOpts,
    nav: Option<&NavBuild>,
    scip: Option<Request<'_>>,
) -> Result<Option<(IndexStats, Published)>> {
    manifest.validate()?;
    let started = Instant::now();
    if read_record(dir)?.is_none() {
        return Ok(None);
    }
    let _writer = writer_lock(dir, "lanternfish update")?;
    // Re-read under the writer lock: no other writer publishes now.
    let cur = read_record(dir)?.context("CURRENT disappeared")?;
    // The writer's own snapshot is never pinned (its pin would block its
    // own GC); the writer lock excludes every other GC.
    let snap = Snapshot::open(dir, None).context("opening the current snapshot")?;
    // An overlay never mixes rules with its base: one snapshot, one set of
    // verdicts (docs/design/content-rules.md §4). Other rules need a full
    // rebuild (`compact`).
    {
        let base = snap.base().content_rules();
        if base != rules {
            return Err(anyhow::Error::new(RulesChanged)).context(format!(
                "the base was built under {:?}, this update asks for {:?}",
                base.spec(),
                rules.spec()
            ));
        }
    }
    // Overlay nav iff the current generation is nav-available (§6.5): nav
    // never turns on, or changes scheme, at an update publish.
    // An I/O error reading the current nav state fails the update (LOW
    // finding 6): read as "unavailable", it would publish a nav-less
    // overlay and flip nav state at this publish, which may be
    // private-only.
    let nav_view = nav
        .map(|nb| NavView::open(snap.as_generation(), nb.scheme()))
        .transpose()
        .context("nav: reading the current generation's nav files; nothing was published")?;
    let nav_on = match (nav, &nav_view) {
        (Some(nb), Some(v)) if v.available() => Some(nb),
        _ => None,
    };
    // The eager start (LOW finding 5, §18.5): on a nav generation the pool
    // starts before anything else, whether or not this update will need a
    // parse. Whether it does (a new parseable add, an overlay at all)
    // depends on hidden refs; a pool that cannot start must stall every
    // update alike (O20(a)), never only those with hidden parse work.
    if let Some(nb) = nav_on
        && let Err(e) = nav::probe(nb)
    {
        return Err(anyhow::Error::new(e)).context(
            "nav: the parse pool could not start for an update of a nav-available generation; \
             nothing was published (set nav off to publish without it)",
        );
    }
    let removed = clean_before_build(dir, &cur, PublishMode::Acquire)?;
    let mut scip = Run::begin(dir, scip, PublishMode::Acquire);
    test_fault("update_clean_done");
    let fp = crate::manifest_fingerprint(manifest);
    let generation = crate::snapshot::next_generation(dir, Some(&cur))?;
    let ov_rel = format!("{SEGMENTS_DIR}/ov-{generation:08}");
    let ov_dir = dir.join(&ov_rel);
    ensure!(
        !ov_dir.exists(),
        "{} exists after cleanup",
        ov_dir.display()
    );
    let _unpublished = Unpublished {
        dir,
        before: cur.generation,
        made: [
            ov_dir.clone(),
            dir.join(crate::snapshot::manifest_copy_rel(generation)),
        ],
    };

    let base = snap.base();
    let meta = base.meta();
    let base_ref: HashMap<(&str, &str), u32> = meta
        .refs
        .iter()
        .enumerate()
        .map(|(i, r)| {
            (
                (meta.repos[r.repo as usize].as_str(), r.name.as_str()),
                i as u32,
            )
        })
        .collect();
    let base_root: Vec<&str> = cur
        .base
        .repos
        .iter()
        .flat_map(|r| r.refs.iter().map(|f| f.root_tree.as_str()))
        .collect();
    let base_repo: HashMap<&str, &crate::snapshot::BaseRepo> = cur
        .base
        .repos
        .iter()
        .map(|r| (r.repo_id.as_str(), r))
        .collect();
    let prev = snap.overlay_data();
    let prev_index = snap.overlay_index();
    let prev_ref: HashMap<(&str, &str), &OverlayRef> = prev
        .map(|p| {
            p.refs
                .iter()
                .map(|r| ((r.repo.as_str(), r.name.as_str()), r))
                .collect()
        })
        .unwrap_or_default();
    let mut res = Resolver {
        rules: rules.clone(),
        base_index: base,
        base_blob: meta
            .blobs
            .iter()
            .enumerate()
            .map(|(i, b)| (b.as_str(), i as u32))
            .collect(),
        prev_blob: prev_index
            .map(|ix| {
                ix.meta()
                    .blobs
                    .iter()
                    .enumerate()
                    .map(|(i, b)| (b.as_str(), i as u32))
                    .collect()
            })
            .unwrap_or_default(),
        prev_index,
        cache: HashMap::new(),
        builder: None,
        builder_dir: ov_dir.clone(),
        scheme: base.scheme().clone(),
        memory_budget: opts.memory_budget,
        new_docs: 0,
        c: Counters::default(),
    };

    // Per-ref skip counts (R114 stage B): all or nothing per generation,
    // decided by the base alone, so whether a visible ref shows numbers
    // never depends on another ref.
    let counting = meta.refs.iter().all(|r| r.skipped.is_some());
    let base_counts = |b: u32| -> Option<SkipCounts> {
        if counting {
            meta.refs[b as usize].skipped.clone()
        } else {
            None
        }
    };
    let mut refs = Vec::with_capacity(manifest.ref_count());
    let mut used = OverlayUse::new(opts.limits);
    for repo in &manifest.repos {
        used.begin_repo(&repo.repo_id);
        // Whether this repository, changed, was found within its bounds.
        let mut checked = false;
        let brepo = base_repo
            .get(repo.repo_id.as_str())
            .filter(|b| b.hash_algo == repo.hash_algo);
        let mut git: Option<(GitRepo, BlobReader)> = None;
        for rf in &repo.refs {
            let same = brepo.and_then(|_| base_ref.get(&(repo.repo_id.as_str(), rf.name.as_str())));
            if let Some(&b) = same
                && base_root[b as usize] == rf.root_tree
            {
                res.c.refs_unchanged += 1;
                refs.push(OverlayRef {
                    repo: repo.repo_id.clone(),
                    name: rf.name.clone(),
                    root_tree: rf.root_tree.clone(),
                    source: RefSource::Base { base_ref: b },
                    skipped: base_counts(b),
                });
                continue;
            }
            if git.is_none() {
                let g = GitRepo::open(&repo.mirror_path)?;
                ensure!(
                    g.hash_algo() == repo.hash_algo,
                    "{}: manifest says {}, mirror is {}",
                    repo.repo_id,
                    repo.hash_algo,
                    g.hash_algo()
                );
                let reader = g.blob_reader()?;
                git = Some((g, reader));
            }
            let (g, reader) = git.as_mut().context("git not open")?;
            res.c.refs_derived += 1;
            // Unchanged since the previous overlay: reuse its entry.
            // (A previous overlay without counts over a base with them, as
            // an older binary writes, is not reused: its refs would lack
            // counts the generation has.)
            let served = prev_ref
                .get(&(repo.repo_id.as_str(), rf.name.as_str()))
                .filter(|p| p.root_tree == rf.root_tree);
            if let Some(p) = served
                && (!counting || p.skipped.is_some())
                && let RefSource::Derived {
                    base_ref: pb,
                    tombstones,
                    adds,
                } = &p.source
            {
                res.c.refs_reused += 1;
                let path_bytes = adds.iter().map(|a| a.path.len() as u64).sum();
                used.take((adds.len() + tombstones.len()) as u64, path_bytes, false)?;
                let prev_meta = prev_index.map(Index::meta);
                let mut out = Vec::with_capacity(adds.len());
                for a in adds {
                    let doc = match a.doc {
                        DocRef::Base(d) => DocRef::Base(d),
                        DocRef::Overlay(d) => {
                            let key: BlobKey = prev_meta
                                .context("previous overlay doc without an index")?
                                .blobs[d as usize]
                                .parse()?;
                            // Indexed before, so indexed now: resolve as a
                            // regular file (the mode and path passed already).
                            res.resolve(EntryMode::Regular, a.path.as_bytes(), &key, reader)?
                                .context("a previously indexed blob is no longer indexed")?
                        }
                    };
                    if matches!(doc, DocRef::Base(_)) {
                        res.c.adds_base_docs += 1;
                    }
                    out.push(Add {
                        path: a.path.clone(),
                        doc,
                    });
                }
                res.c.tombstones += tombstones.len() as u64;
                res.c.adds += out.len() as u64;
                refs.push(OverlayRef {
                    repo: repo.repo_id.clone(),
                    name: rf.name.clone(),
                    root_tree: rf.root_tree.clone(),
                    source: RefSource::Derived {
                        base_ref: *pb,
                        tombstones: tombstones.clone(),
                        adds: out,
                    },
                    skipped: if counting { p.skipped.clone() } else { None },
                });
                continue;
            }
            if !checked {
                check_repo(g, repo, &opts.limits)?;
                checked = true;
            }
            let pick = brepo.and_then(|b| {
                same.copied().or_else(|| {
                    base_ref
                        .get(&(repo.repo_id.as_str(), b.default_branch.as_str()))
                        .copied()
                })
            });
            // What is served already is no change, however it is derived.
            let changed = served.is_none();
            let diff_bytes = if changed {
                used.diff_bytes()
            } else {
                DIFF_BYTES
            };
            let diff = match pick {
                Some(b) => {
                    match diff_trees(g, base_root[b as usize], &rf.root_tree, diff_bytes) {
                        Ok(c) => Some((Some(b), c)),
                        Err(e) if changed && over_output(&e) => {
                            return Err(used.this_repo().into());
                        }
                        // The base tree is gone from the mirror (e.g. pruned
                        // after a force push): list the ref in full instead.
                        Err(_) => {
                            res.c.diff_fallbacks += 1;
                            None
                        }
                    }
                }
                None => None,
            };
            let (from, changes) = match diff {
                Some(d) => d,
                None => {
                    res.c.refs_listed_in_full += 1;
                    let most = if changed { used.room() } else { u64::MAX };
                    let Some(c) = list_all(g, &rf.root_tree, most)? else {
                        return Err(used.over_room().into());
                    };
                    (None, c)
                }
            };
            res.c.diff_entries += changes.len() as u64;
            // Counts: the diff base's, minus the old sides, plus the new
            // sides. `None` while not counting, or after an old side that
            // cannot be read (then recounted from a full listing below).
            let mut counts: Option<SkipCounts> = if counting {
                Some(match from {
                    Some(b) => base_counts(b).context("base ref without counts")?,
                    None => SkipCounts::new(),
                })
            } else {
                None
            };
            // Before the content of anything new is read. An entry with an
            // old and a new side can take two.
            let sides = changes
                .iter()
                .map(|c| u64::from(c.old) + u64::from(c.new.is_some()));
            let path_bytes = changes.iter().map(|c| c.path.len() as u64).sum();
            used.take(sides.sum(), path_bytes, changed)?;
            let mut tombstones = Vec::new();
            let mut adds = Vec::new();
            for ch in changes {
                if let Some(c) = counts.as_mut()
                    && from.is_some()
                    && let Some((mode, oid)) = &ch.old_side
                {
                    let key = BlobKey::new(repo.hash_algo, oid)?;
                    match res.entry_reason(*mode, &ch.path, &key, reader)? {
                        Some(Some(r)) => {
                            let name = r.wire_name();
                            match c.get(name).copied() {
                                Some(1) => {
                                    c.remove(name);
                                }
                                Some(n) if n > 1 => {
                                    c.insert(name.to_owned(), n - 1);
                                }
                                // A count the diff base never had: not
                                // exact, so recount from a full listing.
                                _ => counts = None,
                            }
                        }
                        Some(None) => {}
                        None => counts = None,
                    }
                    if counts.is_none() {
                        res.c.count_fallbacks += 1;
                    }
                }
                if ch.old
                    && from.is_some()
                    && let Ok(p) = std::str::from_utf8(&ch.path)
                    && let Ok(i) = meta.paths.binary_search_by(|x| x.as_str().cmp(p))
                {
                    tombstones.push(i as u32);
                }
                if let Some((mode, oid)) = ch.new {
                    let key = BlobKey::new(repo.hash_algo, &oid)?;
                    let (reason, doc) = res.classify(mode, &ch.path, &key, reader)?;
                    if let (Some(c), Some(r)) = (counts.as_mut(), reason) {
                        *c.entry(r.wire_name().to_owned()).or_default() += 1;
                    }
                    if let Some(doc) = doc {
                        if matches!(doc, DocRef::Base(_)) {
                            res.c.adds_base_docs += 1;
                        }
                        adds.push(Add {
                            path: String::from_utf8(ch.path)
                                .context("indexed entry with a non-UTF-8 path")?,
                            doc,
                        });
                    }
                }
            }
            tombstones.sort_unstable();
            tombstones.dedup();
            res.c.tombstones += tombstones.len() as u64;
            res.c.adds += adds.len() as u64;
            if counting && counts.is_none() {
                // An old side could not be read: count this ref from its
                // own full listing (it depends on nothing else).
                let mut c = SkipCounts::new();
                let all = list_all(g, &rf.root_tree, u64::MAX)?;
                for ch in all.into_iter().flatten() {
                    if let Some((mode, oid)) = ch.new {
                        let key = BlobKey::new(repo.hash_algo, &oid)?;
                        let reason = res
                            .entry_reason(mode, &ch.path, &key, reader)?
                            .with_context(|| format!("missing blob {key}"))?;
                        if let Some(r) = reason {
                            *c.entry(r.wire_name().to_owned()).or_default() += 1;
                        }
                    }
                }
                counts = Some(c);
            }
            refs.push(OverlayRef {
                repo: repo.repo_id.clone(),
                name: rf.name.clone(),
                root_tree: rf.root_tree.clone(),
                source: RefSource::Derived {
                    base_ref: from,
                    tombstones,
                    adds,
                },
                skipped: counts,
            });
        }
    }
    let live_base: usize = refs
        .iter()
        .filter(|r| matches!(r.source, RefSource::Base { .. }))
        .count();
    // Base refs no live ref reads at all (ref-level tombstones).
    let mut read = vec![false; meta.refs.len()];
    for r in &refs {
        match r.source {
            RefSource::Base { base_ref }
            | RefSource::Derived {
                base_ref: Some(base_ref),
                ..
            } => read[base_ref as usize] = true,
            RefSource::Derived { base_ref: None, .. } => {}
        }
    }
    let deleted_base_refs = read.iter().filter(|r| !**r).count();
    // Any difference from the base, even only in order or tier (both are
    // in the fingerprint), needs an overlay naming the live refs.
    // So does a base whose SCIP table is not the one of this generation: a
    // withdrawn index must not come back with it.
    let base_dir = dir.join(&cur.base.dir);
    let needs_overlay = live_base < meta.refs.len()
        || live_base < refs.len()
        || fp != cur.base.manifest_fingerprint
        || !scip.is_served_by(&Segment::base(&base_dir));

    test_fault("update_before_overlay");
    let mut bytes_written = 0u64;
    let mut nav_report = match (nav, nav_on) {
        (None, _) => None,
        (Some(_), None) => Some(nav::not_written(
            "the current generation is not nav-available; turning nav on takes a compaction \
             or a rebuild",
            None,
        )),
        // Replaced below when an overlay is written.
        (Some(_), Some(_)) => Some(nav::not_written("no overlay: the base's file serves", None)),
    };
    let overlay = if needs_overlay {
        let docs = res.new_docs;
        if let Some(b) = res.builder.take() {
            let out = b.finish(&fp, &manifest.tier)?;
            bytes_written += out.index_bytes + out.content_bytes;
            fsync_index_dir(&ov_dir)?;
        } else {
            fs::create_dir_all(&ov_dir)
                .with_context(|| format!("creating {}", ov_dir.display()))?;
        }
        test_fault("update_overlay_dir");
        let data = OverlayData {
            manifest_fingerprint: fp.clone(),
            base_fingerprint: cur.base.manifest_fingerprint.clone(),
            refs,
        };
        let bytes = serde_json::to_vec(&data).context("encoding overlay")?;
        // Parse before `overlay.json` exists, so a pool failure leaves only
        // an unpublished, incomplete segment (deleted by the next update).
        let nav_prepared = match (nav_on, &nav_view) {
            (Some(nb), Some(view)) => {
                let ov_ix = if docs > 0 {
                    Some(
                        Index::open(&ov_dir, Some(&fp))
                            .context("opening the new overlay for nav")?,
                    )
                } else {
                    None
                };
                let base_file =
                    nav::view_base_file(view).context("nav-available base without a file")?;
                let needs = nav::overlay_needs(&data, base, base_file, ov_ix.as_ref())?;
                let reuse = nav::reuse_of(view, true);
                match nav::prepare(nb, &needs, &reuse)? {
                    Ok(p) => Some((nb, p)),
                    Err(e) => {
                        return Err(anyhow::Error::new(e)).context(
                            "nav: the parse pool failed during an update of a nav-available \
                             generation; nothing was published (set nav off to publish without it)",
                        );
                    }
                }
            }
            _ => None,
        };
        write_synced(&ov_dir.join(OVERLAY_FILE), &bytes)?;
        test_fault("overlay_json_written");
        if let Some((nb, p)) = &nav_prepared {
            let binding = nav::overlay_binding(&nav::base_binding(&base_dir)?, &ov_dir, docs > 0)?;
            let report = nav::write(p, &ov_dir, &nb.scheme(), &binding)?;
            bytes_written += report["file_bytes"].as_u64().unwrap_or(0);
            nav_report = Some(report);
        }
        scip.put(&Segment::overlay(&ov_dir, &base_dir, docs > 0), Some(&cur));
        fsync(&ov_dir)?;
        fsync(&dir.join(SEGMENTS_DIR))?;
        bytes_written += bytes.len() as u64;
        Some(OverlayRecord {
            dir: ov_rel,
            docs,
            data_len: bytes.len() as u64,
            data_blake3: blake3::hash(&bytes).to_hex().to_string(),
        })
    } else {
        // Back to exactly the base's refs. Overlay docs can only be
        // needed by derived refs, so there are none to keep.
        drop(res.builder.take());
        remove_path(&ov_dir)?;
        None
    };
    test_fault("update_before_manifest_copy");
    let mcopy = write_manifest_copy(dir, generation, manifest)?;
    bytes_written += mcopy.len;
    let rec = SnapshotRecord {
        format: SNAPSHOT_FORMAT.to_owned(),
        generation,
        manifest_fingerprint: fp,
        tier: manifest.tier.clone(),
        base: cur.base.clone(),
        overlay,
        manifest: Some(mcopy),
    };
    // The old overlay's files may still be mapped by `snap`: unlinking
    // keeps the mappings valid on Unix. Pinned readers' segments stay.
    let ((written, gc), published) =
        publish_with_scip(dir, Some(cur.generation), &rec, PublishMode::Acquire, scip)?;
    bytes_written += written;

    let c = &res.c;
    let mut extra = std::collections::BTreeMap::new();
    for (k, v) in [
        ("generation", generation),
        ("refs_unchanged", c.refs_unchanged),
        ("refs_derived", c.refs_derived),
        ("refs_reused", c.refs_reused),
        ("refs_listed_in_full", c.refs_listed_in_full),
        ("base_refs_deleted", deleted_base_refs as u64),
        ("diff_fallbacks", c.diff_fallbacks),
        ("diff_entries", c.diff_entries),
        ("tombstones", c.tombstones),
        ("adds", c.adds),
        ("adds_base_docs", c.adds_base_docs),
        ("blobs_read", c.blobs_read),
        ("overlay_docs", c.new_docs),
        ("overlay_content_bytes", c.new_content_bytes),
        ("overlay_docs_copied", c.copied_docs),
        ("corrupt_docs_reread", c.corrupt_docs_reread),
        ("skip_count_old_side_reads", c.old_side_reads),
        ("skip_count_fallbacks", c.count_fallbacks),
        ("bytes_written", bytes_written),
        ("garbage_removed_before", removed.removed),
        ("garbage_removed_after", gc.removed),
        ("segments_pinned", gc.pinned),
    ] {
        extra.insert(k.to_owned(), serde_json::json!(v));
    }
    extra.insert("incremental".into(), serde_json::json!(true));
    if let Some(r) = nav_report {
        extra.insert("nav".into(), r);
    }
    let stats = IndexStats {
        elapsed: started.elapsed(),
        repos: manifest.repos.len() as u64,
        refs: manifest.ref_count() as u64,
        unique_blobs: c.new_docs,
        content_bytes: c.new_content_bytes,
        index_bytes: bytes_written,
        extra,
        ..Default::default()
    };
    Ok(Some((stats, published)))
}

/// Compact the snapshot in `dir` (which must answer for `manifest`): a full
/// rebuild of `manifest` into a new base segment, published atomically,
/// with the old base and overlay deleted afterwards. Without nav:
/// [`compact_with_nav`] with `None`.
pub fn compact(
    dir: &Path,
    manifest: &Manifest,
    rules: &SkipRules,
    memory_budget: Option<usize>,
) -> Result<IndexStats> {
    compact_with_nav(dir, manifest, rules, memory_budget, None)
}

/// [`compact`], building the new base's nav file with `nav`. Records of
/// the current generation's bound files under the same scheme are reused
/// by `(blob, grammar)`; the rest are parsed (§6.4). An infrastructure
/// failure is an error, publishing nothing, when the current generation is
/// nav-available; otherwise the new base is published without nav (the
/// re-enable path changes nothing on failure, §5, O20).
pub fn compact_with_nav(
    dir: &Path,
    manifest: &Manifest,
    rules: &SkipRules,
    memory_budget: Option<usize>,
    nav: Option<&NavBuild>,
) -> Result<IndexStats> {
    compact_within(dir, manifest, rules, &BuildOpts::budget(memory_budget), nav)
}

/// [`compact_with_nav`] with bounds of the caller's, as [`update_within`].
pub fn compact_within(
    dir: &Path,
    manifest: &Manifest,
    rules: &SkipRules,
    opts: &BuildOpts,
    nav: Option<&NavBuild>,
) -> Result<IndexStats> {
    compact_with_scip(dir, manifest, rules, opts, nav, None).map(|(stats, _)| stats)
}

/// [`compact_within`] with precise data, as [`update_with_scip`].
pub fn compact_with_scip(
    dir: &Path,
    manifest: &Manifest,
    rules: &SkipRules,
    opts: &BuildOpts,
    nav: Option<&NavBuild>,
    scip: Option<Request<'_>>,
) -> Result<(IndexStats, Published)> {
    let fp = crate::manifest_fingerprint(manifest);
    ensure!(
        read_record(dir)?.is_some(),
        "no snapshot to compact (CURRENT is missing)"
    );
    let _writer = writer_lock(dir, "lanternfish compact")?;
    let cur = read_record(dir)?.context("no snapshot to compact (CURRENT is missing)")?;
    ensure!(
        cur.manifest_fingerprint == fp,
        "the snapshot answers for another manifest; update it first"
    );
    let snap = Snapshot::open(dir, Some(&fp))?;
    let scheme = snap.base().scheme().clone();
    // Read the current nav files before anything is cleaned.
    // An I/O error fails the compaction (LOW finding 6): read as
    // "unavailable", a nav generation's compaction would turn non-strict.
    let nav_view = nav
        .map(|nb| NavView::open(snap.as_generation(), nb.scheme()))
        .transpose()
        .context("nav: reading the current generation's nav files; nothing was published")?;
    clean_before_build(dir, &cur, PublishMode::Acquire)?;
    let mut scip = Run::begin(dir, scip, PublishMode::Acquire);
    test_fault("compact_clean_done");
    let generation = crate::snapshot::next_generation(dir, Some(&cur))?;
    let rel = format!("{SEGMENTS_DIR}/base-{generation:08}");
    let seg = dir.join(&rel);
    fs::create_dir_all(&seg).with_context(|| format!("creating {}", seg.display()))?;
    let mut stats = crate::build_any(&scheme, rules, manifest, &seg, opts)?;
    if let (Some(nb), Some(view)) = (nav, &nav_view) {
        let reuse = nav::reuse_of(view, true);
        let report = nav::build_base(nb, &seg, &fp, &reuse, view.available())?;
        stats.extra.insert("nav".into(), report);
    }
    drop(nav_view);
    drop(snap);
    scip.put(&Segment::base(&seg), Some(&cur));
    fsync_index_dir(&seg)?;
    fsync(&dir.join(SEGMENTS_DIR))?;
    test_fault("compact_built");
    let rec = SnapshotRecord {
        format: SNAPSHOT_FORMAT.to_owned(),
        generation,
        manifest_fingerprint: fp,
        tier: manifest.tier.clone(),
        base: BaseRecord::from_manifest(&rel, manifest),
        overlay: None,
        manifest: Some(write_manifest_copy(dir, generation, manifest)?),
    };
    let ((_, gc), published) =
        publish_with_scip(dir, Some(cur.generation), &rec, PublishMode::Acquire, scip)?;
    stats
        .extra
        .insert("generation".into(), serde_json::json!(generation));
    stats.extra.insert(
        "garbage_removed_after".into(),
        serde_json::json!(gc.removed),
    );
    stats
        .extra
        .insert("segments_pinned".into(), serde_json::json!(gc.pinned));
    stats
        .extra
        .insert("compaction".into(), serde_json::json!(true));
    Ok((stats, published))
}

/// What a build writes beside the index files of a segment.
#[derive(Debug)]
pub(crate) struct Sidecars<'a> {
    pub(crate) nav: Option<&'a NavBuild>,
    pub(crate) scip: Option<Request<'a>>,
}

/// Rebuild `manifest` from scratch into a new base segment of the
/// snapshot in `dir` and publish it as a base with no overlay (design
/// `serving-incremental.md` §2.3): `index` over a directory that already
/// has `CURRENT`. Like [`compact_with_nav`], but for any manifest and with
/// `scheme` (the builder's, not the current base's). `CURRENT` names the
/// old generation until the publish, and pinned readers of the old
/// segments (the in-place base included) keep them until they let go.
/// The caller holds the writer lock; `mode` says who holds the publish
/// lock. With nav, a pool failure publishes the new base without nav, as
/// a first build does (§5, O20).
pub(crate) fn rebuild_into_segment(
    dir: &Path,
    manifest: &Manifest,
    scheme: &AnyScheme,
    rules: &SkipRules,
    opts: &BuildOpts,
    sidecars: Sidecars<'_>,
    mode: PublishMode,
) -> Result<(IndexStats, Published)> {
    let fp = crate::manifest_fingerprint(manifest);
    let cur = read_record(dir)?.context("no CURRENT to rebuild over")?;
    let removed = clean_before_build(dir, &cur, mode)?;
    let mut scip = Run::begin(dir, sidecars.scip, mode);
    test_fault("rebuild_clean_done");
    let generation = crate::snapshot::next_generation(dir, Some(&cur))?;
    let rel = format!("{SEGMENTS_DIR}/base-{generation:08}");
    let seg = dir.join(&rel);
    fs::create_dir_all(&seg).with_context(|| format!("creating {}", seg.display()))?;
    let mut stats = crate::build_any(scheme, rules, manifest, &seg, opts)?;
    if let Some(nb) = sidecars.nav {
        let report = nav::build_base(nb, &seg, &fp, &nav::Reuse::default(), false)?;
        stats.extra.insert("nav".into(), report);
    }
    scip.put(&Segment::base(&seg), Some(&cur));
    fsync_index_dir(&seg)?;
    fsync(&dir.join(SEGMENTS_DIR))?;
    test_fault("rebuild_built");
    let rec = SnapshotRecord {
        format: SNAPSHOT_FORMAT.to_owned(),
        generation,
        manifest_fingerprint: fp,
        tier: manifest.tier.clone(),
        base: BaseRecord::from_manifest(&rel, manifest),
        overlay: None,
        manifest: Some(write_manifest_copy(dir, generation, manifest)?),
    };
    let ((_, gc), published) = publish_with_scip(dir, Some(cur.generation), &rec, mode, scip)?;
    for (k, v) in [
        ("generation", serde_json::json!(generation)),
        ("garbage_removed_before", serde_json::json!(removed.removed)),
        ("garbage_removed_after", serde_json::json!(gc.removed)),
        ("segments_pinned", serde_json::json!(gc.pinned)),
        ("rebuilt_into_segment", serde_json::json!(true)),
    ] {
        stats.extra.insert(k.into(), v);
    }
    Ok((stats, published))
}

#[cfg(test)]
mod tests {
    use super::*;

    const Z40: &str = "0000000000000000000000000000000000000000";
    const A40: &str = "1111111111111111111111111111111111111111";
    const B40: &str = "2222222222222222222222222222222222222222";

    fn rec(om: &str, nm: &str, oo: &str, no: &str, st: &str, path: &[u8]) -> Vec<u8> {
        let mut v = format!(":{om} {nm} {oo} {no} {st}").into_bytes();
        v.push(0);
        v.extend_from_slice(path);
        v.push(0);
        v
    }

    /// The parser this module had before full records (kept here to show
    /// that the reduction to [`Change`] did not change behaviour).
    fn legacy_parse(out: &[u8]) -> Result<Vec<Change>> {
        let mut fields = out.split(|&b| b == 0);
        let mut changes = Vec::new();
        while let Some(head) = fields.next() {
            if head.is_empty() {
                ensure!(fields.next().is_none_or(<[u8]>::is_empty), "empty record");
                break;
            }
            let head = std::str::from_utf8(head)?;
            let rest = head.strip_prefix(':').context("record")?;
            let parts: Vec<&str> = rest.split(' ').collect();
            ensure!(parts.len() == 5, "record");
            let path = fields.next().context("path")?.to_vec();
            let new_mode = EntryMode::from_octal(parts[1]).context("mode")?;
            let (old, new) = match parts[4] {
                "A" => (false, true),
                "D" => (true, false),
                "M" | "T" => (true, true),
                s => bail!("status {s}"),
            };
            let old_mode = EntryMode::from_octal(parts[0]).context("mode")?;
            changes.push(Change {
                old,
                old_side: old.then(|| (old_mode, parts[2].to_owned())),
                new: new.then(|| (new_mode, parts[3].to_owned())),
                path,
            });
        }
        Ok(changes)
    }

    #[test]
    fn golden_records_for_every_status_and_both_hash_lengths() {
        for (z, a, b) in [
            (Z40.to_owned(), A40.to_owned(), B40.to_owned()),
            ("0".repeat(64), "a".repeat(64), "b".repeat(64)),
        ] {
            let mut out = Vec::new();
            out.extend(rec("000000", "100644", &z, &a, "A", b"new.txt"));
            out.extend(rec("100755", "000000", &a, &z, "D", b"gone.sh"));
            out.extend(rec("100644", "100755", &a, &b, "M", b"mode only"));
            out.extend(rec("100644", "100644", &a, &b, "M", b"dir/\xffraw"));
            out.extend(rec("100644", "120000", &a, &b, "T", b"link"));
            out.extend(rec("100644", "160000", &a, &b, "T", b"sub"));
            out.extend(rec("100664", "100644", &a, &b, "M", b"historic"));
            let got = parse_diff_tree_records(&out).unwrap();
            let side = |m: EntryMode, o: &str| {
                Some(DiffSide {
                    mode: m,
                    oid: o.to_owned(),
                })
            };
            let want = vec![
                DiffRecord {
                    status: DiffStatus::Added,
                    old: None,
                    new: side(EntryMode::Regular, &a),
                    path: b"new.txt".to_vec(),
                },
                DiffRecord {
                    status: DiffStatus::Deleted,
                    old: side(EntryMode::Executable, &a),
                    new: None,
                    path: b"gone.sh".to_vec(),
                },
                DiffRecord {
                    status: DiffStatus::Modified,
                    old: side(EntryMode::Regular, &a),
                    new: side(EntryMode::Executable, &b),
                    path: b"mode only".to_vec(),
                },
                DiffRecord {
                    status: DiffStatus::Modified,
                    old: side(EntryMode::Regular, &a),
                    new: side(EntryMode::Regular, &b),
                    path: b"dir/\xffraw".to_vec(),
                },
                DiffRecord {
                    status: DiffStatus::TypeChanged,
                    old: side(EntryMode::Regular, &a),
                    new: side(EntryMode::Symlink, &b),
                    path: b"link".to_vec(),
                },
                DiffRecord {
                    status: DiffStatus::TypeChanged,
                    old: side(EntryMode::Regular, &a),
                    new: side(EntryMode::Gitlink, &b),
                    path: b"sub".to_vec(),
                },
                DiffRecord {
                    status: DiffStatus::Modified,
                    old: side(EntryMode::Other(0o100664), &a),
                    new: side(EntryMode::Regular, &b),
                    path: b"historic".to_vec(),
                },
            ];
            assert_eq!(got, want);
            assert_eq!(parse_diff_tree(&out).unwrap(), legacy_parse(&out).unwrap());
        }
        assert!(parse_diff_tree_records(b"").unwrap().is_empty());
    }

    #[test]
    fn malformed_records_are_refused() {
        let ok = rec("100644", "100644", A40, B40, "M", b"p");
        let mut bad: Vec<(&str, Vec<u8>)> = vec![
            ("truncated header", ok[..20].to_vec()),
            ("no path", ok[..ok.len() - 2].to_vec()),
            ("path not terminated", ok[..ok.len() - 1].to_vec()),
            ("empty path", rec("100644", "100644", A40, B40, "M", b"")),
            ("bad mode", rec("10064x", "100644", A40, B40, "M", b"p")),
            ("short mode", rec("10644", "100644", A40, B40, "M", b"p")),
            (
                "short oid",
                rec("100644", "100644", &A40[1..], B40, "M", b"p"),
            ),
            (
                "upper hex",
                rec("100644", "100644", &A40.replace('1', "A"), B40, "M", b"p"),
            ),
            (
                "mixed lengths",
                rec("100644", "100644", A40, &"b".repeat(64), "M", b"p"),
            ),
            (
                "A with an old side",
                rec("100644", "100644", A40, B40, "A", b"p"),
            ),
            (
                "D with a new side",
                rec("100644", "100644", A40, B40, "D", b"p"),
            ),
            (
                "M without old",
                rec("000000", "100644", Z40, B40, "M", b"p"),
            ),
            (
                "M across classes",
                rec("100644", "120000", A40, B40, "M", b"p"),
            ),
            (
                "T within a class",
                rec("100644", "100755", A40, B40, "T", b"p"),
            ),
            (
                "half-absent side",
                rec("000000", "100644", A40, B40, "A", b"p"),
            ),
            (
                "zero oid present",
                rec("100644", "100644", Z40, B40, "M", b"p"),
            ),
            ("rename", rec("100644", "100644", A40, B40, "R100", b"p")),
            ("copy", rec("100644", "100644", A40, B40, "C075", b"p")),
            ("unmerged", rec("100644", "100644", A40, B40, "U", b"p")),
            ("unknown", rec("100644", "100644", A40, B40, "X", b"p")),
            ("no colon", b"100644 100644 x y M\0p\0".to_vec()),
            (
                "four fields",
                format!(":100644 100644 {A40} M\0p\0").into_bytes(),
            ),
        ];
        // A good record followed by garbage still fails as a whole.
        let mut trailing = ok.clone();
        trailing.extend_from_slice(b"junk");
        bad.push(("trailing junk", trailing));
        for (what, out) in bad {
            assert!(
                parse_diff_tree_records(&out).is_err(),
                "{what}: accepted {:?}",
                String::from_utf8_lossy(&out)
            );
        }
        assert!(parse_diff_tree_records(&ok).is_ok());
    }

    /// The old and new parsers agree on real `git diff-tree` output between
    /// every pair of the fixture repos' refs.
    #[test]
    fn old_and_new_parsers_agree_on_fixture_diffs() {
        let t = tempfile::tempdir().unwrap();
        let m = lanternfish_core::fixtures::build(t.path()).unwrap();
        let mut diffs = 0;
        let mut statuses = std::collections::BTreeSet::new();
        for repo in &m.repos {
            let git = GitRepo::open(&repo.mirror_path).unwrap();
            for a in &repo.refs {
                for b in &repo.refs {
                    let mut cmd = git.command();
                    cmd.args([
                        "diff-tree",
                        "-r",
                        "-z",
                        "--raw",
                        "--no-renames",
                        "--no-abbrev",
                    ])
                    .args([&a.root_tree, &b.root_tree]);
                    let out = cmd.output().unwrap();
                    assert!(out.status.success());
                    let recs = parse_diff_tree_records(&out.stdout).unwrap();
                    statuses.extend(recs.iter().map(|r| format!("{:?}", r.status)));
                    assert_eq!(
                        parse_diff_tree(&out.stdout).unwrap(),
                        legacy_parse(&out.stdout).unwrap()
                    );
                    assert_eq!(
                        diff_tree_records(&git, &a.root_tree, &b.root_tree).unwrap(),
                        recs
                    );
                    diffs += usize::from(!recs.is_empty());
                }
            }
        }
        assert!(diffs > 0, "no fixture diff had changes");
        eprintln!("{diffs} non-empty fixture diffs, statuses {statuses:?}");
    }
}

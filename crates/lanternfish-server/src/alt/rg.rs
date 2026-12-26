//! The rg backend (design alt-backends §6): ripgrep over the checkouts
//! that `lanternfish-rg-checkouts` wrote ([`super::checkouts`]) answers
//! `search_code`.
//!
//! - **Startup** ([`RgBackend::open`]): the sidecar's format, skip-rules
//!   fingerprint and manifest fingerprint must equal this build's and the
//!   catalog's, and every materialized ref must carry the catalog's pinned
//!   commit and root tree; otherwise the backend refuses to start. Catalog
//!   refs without a checkout answer `ref_not_indexed`.
//! - **Runs**: one rg per (positive atom, scope ref) over the ref's tree,
//!   with a cleared environment, `LC_ALL=C` and the oracle's flags
//!   (`--no-config -uuu --text --encoding none --engine default`, …), so the
//!   regex engine is the Rust `regex` crate on
//!   [`Query::effective_regex`](lanternfish_core::Query::effective_regex),
//!   as in lanternfish. With a path predicate (`scope.path`, `file:`,
//!   `lang:`), positive atoms run only over the ref's searchable catalog
//!   files that pass the filters (file arguments in chunks; no rg at all
//!   when none passes), so filtered-out lines never count against the line
//!   cap or the deadline. Negated atoms run only over the files the positive
//!   atoms matched (`-l`, file arguments in chunks). The formula is
//!   evaluated per file in Rust; the lines of a group are the union of the
//!   positive atoms' lines; line text is re-read from the checkout file with
//!   [`lanternfish_core::split_lines`], exactly as the core cuts it.
//! - **Order and early stop**: refs run on a small pool in canonical
//!   `(repo, ref)` order. With a `k` and no `per_repo_limit`, once the fully
//!   searched prefix of refs holds more than `k` groups no later ref can
//!   enter the first `k`; the rest is not searched and `select` reports
//!   `k_limit` exactly as the native engine does.
//! - **Shortfalls**: the deadline, a cancellation token's deadline and the
//!   line cap ([`DEFAULT_MAX_LINES`]) are `budget` for every unfinished
//!   ref; checkout collisions and refused paths are `not_indexed`; rg errors that name a path
//!   are `backend_error` for that ref. An output path that is not a
//!   searchable file of the ref's catalog tree, or a line number past the
//!   file's end, is never a row: it is a `backend_error` (the path guard).
//!   Any other rg failure is `internal`, a pattern rg refuses is
//!   `invalid_query`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};

use crate::admission::Stop;
use crate::alt::checkouts::{CHECKOUTS_FORMAT, Sidecar, manifest_fingerprint, rg_version};
use crate::alt::{BackendPlan, Found, SearchBackend, Shortfall, ShortfallKind};
use crate::core::{Ctx, Group, RunOpts, Scope};
use crate::error::{ErrorCode, ToolError};
use crate::program::Program;
use crate::snapshot::IndexSnapshot;
use crate::trees::{ItemKind, ItemVerdict};
use crate::visibility::RefHandle;

/// Default cap on matched lines held per call **[T]**
/// (`LANTERNFISH_ALT_RG_MAX_LINES` overrides it). Past it the refs still
/// running are a `budget` shortfall.
pub const DEFAULT_MAX_LINES: u64 = 20_000_000;

/// Bytes of file arguments per rg run (negated atoms, and positive atoms
/// under a path predicate).
const ARG_CHUNK_BYTES: usize = 64 * 1024;

/// The flags of every run (contracts §3; the oracle's set without
/// `--threads`, which is chosen per call).
pub const FLAGS: &[&str] = &[
    "--no-config",
    "-uuu",
    "--no-ignore",
    "--text",
    "--encoding",
    "none",
    "--engine",
    "default",
    "--no-crlf",
    "--no-multiline",
    "--no-heading",
    "--with-filename",
    "--line-number",
    "--null",
    "--color",
    "never",
];

/// Absolute path of ripgrep (`$LANTERNFISH_RG` overrides it).
pub fn rg_binary() -> PathBuf {
    std::env::var_os("LANTERNFISH_RG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/opt/homebrew/bin/rg"))
}

fn max_lines() -> u64 {
    std::env::var("LANTERNFISH_ALT_RG_MAX_LINES")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(DEFAULT_MAX_LINES)
}

/// `(repo id, full ref name)`.
type RefKey = (String, String);

/// One ref to search: handle, repo id, checkout, and the file list under a
/// path predicate.
type Work<'a> = (RefHandle, String, &'a RefDir, Option<Vec<Vec<u8>>>);

/// One materialized ref.
#[derive(Debug, Clone)]
struct RefDir {
    root: PathBuf,
    bytes: u64,
    collisions: Vec<String>,
}

/// The rg backend. See the module docs.
#[derive(Debug)]
pub struct RgBackend {
    rg: PathBuf,
    version: String,
    refs: HashMap<RefKey, RefDir>,
    missing: BTreeSet<RefKey>,
    /// `(repo, ref, commit)` of every checkout the sidecar lists (the
    /// engine's own pins, for `/v1/identity`).
    served: Vec<(String, String, String)>,
    /// `checkouts_refs` for `/v1/identity`: `all`, `default` (exactly each
    /// catalog repo's default branch is served) or `partial` (anything
    /// else, e.g. a `--repos` subset). Computed from what is served, not
    /// from the builder's flags.
    refs_label: &'static str,
    procs: usize,
    max_lines: u64,
}

/// Why a run stopped early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Halt {
    /// Deadline or line cap: `budget`.
    Budget,
    /// The client went away.
    Cancelled,
    /// Not needed any more (early stop): no shortfall.
    Unneeded,
}

/// How one ref's runs ended.
#[derive(Debug)]
enum RefRaw {
    /// Per atom, the matched files (positive atoms: with their lines;
    /// negated atoms: with no lines). `path_errors`: rg reported errors
    /// naming paths.
    Done {
        atoms: Vec<BTreeMap<Vec<u8>, BTreeSet<u64>>>,
        path_errors: bool,
    },
    Halted(Halt),
    Invalid,
    Internal(String),
}

/// One rg process's result.
enum RunEnd {
    Done {
        hits: BTreeMap<Vec<u8>, BTreeSet<u64>>,
        path_errors: bool,
    },
    Halted(Halt),
    Invalid,
    Internal(String),
}

impl RgBackend {
    /// Open the checkouts at `dir` against the catalog `snap` (see the
    /// module docs for the checks).
    pub fn open(dir: &Path, snap: &dyn IndexSnapshot) -> anyhow::Result<Self> {
        Self::open_with(dir, snap, rg_binary())
    }

    /// [`RgBackend::open`] with an explicit rg binary (tests).
    pub fn open_with(dir: &Path, snap: &dyn IndexSnapshot, rg: PathBuf) -> anyhow::Result<Self> {
        super::refuse_content_globs(snap.content_rules())?;
        let sc = Sidecar::load(dir)?;
        ensure!(
            sc.format == CHECKOUTS_FORMAT,
            "checkouts format {} (this build reads {CHECKOUTS_FORMAT}); rebuild them",
            sc.format
        );
        ensure!(
            sc.skip_rules == snap.content_rules().fingerprint(),
            "the checkouts were written under other skip rules than the snapshot's; rebuild them"
        );
        let mut pins: BTreeMap<RefKey, (&str, &str)> = BTreeMap::new();
        for r in snap.refs() {
            let repo = &snap.repos()[r.repo as usize].id;
            pins.insert(
                (repo.clone(), r.name.clone()),
                (r.commit.as_str(), r.root_tree.as_str()),
            );
        }
        let fp = manifest_fingerprint(
            pins.iter()
                .map(|((a, b), (c, d))| (a.as_str(), b.as_str(), *c, *d)),
        );
        ensure!(
            sc.manifest_fingerprint == fp,
            "the checkouts were built from another manifest than the index's; rebuild them"
        );
        let mut refs = HashMap::new();
        let mut drift = Vec::new();
        let mut served = Vec::new();
        for r in &sc.refs {
            let key = (r.repo.clone(), r.ref_name.clone());
            match pins.get(&key) {
                Some((c, t)) if *c == r.commit && *t == r.root_tree => {}
                Some((c, _)) => {
                    drift.push(format!(
                        "{}@{}: catalog {c}, checkout {}",
                        r.repo, r.ref_name, r.commit
                    ));
                    continue;
                }
                None => {
                    drift.push(format!("{}@{}: not in the catalog", r.repo, r.ref_name));
                    continue;
                }
            }
            let name = r
                .dir
                .strip_prefix("r/")
                .filter(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                .with_context(|| format!("bad checkout dir {:?}", r.dir))?;
            let root = dir.join("r").join(name);
            let md =
                std::fs::symlink_metadata(&root).with_context(|| format!("{}", root.display()))?;
            ensure!(md.is_dir(), "{} is not a directory", root.display());
            served.push((r.repo.clone(), r.ref_name.clone(), r.commit.clone()));
            refs.insert(
                key,
                RefDir {
                    root,
                    bytes: r.bytes,
                    collisions: r.collisions.iter().chain(&r.refused).cloned().collect(),
                },
            );
        }
        if !drift.is_empty() {
            bail!(
                "the checkouts disagree with the catalog's pins; rebuild them:\n  {}",
                drift.join("\n  ")
            );
        }
        let missing: BTreeSet<RefKey> = pins
            .keys()
            .filter(|k| !refs.contains_key(*k))
            .cloned()
            .collect();
        let defaults: BTreeSet<RefKey> = snap
            .refs()
            .iter()
            .enumerate()
            .filter(|(i, r)| {
                u32::try_from(*i)
                    .is_ok_and(|i| snap.repos()[r.repo as usize].default_ref == Some(i))
            })
            .map(|(_, r)| (snap.repos()[r.repo as usize].id.clone(), r.name.clone()))
            .collect();
        let refs_label = if missing.is_empty() && sc.refs_not_materialized.is_empty() {
            "all"
        } else if !defaults.is_empty()
            && refs.len() == defaults.len()
            && defaults.iter().all(|k| refs.contains_key(k))
        {
            "default"
        } else {
            "partial"
        };
        let version = rg_version(&rg).with_context(|| {
            format!(
                "running {} --version (set LANTERNFISH_RG to ripgrep's absolute path)",
                rg.display()
            )
        })?;
        if sc.rg_version.as_deref() != Some(version.as_str()) {
            eprintln!(
                "rg backend: checkouts recorded {:?}, serving with {version:?}",
                sc.rg_version
            );
        }
        let procs = std::thread::available_parallelism().map_or(4, |n| n.get());
        Ok(RgBackend {
            rg,
            version,
            refs,
            missing,
            served,
            refs_label,
            procs,
            max_lines: max_lines(),
        })
    }

    /// Catalog refs without a checkout (reported as `ref_not_indexed`).
    pub fn missing_refs(&self) -> &BTreeSet<RefKey> {
        &self.missing
    }

    /// Collisions and refused paths recorded over all checkouts.
    pub fn collisions(&self) -> usize {
        self.refs.values().map(|r| r.collisions.len()).sum()
    }

    /// Override the pool size (tests).
    pub fn set_procs(&mut self, n: usize) {
        self.procs = n.max(1);
    }

    /// Override the line cap (tests; the server reads
    /// `LANTERNFISH_ALT_RG_MAX_LINES`).
    pub fn set_max_lines(&mut self, n: u64) {
        self.max_lines = n;
    }

    /// The rg version served with.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// One rg run in `root`; streams the output into hits. `files_only`
    /// selects `-l`. `stop` is polled while it runs.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        root: &Path,
        regex: &str,
        case_sensitive: bool,
        files_only: bool,
        paths: &[Vec<u8>],
        threads: usize,
        lines: &AtomicU64,
        stop: &dyn Fn() -> Option<Halt>,
    ) -> RunEnd {
        use std::os::unix::ffi::OsStrExt;
        let mut cmd = Command::new(&self.rg);
        cmd.env_clear()
            .env("LC_ALL", "C")
            .current_dir(root)
            .args(FLAGS)
            .arg("--threads")
            .arg(threads.to_string())
            .arg(if case_sensitive { "-s" } else { "-i" });
        if files_only {
            cmd.arg("-l");
        }
        cmd.arg("-e").arg(regex).arg("--");
        if paths.is_empty() {
            cmd.arg(".");
        } else {
            for p in paths {
                let mut a = b"./".to_vec();
                a.extend_from_slice(p);
                cmd.arg(std::ffi::OsStr::from_bytes(&a));
            }
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return RunEnd::Internal(format!("spawning {}: {e}", self.rg.display())),
        };
        let over = AtomicBool::new(false);
        let (Some(out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return RunEnd::Internal("rg pipes".into());
        };
        let cap = self.max_lines;
        let (parsed, stderr, waited) = std::thread::scope(|s| {
            let over = &over;
            let reader = s.spawn(move || parse_output(out, files_only, lines, cap, over));
            let errs = s.spawn(move || {
                let mut v = Vec::new();
                let _ = (&mut err).take(64 * 1024).read_to_end(&mut v);
                let _ = std::io::copy(&mut err, &mut std::io::sink());
                v
            });
            let mut pause = Duration::from_millis(1);
            let waited = loop {
                match child.try_wait() {
                    Ok(Some(st)) => break Ok(st),
                    Ok(None) => {}
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(RunEnd::Internal(format!("waiting for rg: {e}")));
                    }
                }
                let halt = if over.load(Ordering::Relaxed) {
                    Some(Halt::Budget)
                } else {
                    stop()
                };
                if let Some(h) = halt {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(RunEnd::Halted(h));
                }
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(20));
            };
            (
                reader
                    .join()
                    .unwrap_or(Err("rg output reader panicked".into())),
                errs.join().unwrap_or_default(),
                waited,
            )
        });
        let status = match waited {
            Ok(st) => st,
            Err(end) => return end,
        };
        if over.load(Ordering::Relaxed) {
            return RunEnd::Halted(Halt::Budget);
        }
        let hits = match parsed {
            Ok(h) => h,
            Err(e) => return RunEnd::Internal(e),
        };
        let code = status.code();
        let stderr = String::from_utf8_lossy(&stderr);
        let err_lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
        if matches!(code, Some(0 | 1)) && err_lines.is_empty() {
            return RunEnd::Done {
                hits,
                path_errors: false,
            };
        }
        if !err_lines.is_empty() && err_lines.iter().all(|l| l.starts_with("rg: ./")) {
            eprintln!("rg backend: errors under {}: {stderr}", root.display());
            return RunEnd::Done {
                hits,
                path_errors: true,
            };
        }
        if code == Some(2)
            && hits.is_empty()
            && (stderr.contains("regex") || stderr.contains("the literal"))
        {
            eprintln!("rg backend: pattern refused: {stderr}");
            return RunEnd::Invalid;
        }
        RunEnd::Internal(format!("rg exit {code:?}: {stderr}"))
    }

    /// Every run of one ref. `files`: with a path predicate, the
    /// searchable files of the ref that pass the filters (positive atoms
    /// run over them only); `None` runs over the whole tree.
    #[allow(clippy::too_many_arguments)]
    fn run_ref(
        &self,
        repo: &str,
        dir: &RefDir,
        files: Option<&[Vec<u8>]>,
        prog: &Program,
        threads: usize,
        lines: &AtomicU64,
        stop: &dyn Fn() -> Option<Halt>,
    ) -> RefRaw {
        let n = prog.atoms().len();
        let mut atoms: Vec<BTreeMap<Vec<u8>, BTreeSet<u64>>> = vec![BTreeMap::new(); n];
        let mut path_errors = false;
        let mut absorb = |end: RunEnd, into: &mut BTreeMap<Vec<u8>, BTreeSet<u64>>| match end {
            RunEnd::Done {
                hits,
                path_errors: pe,
            } => {
                path_errors |= pe;
                for (p, ls) in hits {
                    into.entry(p).or_default().extend(ls);
                }
                None
            }
            RunEnd::Halted(h) => Some(RefRaw::Halted(h)),
            RunEnd::Invalid => Some(RefRaw::Invalid),
            RunEnd::Internal(e) => Some(RefRaw::Internal(e)),
        };
        for (i, q) in prog.atoms().iter().enumerate() {
            if !prog.is_positive(i) {
                continue;
            }
            let Some(files) = files else {
                let end = self.run(
                    &dir.root,
                    &q.effective_regex(),
                    q.case_sensitive,
                    false,
                    &[],
                    threads,
                    lines,
                    stop,
                );
                if let Some(r) = absorb(end, &mut atoms[i]) {
                    return r;
                }
                continue;
            };
            // An empty list must not reach `run` (it would search `.`).
            for chunk in chunks(files) {
                let end = self.run(
                    &dir.root,
                    &q.effective_regex(),
                    q.case_sensitive,
                    false,
                    chunk,
                    threads,
                    lines,
                    stop,
                );
                if let Some(r) = absorb(end, &mut atoms[i]) {
                    return r;
                }
            }
        }
        // Negated atoms: only over positive files that pass the filters.
        let mut cands: BTreeSet<Vec<u8>> = BTreeSet::new();
        for (i, a) in atoms.iter().enumerate() {
            if prog.is_positive(i) {
                cands.extend(a.keys().cloned());
            }
        }
        // A non-UTF-8 path stays: the path guard reports it.
        cands.retain(|p| std::str::from_utf8(p).map_or(true, |s| prog.occ_passes(repo, s)));
        let cands: Vec<Vec<u8>> = cands.into_iter().collect();
        for (i, q) in prog.atoms().iter().enumerate() {
            if prog.is_positive(i) || cands.is_empty() {
                continue;
            }
            for chunk in chunks(&cands) {
                let r = self.run(
                    &dir.root,
                    &q.effective_regex(),
                    q.case_sensitive,
                    true,
                    chunk,
                    threads,
                    lines,
                    stop,
                );
                if let Some(r) = absorb(r, &mut atoms[i]) {
                    return r;
                }
            }
        }
        RefRaw::Done { atoms, path_errors }
    }

    /// Groups of one finished ref (formula, filters, path guard, text).
    fn groups_of(
        &self,
        ctx: &Ctx,
        prog: &Program,
        h: RefHandle,
        dir: &RefDir,
        atoms: &[BTreeMap<Vec<u8>, BTreeSet<u64>>],
        line_text: bool,
    ) -> Result<(Vec<Group>, bool), ToolError> {
        let repo = ctx.ref_name(&h).0.to_string();
        let tree = ctx.tree(&h)?;
        let mut bad = false;
        let mut out = Vec::new();
        let mut files: BTreeSet<&Vec<u8>> = BTreeSet::new();
        for (i, a) in atoms.iter().enumerate() {
            if prog.is_positive(i) {
                files.extend(a.keys());
            }
        }
        let mut truth = vec![false; atoms.len()];
        for f in files {
            let mut lines: BTreeSet<u64> = BTreeSet::new();
            for (i, a) in atoms.iter().enumerate() {
                let hit = a.get(f);
                truth[i] = hit.is_some();
                if prog.is_positive(i)
                    && let Some(ls) = hit
                {
                    lines.extend(ls.iter().copied());
                }
            }
            let Ok(path) = std::str::from_utf8(f) else {
                bad = true;
                continue;
            };
            let guard = tree.get(path).is_some_and(|it| {
                it.kind == ItemKind::File && it.verdict == ItemVerdict::Searchable
            });
            if !guard {
                eprintln!("rg backend: {path:?} is not a searchable file of {repo}; dropped");
                bad = true;
                continue;
            }
            if !prog.occ_passes(&repo, path) || !prog.eval(&truth) || lines.is_empty() {
                continue;
            }
            let mut text = crate::core::LinesBuf::default();
            if line_text {
                let content = std::fs::read(dir.root.join(path)).map_err(|e| {
                    eprintln!("rg backend: reading {path:?}: {e}");
                    ToolError::internal()
                })?;
                let mut want = lines.iter().copied().peekable();
                for (n, l) in lanternfish_core::split_lines(&content) {
                    if want.peek() == Some(&n) {
                        text.push(n, l);
                        want.next();
                    }
                }
                if want.peek().is_some() {
                    eprintln!("rg backend: {path:?}: line past the end of the file; dropped");
                    bad = true;
                    continue;
                }
            }
            let Some((text, raw_lines)) = text.finish() else {
                eprintln!("rg backend: {path:?}: too many or too long lines");
                return Err(ToolError::internal());
            };
            out.push(Group {
                rf: h,
                path: path.to_string(),
                lines: text,
                raw_lines,
                match_count: lines.len() as u64,
                score: 0,
                // An alt backend reports no match spans (`search_code`
                // refuses `spans` there).
                spans: None,
            });
        }
        Ok((out, bad))
    }
}

/// `paths` cut into non-empty runs of about [`ARG_CHUNK_BYTES`] of file
/// arguments; none for an empty list.
fn chunks(paths: &[Vec<u8>]) -> Vec<&[Vec<u8>]> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < paths.len() {
        let mut end = start;
        let mut size = 0;
        while end < paths.len() && (end == start || size + paths[end].len() < ARG_CHUNK_BYTES) {
            size += paths[end].len() + 3;
            end += 1;
        }
        out.push(&paths[start..end]);
        start = end;
    }
    out
}

/// Parse `path NUL line ':' text '\n'` (or `path NUL` with `-l`) into
/// hits, counting lines against `cap`.
fn parse_output(
    out: impl Read,
    files_only: bool,
    lines: &AtomicU64,
    cap: u64,
    over: &AtomicBool,
) -> Result<BTreeMap<Vec<u8>, BTreeSet<u64>>, String> {
    let mut r = BufReader::with_capacity(256 * 1024, out);
    let mut hits: BTreeMap<Vec<u8>, BTreeSet<u64>> = BTreeMap::new();
    let mut path = Vec::new();
    let mut rest = Vec::new();
    loop {
        path.clear();
        let n = r.read_until(0, &mut path).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(hits);
        }
        if path.pop() != Some(0) {
            return Err("truncated rg output".into());
        }
        let p = path.strip_prefix(b"./").unwrap_or(&path).to_vec();
        if files_only {
            hits.entry(p).or_default();
            continue;
        }
        rest.clear();
        r.read_until(b'\n', &mut rest).map_err(|e| e.to_string())?;
        let colon = rest
            .iter()
            .position(|&b| b == b':')
            .ok_or("rg output without a line number")?;
        let num: u64 = std::str::from_utf8(&rest[..colon])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or("bad rg line number")?;
        if hits.entry(p).or_default().insert(num) && lines.fetch_add(1, Ordering::Relaxed) + 1 > cap
        {
            over.store(true, Ordering::Relaxed);
            return Ok(hits);
        }
    }
}

impl SearchBackend for RgBackend {
    fn name(&self) -> &'static str {
        "rg"
    }

    fn served_refs(&self) -> Vec<(String, String, String)> {
        self.served.clone()
    }

    fn identity_config(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut m = serde_json::Map::new();
        m.insert("rg_version".into(), self.version.clone().into());
        m.insert("checkouts_refs".into(), self.refs_label.into());
        m
    }

    fn find(
        &self,
        ctx: &Ctx,
        prog: &Program,
        scope: &Scope,
        opts: &RunOpts,
        deadline: Duration,
    ) -> Result<Found, ToolError> {
        let started = Instant::now();
        let mut found = Found::default();
        // Canonical (repo, ref) order.
        let mut order: Vec<(RefHandle, RefKey)> = scope
            .refs()
            .iter()
            .map(|h| {
                let (r, n) = ctx.ref_name(h);
                (*h, (r.to_string(), n.to_string()))
            })
            .collect();
        order.sort_by(|a, b| a.1.cmp(&b.1));
        let mut work: Vec<Work<'_>> = Vec::new();
        for (h, key) in &order {
            let Some(dir) = self.refs.get(key) else {
                found.shortfall.push(Shortfall {
                    kind: ShortfallKind::RefNotIndexed,
                    rf: Some(*h),
                    count: None,
                });
                continue;
            };
            let n = dir
                .collisions
                .iter()
                .filter(|p| prog.occ_passes(&key.0, p))
                .count() as u64;
            if n > 0 {
                found.shortfall.push(Shortfall {
                    kind: ShortfallKind::NotIndexed,
                    rf: Some(*h),
                    count: Some(n),
                });
            }
            // A path predicate narrows the positive runs to the files that
            // pass it (exact: the same filter runs again on the output),
            // unless every file passes.
            let files = if prog.has_path_predicate() {
                let tree = ctx.tree(h)?;
                let refused: BTreeSet<&str> = dir.collisions.iter().map(String::as_str).collect();
                let mut total = 0usize;
                let list: Vec<Vec<u8>> = tree
                    .items
                    .iter()
                    .filter(|it| {
                        it.kind == ItemKind::File
                            && it.verdict == ItemVerdict::Searchable
                            && !refused.contains(it.path.as_str())
                    })
                    .inspect(|_| total += 1)
                    .filter(|it| prog.occ_passes(&key.0, &it.path))
                    .map(|it| it.path.as_bytes().to_vec())
                    .collect();
                (list.len() < total).then_some(list)
            } else {
                None
            };
            work.push((*h, key.0.clone(), dir, files));
        }
        if work.is_empty() {
            return Ok(found);
        }
        let early = opts.k.filter(|_| opts.per_repo_limit.is_none());
        let workers = self.procs.min(work.len()).max(1);
        let threads = (self.procs / workers).max(1);
        let next = AtomicUsize::new(0);
        let stop_at = AtomicUsize::new(usize::MAX);
        let lines = AtomicU64::new(0);
        let cancelled = AtomicBool::new(false);
        let mut raws: Vec<Option<RefRaw>> = (0..work.len()).map(|_| None).collect();
        let mut fail: Option<ToolError> = None;
        std::thread::scope(|s| {
            let (tx, rx) = mpsc::channel::<(usize, RefRaw)>();
            for _ in 0..workers {
                let tx = tx.clone();
                let (work, next, stop_at, lines, cancelled) =
                    (&work, &next, &stop_at, &lines, &cancelled);
                let cancel = opts.cancel.clone();
                s.spawn(move || {
                    loop {
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        if i >= work.len() {
                            return;
                        }
                        let stop = || {
                            if i >= stop_at.load(Ordering::SeqCst) {
                                return Some(Halt::Unneeded);
                            }
                            if cancelled.load(Ordering::Relaxed) {
                                return Some(Halt::Cancelled);
                            }
                            match cancel.check() {
                                Some(Stop::Cancelled) => return Some(Halt::Cancelled),
                                Some(Stop::Deadline) => return Some(Halt::Budget),
                                None => {}
                            }
                            (started.elapsed() >= deadline).then_some(Halt::Budget)
                        };
                        let raw = match stop() {
                            Some(h) => RefRaw::Halted(h),
                            None => {
                                let (_, repo, dir, files) = &work[i];
                                self.run_ref(
                                    repo,
                                    dir,
                                    files.as_deref(),
                                    prog,
                                    threads,
                                    lines,
                                    &stop,
                                )
                            }
                        };
                        if tx.send((i, raw)).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(tx);
            // Process finished refs in order: early stop and the groups.
            let mut done_prefix = 0usize;
            let mut prefix_groups = 0usize;
            let mut groups: Vec<Option<(Vec<Group>, bool)>> =
                (0..work.len()).map(|_| None).collect();
            for (i, raw) in rx {
                if fail.is_some() {
                    continue;
                }
                match &raw {
                    RefRaw::Done { atoms, .. } => {
                        let (h, _, dir, _) = &work[i];
                        match self.groups_of(ctx, prog, *h, dir, atoms, opts.line_text) {
                            Ok(g) => groups[i] = Some(g),
                            Err(e) => {
                                fail = Some(e);
                                stop_at.store(0, Ordering::SeqCst);
                            }
                        }
                    }
                    RefRaw::Halted(Halt::Cancelled) => cancelled.store(true, Ordering::Relaxed),
                    RefRaw::Invalid | RefRaw::Internal(_) => stop_at.store(0, Ordering::SeqCst),
                    RefRaw::Halted(_) => {}
                }
                raws[i] = Some(raw);
                while done_prefix < work.len()
                    && matches!(raws[done_prefix], Some(RefRaw::Done { .. }))
                {
                    prefix_groups += groups[done_prefix].as_ref().map_or(0, |g| g.0.len());
                    done_prefix += 1;
                }
                if let Some(k) = early
                    && prefix_groups > k
                {
                    stop_at.fetch_min(done_prefix, Ordering::SeqCst);
                }
            }
            if fail.is_none() {
                let limit = stop_at.load(Ordering::SeqCst);
                for (i, raw) in raws.iter_mut().enumerate() {
                    let h = work[i].0;
                    match raw.take() {
                        Some(RefRaw::Done { path_errors, .. }) => {
                            let (g, bad) = groups[i].take().unwrap_or_default();
                            found.groups.extend(g);
                            if path_errors || bad {
                                found.shortfall.push(Shortfall {
                                    kind: ShortfallKind::BackendError,
                                    rf: Some(h),
                                    count: None,
                                });
                            }
                        }
                        Some(RefRaw::Invalid) => {
                            fail = Some(super::pattern_refused());
                            break;
                        }
                        Some(RefRaw::Internal(e)) => {
                            eprintln!("rg backend: {e}");
                            fail = Some(ToolError::internal());
                            break;
                        }
                        Some(RefRaw::Halted(Halt::Cancelled)) => {
                            fail = Some(ToolError::new(ErrorCode::Cancelled));
                            break;
                        }
                        Some(RefRaw::Halted(Halt::Unneeded)) => {}
                        Some(RefRaw::Halted(Halt::Budget)) | None if i < limit => {
                            found.shortfall.push(Shortfall {
                                kind: ShortfallKind::Budget,
                                rf: Some(h),
                                count: None,
                            });
                        }
                        Some(RefRaw::Halted(Halt::Budget)) | None => {}
                    }
                }
            }
        });
        if let Some(e) = fail {
            return Err(e);
        }
        Ok(found)
    }

    fn explain(
        &self,
        ctx: &Ctx,
        _prog: &Program,
        scope: &Scope,
        deadline: Duration,
    ) -> Result<BackendPlan, ToolError> {
        let (mut roots, mut bytes) = (0u64, 0u64);
        for h in scope.refs() {
            let (r, n) = ctx.ref_name(h);
            if let Some(d) = self.refs.get(&(r.to_string(), n.to_string())) {
                roots += 1;
                bytes += d.bytes;
            }
        }
        Ok(BackendPlan {
            name: "rg",
            query: None,
            pin: None,
            argv: Some(FLAGS.iter().map(|s| (*s).to_string()).collect()),
            roots: Some(roots),
            bytes: Some(bytes),
            version: Some(self.version.clone()),
            deadline_s: deadline.as_secs(),
            note: "full scan of the scope's checkouts: one rg run per atom and ref with -s or -i \
                   and -e <effective_regex>; negated atoms run over the positive atoms' files only"
                .to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_parsing() {
        let over = AtomicBool::new(false);
        let lines = AtomicU64::new(0);
        let raw = b"./a/b.go\x001:x:y\n./a/b.go\x003:z\0z\n./we\nird\x0010:q\n";
        let h = parse_output(&raw[..], false, &lines, 100, &over).unwrap();
        assert_eq!(h[&b"a/b.go"[..].to_vec()], BTreeSet::from([1, 3]));
        assert_eq!(h[&b"we\nird"[..].to_vec()], BTreeSet::from([10]));
        assert_eq!(lines.load(Ordering::Relaxed), 3);
        let h = parse_output(&b"./x\0./y z\0"[..], true, &lines, 100, &over).unwrap();
        assert_eq!(h.len(), 2);
        let lines = AtomicU64::new(0);
        parse_output(&raw[..], false, &lines, 2, &over).unwrap();
        assert!(over.load(Ordering::Relaxed));
        assert!(parse_output(&b"./x\0nonum\n"[..], false, &lines, 100, &over).is_err());
    }
}

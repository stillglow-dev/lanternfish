//! rg checkouts (design alt-backends §6.1): every searchable file of the
//! selected manifest refs, written as raw blob bytes under one directory,
//! so ripgrep over a ref's tree answers exactly what the lanternfish
//! contract calls searchable.
//!
//! - **Git** goes through `lanternfish_core::git` only
//!   ([`lanternfish_core::walk_manifest_with_trees`]: hardened
//!   `ls-tree` plus one `BlobReader` per repo). No worktree, `archive` or
//!   `checkout`: those write into the mirrors or let in-tree attributes
//!   change bytes or drop files.
//! - **What is written**: exactly the occurrences with an `Index` verdict
//!   under the [`BuildOpts::rules`] given, as raw bytes. Nothing
//!   path-only (binary, too large, LFS pointers, symlinks, gitlinks, other
//!   modes, non-UTF-8 paths) and never a symlink.
//! - **Layout**: `DIR/objects/<algo>/<oid>` holds each unique blob once;
//!   `DIR/r/<h>/…` is one tree per ref (`<h>` = [`ref_dir_name`]) whose
//!   files are hard links to the objects (a copy when the filesystem's
//!   link limit is reached).
//! - **Path safety**: paths are untrusted repo content. An absolute path,
//!   an empty, `.` or `..` segment, a `.git` component in any case or a NUL
//!   is never written, nor is a path the filesystem refuses as too long;
//!   each is recorded as `refused` in the sidecar (the server reports it as
//!   `not_indexed`, like a collision) and the `--dry-run` estimate counts
//!   the unsafe ones. Directories are created one component at a time and
//!   files with `O_CREAT|O_EXCL` (hard links never replace).
//! - **Collisions** (case- or normalization-insensitive filesystems such as
//!   APFS): the filesystem is the oracle. Paths are written in bytewise
//!   order; a component that already exists but was not created under that
//!   exact name, or a file name that already exists, is a collision. The
//!   path is not written and is recorded in the sidecar; the server reports
//!   it as `not_indexed`.
//! - **Sidecar** `DIR/checkouts.json`, written last and atomically.
//!   Without it the server refuses the directory. A failed run removes the
//!   ref directory it was writing and writes no sidecar.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, bail, ensure};
use lanternfish_core::{GitRepo, Manifest, WalkEvent, walk_manifest_with_trees};
use serde::{Deserialize, Serialize};

/// Version of the checkout layout and sidecar format.
pub const CHECKOUTS_FORMAT: u32 = 1;

/// The sidecar's file name under the checkout directory.
pub const SIDECAR: &str = "checkouts.json";

/// Estimated filesystem overhead per written file and per directory
/// **[T]**.
pub const PER_ENTRY_BYTES: u64 = 4096;

/// How often (in files) a real run re-checks free space.
const FREE_CHECK_EVERY: u64 = 1000;

/// `EMLINK` (same value on Linux and macOS).
const EMLINK: i32 = 31;

/// `ENAMETOOLONG` on this platform.
#[cfg(target_os = "macos")]
const ENAMETOOLONG: i32 = 63;
/// `ENAMETOOLONG` on this platform.
#[cfg(not(target_os = "macos"))]
const ENAMETOOLONG: i32 = 36;

/// One ref of the sidecar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarRef {
    /// `repo_id`.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Pinned commit.
    pub commit: String,
    /// Root tree written.
    pub root_tree: String,
    /// The ref's tree, relative to the checkout directory (`r/<h>`).
    pub dir: String,
    /// Files written.
    pub files: u64,
    /// Bytes of the files written.
    pub bytes: u64,
    /// Searchable paths not written because they collide with an earlier
    /// path on this filesystem (bytewise order).
    pub collisions: Vec<String>,
    /// Searchable paths not written because they are unsafe
    /// ([`unsafe_path`]) or too long for this filesystem.
    #[serde(default)]
    pub refused: Vec<String>,
}

/// A `(repo, ref)` pair.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RefId {
    /// `repo_id`.
    pub repo: String,
    /// Full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
}

/// `DIR/checkouts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sidecar {
    /// [`CHECKOUTS_FORMAT`].
    pub format: u32,
    /// The builder's crate version.
    pub tool_version: String,
    /// `rg --version` (first line) at build time, if rg was found.
    pub rg_version: Option<String>,
    /// [`lanternfish_core::SkipRules::fingerprint`] of the rules written under.
    pub skip_rules: String,
    /// [`manifest_fingerprint`] of the whole manifest.
    pub manifest_fingerprint: String,
    /// Whether the checkout filesystem told `a` from `A` at build time.
    pub case_sensitive_fs: bool,
    /// Every materialized ref, in manifest order.
    pub refs: Vec<SidecarRef>,
    /// Manifest refs left out by `--refs default` or `--repos`.
    pub refs_not_materialized: Vec<RefId>,
}

impl Sidecar {
    /// Load `dir/checkouts.json`.
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let p = dir.join(SIDECAR);
        let s = fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
        serde_json::from_slice(&s).with_context(|| format!("parsing {}", p.display()))
    }
}

/// Fingerprint of a set of pinned refs `(repo, ref, commit, root_tree)`,
/// order-independent.
pub fn manifest_fingerprint<'a>(
    refs: impl IntoIterator<Item = (&'a str, &'a str, &'a str, &'a str)>,
) -> String {
    let mut rows: Vec<String> = refs
        .into_iter()
        .map(|(a, b, c, d)| format!("{a}\0{b}\0{c}\0{d}\n"))
        .collect();
    rows.sort();
    let mut h = blake3::Hasher::new();
    for r in rows {
        h.update(r.as_bytes());
    }
    h.finalize().to_hex().to_string()
}

/// The fingerprint of every ref of `m`.
pub fn fingerprint_of(m: &Manifest) -> String {
    manifest_fingerprint(m.repos.iter().flat_map(|r| {
        r.refs.iter().map(move |f| {
            (
                r.repo_id.as_str(),
                f.name.as_str(),
                f.commit.as_str(),
                f.root_tree.as_str(),
            )
        })
    }))
}

/// The directory name of a ref's tree: the first 16 hex of
/// BLAKE3(`repo \0 ref`) (refs that differ only in case never share one).
pub fn ref_dir_name(repo: &str, ref_name: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(repo.as_bytes());
    h.update(b"\0");
    h.update(ref_name.as_bytes());
    h.finalize().to_hex()[..16].to_string()
}

/// Which refs to materialize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefSelection {
    /// Every manifest ref.
    All,
    /// Each repo's default branch.
    Default,
}

/// Builder options.
#[derive(Debug, Clone)]
pub struct BuildOpts {
    /// Output directory (must not exist, or be empty).
    pub out: PathBuf,
    /// Which refs.
    pub refs: RefSelection,
    /// Only repos whose id matches this glob (`*` within a segment, `**`
    /// across segments).
    pub repos: Option<String>,
    /// Keep at least this many bytes free on the output filesystem.
    pub min_free_bytes: u64,
    /// The share (1 to 100 %) of the upper-bound estimate the start check
    /// expects to be written: it refuses unless `free - estimate * pct /
    /// 100 >= min_free_bytes`. 100 is the raw bound. A lower value is for an
    /// operator who has measured the bound's overstatement on a smaller
    /// tier; the recheck every [`FREE_CHECK_EVERY`] files still holds the
    /// floor against real free space, whatever this is.
    pub start_check_percent: u8,
    /// Estimate only.
    pub dry_run: bool,
    /// The rg binary whose version the sidecar records.
    pub rg: PathBuf,
    /// The skip rules files are written under; the snapshot the checkouts
    /// are served beside must have been built under the same rules (the
    /// sidecar records their fingerprint).
    pub rules: lanternfish_core::SkipRules,
}

/// What a run did (or, dry, would do).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildReport {
    /// Refs selected.
    pub refs: usize,
    /// Refs left out.
    pub refs_not_materialized: usize,
    /// Upper-bound estimate of the disk use (unique candidate bytes plus
    /// [`PER_ENTRY_BYTES`] per file and directory).
    pub estimate_bytes: u64,
    /// Files written (0 when dry).
    pub files: u64,
    /// Unique object bytes written (0 when dry).
    pub object_bytes: u64,
    /// Collisions recorded.
    pub collisions: u64,
    /// Paths refused (estimate: unsafe paths found by the listing; real
    /// run: unsafe or too-long paths recorded).
    pub refused: u64,
}

fn glob_regex(g: &str) -> anyhow::Result<regex::Regex> {
    let mut re = String::from("^");
    let mut chars = g.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                re.push_str(".*");
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    Ok(regex::Regex::new(&re)?)
}

/// The selected sub-manifest and the refs left out.
pub fn select_refs(
    m: &Manifest,
    sel: RefSelection,
    repos: Option<&str>,
) -> anyhow::Result<(Manifest, Vec<RefId>)> {
    let re = repos.map(glob_regex).transpose()?;
    let mut out = m.clone();
    let mut left = Vec::new();
    for r in &mut out.repos {
        let keep_repo = re.as_ref().is_none_or(|re| re.is_match(&r.repo_id));
        let default = r.default_branch.clone();
        let repo_id = r.repo_id.clone();
        r.refs.retain(|f| {
            let keep = keep_repo && (sel == RefSelection::All || f.name == default);
            if !keep {
                left.push(RefId {
                    repo: repo_id.clone(),
                    ref_name: f.name.clone(),
                });
            }
            keep
        });
    }
    out.repos.retain(|r| !r.refs.is_empty());
    Ok((out, left))
}

/// Every selected ref must still peel to its manifest commit and tree in
/// its mirror.
fn check_pins(m: &Manifest) -> anyhow::Result<()> {
    let mut drift = Vec::new();
    for r in &m.repos {
        let git = GitRepo::open(&r.mirror_path)
            .with_context(|| format!("{}: opening the mirror", r.repo_id))?;
        let listed: BTreeMap<String, (String, String)> = git
            .list_refs()?
            .into_iter()
            .map(|e| (e.name, (e.commit, e.root_tree)))
            .collect();
        for f in &r.refs {
            match listed.get(&f.name) {
                Some((c, t)) if *c == f.commit && *t == f.root_tree => {}
                Some((c, _)) => drift.push(format!(
                    "{}@{}: manifest {}, mirror {c}",
                    r.repo_id, f.name, f.commit
                )),
                None => drift.push(format!("{}@{}: missing in the mirror", r.repo_id, f.name)),
            }
        }
    }
    if !drift.is_empty() {
        bail!(
            "{} ref(s) moved off their manifest pins:\n  {}",
            drift.len(),
            drift.join("\n  ")
        );
    }
    Ok(())
}

/// Upper bound on disk use without reading content: unique blobs the
/// path, mode and size rules do not already exclude, plus per-entry
/// overhead.
/// Also returns the number of candidate paths [`unsafe_path`] refuses.
fn estimate(m: &Manifest, rules: &lanternfish_core::SkipRules) -> anyhow::Result<(u64, u64)> {
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut total = 0u64;
    let mut refused = 0u64;
    for r in &m.repos {
        let git = GitRepo::open(&r.mirror_path)?;
        for f in &r.refs {
            for e in git.ls_tree_with_trees(&f.root_tree)? {
                if e.mode == lanternfish_core::EntryMode::Tree {
                    total += PER_ENTRY_BYTES;
                    continue;
                }
                let size = e.size.unwrap_or(0);
                if rules
                    .pre_classify(e.mode, size, &e.path)
                    .is_some_and(|v| !v.is_indexed())
                {
                    continue;
                }
                if unsafe_path(&e.path).is_some() {
                    refused += 1;
                    continue;
                }
                total += PER_ENTRY_BYTES;
                if seen.insert((r.repo_id.clone(), e.oid.clone())) {
                    total += size;
                }
            }
        }
    }
    Ok((total, refused))
}

/// Free bytes on the filesystem holding `p` (`df -Pk`).
pub fn free_bytes(p: &Path) -> Option<u64> {
    let out = Command::new("/bin/df")
        .arg("-Pk")
        .arg(p)
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let avail_kb: u64 = text
        .lines()
        .nth(1)?
        .split_whitespace()
        .nth(3)?
        .parse()
        .ok()?;
    Some(avail_kb.saturating_mul(1024))
}

/// `rg --version`, first line, run with a cleared environment.
pub fn rg_version(rg: &Path) -> Option<String> {
    let out = Command::new(rg)
        .arg("--version")
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .to_string()
    })
}

/// Why a tree path is refused, if it is.
pub fn unsafe_path(p: &[u8]) -> Option<&'static str> {
    if p.is_empty() {
        return Some("empty path");
    }
    if p.contains(&0) {
        return Some("NUL in path");
    }
    if p[0] == b'/' {
        return Some("absolute path");
    }
    for seg in p.split(|&b| b == b'/') {
        match seg {
            b"" => return Some("empty path segment"),
            b"." | b".." => return Some("dot segment"),
            s if s.eq_ignore_ascii_case(b".git") => return Some(".git component"),
            _ => {}
        }
    }
    None
}

/// One ref being written.
struct RefWork {
    repo: String,
    ref_name: String,
    commit: String,
    root_tree: String,
    algo: String,
    /// `(raw path, oid, size)` of every `Index` occurrence.
    entries: Vec<(Vec<u8>, String, u64)>,
}

struct Writer<'a> {
    out: &'a Path,
    min_free: u64,
    files_since_check: u64,
    report: BuildReport,
}

impl Writer<'_> {
    fn object_path(&self, algo: &str, oid: &str) -> PathBuf {
        self.out.join("objects").join(algo).join(oid)
    }

    fn check_free(&mut self) -> anyhow::Result<()> {
        self.files_since_check += 1;
        if self.files_since_check < FREE_CHECK_EVERY {
            return Ok(());
        }
        self.files_since_check = 0;
        let free = free_bytes(self.out).context("could not read free space")?;
        ensure!(
            free >= self.min_free,
            "free space fell to {} MiB, under the floor of {} MiB; stopping",
            free >> 20,
            self.min_free >> 20
        );
        Ok(())
    }

    fn write_object(&mut self, algo: &str, oid: &str, data: &[u8]) -> anyhow::Result<()> {
        let p = self.object_path(algo, oid);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
            .with_context(|| format!("creating {}", p.display()))?;
        f.write_all(data)?;
        self.report.object_bytes += data.len() as u64;
        self.check_free()
    }

    /// Write one ref's tree; returns its sidecar entry.
    fn write_ref(&mut self, mut w: RefWork) -> anyhow::Result<SidecarRef> {
        let name = ref_dir_name(&w.repo, &w.ref_name);
        let rel = format!("r/{name}");
        let root = self.out.join(&rel);
        fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
        let res = self.fill_ref(&root, &mut w);
        match res {
            Ok((files, bytes, collisions, refused)) => Ok(SidecarRef {
                repo: w.repo,
                ref_name: w.ref_name,
                commit: w.commit,
                root_tree: w.root_tree,
                dir: rel,
                files,
                bytes,
                collisions,
                refused,
            }),
            Err(e) => {
                let _ = fs::remove_dir_all(&root);
                Err(e.context(format!("{}@{}", w.repo, w.ref_name)))
            }
        }
    }

    fn fill_ref(
        &mut self,
        root: &Path,
        w: &mut RefWork,
    ) -> anyhow::Result<(u64, u64, Vec<String>, Vec<String>)> {
        w.entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut made: HashSet<Vec<u8>> = HashSet::new();
        let (mut files, mut bytes) = (0u64, 0u64);
        let mut collisions = Vec::new();
        let mut refused = Vec::new();
        'entries: for (path, oid, size) in &w.entries {
            if let Some(why) = unsafe_path(path) {
                eprintln!(
                    "{}@{}: not writing tree path {:?}: {why}",
                    w.repo,
                    w.ref_name,
                    String::from_utf8_lossy(path)
                );
                refused.push(String::from_utf8_lossy(path).into_owned());
                continue;
            }
            // Index verdicts have UTF-8 paths (non-UTF-8 is path-only).
            let text = std::str::from_utf8(path).context("non-UTF-8 indexed path")?;
            let segs: Vec<&str> = text.split('/').collect();
            let mut dir = root.to_path_buf();
            for i in 0..segs.len() - 1 {
                dir.push(segs[i]);
                let key = segs[..=i].join("/").into_bytes();
                if made.contains(&key) {
                    continue;
                }
                match fs::create_dir(&dir) {
                    Ok(()) => {
                        made.insert(key);
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        collisions.push(text.to_string());
                        continue 'entries;
                    }
                    Err(e) if e.raw_os_error() == Some(ENAMETOOLONG) => {
                        refused.push(text.to_string());
                        continue 'entries;
                    }
                    Err(e) => {
                        return Err(e).with_context(|| format!("creating {}", dir.display()));
                    }
                }
            }
            let dest = dir.join(segs[segs.len() - 1]);
            let obj = self.object_path(&w.algo, oid);
            match fs::hard_link(&obj, &dest) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    collisions.push(text.to_string());
                    continue;
                }
                Err(e) if e.raw_os_error() == Some(ENAMETOOLONG) => {
                    refused.push(text.to_string());
                    continue;
                }
                Err(e) if e.raw_os_error() == Some(EMLINK) => {
                    let data = fs::read(&obj)?;
                    let mut f = fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&dest)
                        .map_err(|e| {
                            if e.kind() == io::ErrorKind::AlreadyExists {
                                anyhow::anyhow!("unexpected collision at {}", dest.display())
                            } else {
                                e.into()
                            }
                        })?;
                    f.write_all(&data)?;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("linking {} to {}", dest.display(), obj.display())
                    });
                }
            }
            files += 1;
            bytes += size;
            self.check_free()?;
        }
        self.report.files += files;
        self.report.collisions += collisions.len() as u64;
        self.report.refused += refused.len() as u64;
        Ok((files, bytes, collisions, refused))
    }
}

/// Probe whether the filesystem at `dir` is case-sensitive.
fn probe_case_sensitive(dir: &Path) -> anyhow::Result<bool> {
    let a = dir.join(".lf-case-probe");
    let b = dir.join(".LF-CASE-PROBE");
    fs::write(&a, b"")?;
    let sensitive = !b.exists();
    fs::remove_file(&a)?;
    Ok(sensitive)
}

/// The bytes the start check expects: `pct` % of the estimate, rounded up.
pub fn start_check_bytes(estimate: u64, pct: u8) -> u64 {
    let v = (u128::from(estimate) * u128::from(pct)).div_ceil(100);
    u64::try_from(v).unwrap_or(u64::MAX)
}

/// Build (or, with `dry_run`, estimate) the checkouts of `m`.
pub fn build(m: &Manifest, o: &BuildOpts) -> anyhow::Result<BuildReport> {
    super::refuse_content_globs(&o.rules)?;
    ensure!(
        (1..=100).contains(&o.start_check_percent),
        "start_check_percent must be 1 to 100, not {}",
        o.start_check_percent
    );
    let (sel, left) = select_refs(m, o.refs, o.repos.as_deref())?;
    ensure!(!sel.repos.is_empty(), "no refs selected");
    check_pins(&sel)?;
    let (est, unsafe_paths) = estimate(&sel, &o.rules)?;
    let mut report = BuildReport {
        refused: unsafe_paths,
        refs: sel.repos.iter().map(|r| r.refs.len()).sum(),
        refs_not_materialized: left.len(),
        estimate_bytes: est,
        ..Default::default()
    };
    if o.dry_run {
        return Ok(report);
    }
    if o.out.exists() {
        ensure!(
            fs::read_dir(&o.out)?.next().is_none(),
            "{} exists and is not empty; remove it or pick a new directory",
            o.out.display()
        );
    } else {
        fs::create_dir_all(&o.out)?;
    }
    let expected = start_check_bytes(est, o.start_check_percent);
    let free = free_bytes(&o.out).context("could not read free space")?;
    ensure!(
        free.saturating_sub(expected) >= o.min_free_bytes,
        "refusing: {} MiB free, estimate {} MiB ({}% of it checked: {} MiB), floor {} MiB",
        free >> 20,
        est >> 20,
        o.start_check_percent,
        expected >> 20,
        o.min_free_bytes >> 20
    );
    let case_sensitive_fs = probe_case_sensitive(&o.out)?;
    fs::create_dir(o.out.join("r"))?;
    let objects = o.out.join("objects");
    let algos: BTreeSet<String> = sel.repos.iter().map(|r| r.hash_algo.to_string()).collect();
    for a in &algos {
        fs::create_dir_all(objects.join(a))?;
    }
    let mut wr = Writer {
        out: &o.out,
        min_free: o.min_free_bytes,
        files_since_check: 0,
        report: BuildReport::default(),
    };
    let mut done: Vec<SidecarRef> = Vec::new();
    let mut cur: Option<RefWork> = None;
    walk_manifest_with_trees(&sel, &o.rules, |ev| {
        match ev {
            WalkEvent::Ref { repo, rf } => {
                if let Some(w) = cur.take() {
                    done.push(wr.write_ref(w)?);
                }
                cur = Some(RefWork {
                    repo: repo.repo_id.clone(),
                    ref_name: rf.name.clone(),
                    commit: rf.commit.clone(),
                    root_tree: rf.root_tree.clone(),
                    algo: repo.hash_algo.to_string(),
                    entries: Vec::new(),
                });
            }
            WalkEvent::Tree { .. } => {}
            WalkEvent::Entry(item) => {
                if !item.verdict.is_indexed() {
                    return Ok(());
                }
                let w = cur.as_mut().context("entry before its ref")?;
                let oid = item.occ.blob.oid().to_string();
                if let Some(data) = item.content {
                    wr.write_object(&w.algo, &oid, data)?;
                }
                w.entries.push((item.raw_path.to_vec(), oid, item.occ.size));
            }
        }
        Ok(())
    })
    .context("walking the manifest")?;
    if let Some(w) = cur.take() {
        done.push(wr.write_ref(w)?);
    }
    check_pins(&sel).context("after writing")?;
    let sidecar = Sidecar {
        format: CHECKOUTS_FORMAT,
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        rg_version: rg_version(&o.rg),
        skip_rules: o.rules.fingerprint(),
        manifest_fingerprint: fingerprint_of(m),
        case_sensitive_fs,
        refs: done,
        refs_not_materialized: left,
    };
    let tmp = o.out.join(format!("{SIDECAR}.tmp"));
    fs::write(&tmp, serde_json::to_vec_pretty(&sidecar)?)?;
    fs::rename(&tmp, o.out.join(SIDECAR))?;
    report.files = wr.report.files;
    report.object_bytes = wr.report.object_bytes;
    report.collisions = wr.report.collisions;
    report.refused = wr.report.refused;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_safety() {
        for bad in [
            &b""[..],
            b"/etc/passwd",
            b"a/../b",
            b"a//b",
            b"./a",
            b"a/.git/config",
            b".GIT/x",
            b"a\0b",
            b"a/",
        ] {
            assert!(
                unsafe_path(bad).is_some(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
        for ok in [
            &b"a"[..],
            b"a/b.c",
            b".gitignore",
            b"x/.github/y",
            b"..a",
            b"a\\b",
        ] {
            assert!(
                unsafe_path(ok).is_none(),
                "{:?}",
                String::from_utf8_lossy(ok)
            );
        }
    }

    #[test]
    fn globs_and_names() {
        let g = glob_regex("fixtures/*").unwrap();
        assert!(g.is_match("fixtures/alpha") && !g.is_match("fixtures/a/b"));
        let g = glob_regex("**/alpha*").unwrap();
        assert!(g.is_match("x/y/alpha-fork"));
        assert_ne!(
            ref_dir_name("a", "refs/heads/X"),
            ref_dir_name("a", "refs/heads/x")
        );
        assert_eq!(ref_dir_name("a", "b").len(), 16);
        let f1 = manifest_fingerprint([("a", "b", "c", "d"), ("e", "f", "g", "h")]);
        let f2 = manifest_fingerprint([("e", "f", "g", "h"), ("a", "b", "c", "d")]);
        assert_eq!(f1, f2);
    }
}

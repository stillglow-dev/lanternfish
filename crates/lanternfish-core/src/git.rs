//! Shared, hardened git access (strategy principle 11: C git subprocesses;
//! `gix` may replace the read path later, with `cat-file` kept for parity).
//!
//! Every lane reads mirrors through this module so that all oracles and
//! engines see byte-identical trees and blobs.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};

use crate::blob::{BlobKey, HashAlgo};
use crate::error::{Error, Result};
use crate::manifest::RefEntry;
use crate::skip::EntryMode;

pub mod child;
pub mod history;
pub mod size;

use child::{ChildLimits, GitChild, GitOutput, LimitKind};

/// The oldest git lanternfish runs, and its tests need (`deploy.md` §4.3;
/// R88): 2.46, for `git refs migrate` and Bloom filters v2 on top of 2.45's
/// reftable. One floor on every platform, so every install runs the tested
/// paths. The daemon's preflight checks it.
pub const MIN_GIT: (u32, u32) = (2, 46);

/// `(major, minor)` from `git version 2.47.3` or `git version 2.39.5
/// (Apple Git-154)`.
pub fn parse_git_version(text: &str) -> Option<(u32, u32)> {
    let rest = text.trim().strip_prefix("git version ")?;
    let ver = rest.split_whitespace().next()?;
    let mut it = ver.split('.');
    let major = it.next()?.parse().ok()?;
    let minor: String = it
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some((major, minor.parse().ok()?))
}

static PINNED_GIT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Pin the git binary for the rest of this process: the daemon's
/// preflight calls it with the path it has just checked, so every later
/// git call runs exactly that file (R88). Without the pin, an unset
/// `LANTERNFISH_GIT` re-tests `/opt/homebrew/bin/git` per call and could
/// fall back to a `PATH` lookup while Homebrew replaces it. A second pin
/// of the same path is accepted; a different one returns the pinned path.
pub fn pin_git_binary(p: &Path) -> Result<(), PathBuf> {
    let pinned = PINNED_GIT.get_or_init(|| p.to_path_buf());
    if pinned == p {
        Ok(())
    } else {
        Err(pinned.clone())
    }
}

/// The pinned git binary, if preflight has pinned one ([`pin_git_binary`]).
/// Tests use it to show that preflight pins (R88 N1).
pub fn pinned_git_binary() -> Option<PathBuf> {
    PINNED_GIT.get().cloned()
}

/// The git binary: the pinned one ([`pin_git_binary`]) once preflight has
/// checked it; before that `$LANTERNFISH_GIT`, else Homebrew git if
/// present, else `git` on `PATH`.
///
/// The daemon never runs this unpinned fallback: its preflight selects
/// git itself (`$LANTERNFISH_GIT`, else [`git_on_path`], else Homebrew,
/// R160), checks it and pins it before any other git call. The fallback is
/// for the oracle, the harness and tests, and stays cheap (no `--version`
/// spawn per call).
pub fn git_binary() -> PathBuf {
    if let Some(p) = PINNED_GIT.get() {
        return p.clone();
    }
    if let Some(p) = std::env::var_os("LANTERNFISH_GIT") {
        return PathBuf::from(p);
    }
    let brew = Path::new("/opt/homebrew/bin/git");
    if brew.exists() {
        return brew.to_path_buf();
    }
    PathBuf::from("git")
}

/// The path git is found at by a `PATH` search of `path` (a `PATH` value),
/// or `None`: the first `<dir>/git`, for each absolute `dir` in order,
/// that is a regular file (links followed) with an execute bit. Relative
/// and empty entries (the working directory) are skipped. The path is
/// returned as found, not canonicalized: the daemon's preflight resolves
/// it, checks every directory on the way and pins the resolved file
/// (R160).
pub fn git_on_path(path: &OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join("git"))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Hardening `-c` options applied to every git invocation.
pub const HARDENED_CONFIG: &[&str] = &[
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "protocol.allow=never",
    "protocol.https.allow=always",
    "protocol.git.allow=always",
    "core.quotePath=false",
    "gc.auto=0",
    // Git 2.5x runs `git maintenance run --auto --detach` after commit,
    // fetch and clone; it takes objects/maintenance.lock and may repack in
    // the background, writing into a mirror other code is reading or
    // copying. All three keys keep git from writing in the background.
    "maintenance.auto=false",
    "maintenance.autoDetach=false",
    "gc.autoDetach=false",
];

/// The only inherited environment variables a git process (or a tool that
/// runs git, such as zoekt-git-index) gets. Everything else is cleared:
/// git honours variables that override the `-c` protocol allowlist
/// (`GIT_ALLOW_PROTOCOL`, `GIT_CONFIG_COUNT`/`KEY_n`/`VALUE_n`,
/// `GIT_CONFIG_PARAMETERS`) or run commands (`GIT_PROXY_COMMAND`,
/// `GIT_SSH`, `GIT_SSH_COMMAND`, `GIT_ASKPASS`, `GIT_EXEC_PATH`, ...), so
/// a denylist would always be one variable short. Proxy and CA settings
/// pass through: they cannot widen the protocol allowlist.
pub const GIT_ENV_PASSTHROUGH: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "https_proxy",
    "HTTPS_PROXY",
    "http_proxy",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
    "GIT_HTTP_LOW_SPEED_LIMIT",
    "GIT_HTTP_LOW_SPEED_TIME",
];

/// `GIT_GRAFT_FILE` for every hardened git process: under `/dev/null`, so
/// it can never exist and no grafts file is read (H9, I-L1). A mirror's
/// `info/grafts` would otherwise rewrite ancestry, and with it which
/// commits a principal can use (R89).
pub const GRAFT_FILE: &str = "/dev/null/lanternfish-no-grafts";

/// Variables every hardened git process gets (after the environment is
/// cleared): no system or global config, no prompts, `LC_ALL=C`, replace
/// refs and grafts ignored (H9: ancestry is the objects' own, for every
/// git process, not only history reads; R89), no optional locks.
pub const GIT_ENV_FIXED: &[(&str, &str)] = &[
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    ("GIT_GRAFT_FILE", GRAFT_FILE),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("LC_ALL", "C"),
];

/// The subset of `vars` (an environment) that [`GIT_ENV_PASSTHROUGH`]
/// lets through.
pub fn passthrough_env<K: AsRef<OsStr>, V>(vars: impl IntoIterator<Item = (K, V)>) -> Vec<(K, V)> {
    vars.into_iter()
        .filter(|(k, _)| {
            GIT_ENV_PASSTHROUGH
                .iter()
                .any(|p| OsStr::new(p) == k.as_ref())
        })
        .collect()
}

/// Clear `cmd`'s environment except for [`GIT_ENV_PASSTHROUGH`], then set
/// [`GIT_ENV_FIXED`]. Variables set on `cmd` afterwards still apply.
pub fn scrub_env(cmd: &mut Command) -> &mut Command {
    cmd.env_clear();
    cmd.envs(passthrough_env(std::env::vars_os()));
    for (k, v) in GIT_ENV_FIXED {
        cmd.env(k, v);
    }
    cmd
}

/// [`HARDENED_CONFIG`] as `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_n`/
/// `GIT_CONFIG_VALUE_n` variables, for git processes started by another
/// tool (zoekt-git-index runs `git cat-file`) where `-c` cannot be passed.
pub fn hardened_config_env() -> Vec<(String, String)> {
    let mut out = vec![(
        "GIT_CONFIG_COUNT".to_owned(),
        HARDENED_CONFIG.len().to_string(),
    )];
    for (i, c) in HARDENED_CONFIG.iter().enumerate() {
        let (k, v) = c.split_once('=').expect("key=value");
        out.push((format!("GIT_CONFIG_KEY_{i}"), k.to_owned()));
        out.push((format!("GIT_CONFIG_VALUE_{i}"), v.to_owned()));
    }
    out
}

/// A git command with the hardened configuration, a cleared environment
/// ([`scrub_env`]: only [`GIT_ENV_PASSTHROUGH`] survives; no system/global
/// config, no prompts, `LC_ALL=C`, replace refs and grafts ignored), and no
/// repository selected.
pub fn hardened_git() -> Command {
    hardened_git_at(&git_binary())
}

/// [`hardened_git`] with an explicit git binary: the same hardening, for
/// callers (the history walker) whose tests substitute a fake git that
/// hangs or floods, or a path that does not exist.
pub fn hardened_git_at(git: &Path) -> Command {
    let mut cmd = Command::new(git);
    scrub_env(&mut cmd);
    for c in HARDENED_CONFIG {
        cmd.arg("-c").arg(c);
    }
    cmd.stdin(Stdio::null());
    cmd
}

/// [`hardened_git`] bound to a bare repository (`--git-dir`, with
/// `safe.directory` scoped to it).
pub fn git_cmd(git_dir: &Path) -> Command {
    git_cmd_at(&git_binary(), git_dir)
}

/// [`git_cmd`] with an explicit git binary ([`hardened_git_at`]).
pub fn git_cmd_at(git: &Path, git_dir: &Path) -> Command {
    let mut cmd = hardened_git_at(git);
    let mut safe = std::ffi::OsString::from("safe.directory=");
    safe.push(git_dir.as_os_str());
    cmd.arg("-c").arg(safe).arg("--git-dir").arg(git_dir);
    cmd
}

/// Most bytes of output taken from a git command that is not a listing.
const MAX_OUTPUT_BYTES: u64 = 512 << 20;
/// Most entries of one tree listing, directories included where they are
/// listed. The largest public repositories have under a million files. Past
/// a bound a listing is [`Error::GitLimit`], never a short one.
pub const MAX_LISTING_ENTRIES: usize = 2_000_000;
/// Most path bytes of one tree listing.
pub const MAX_LISTING_PATH_BYTES: u64 = 256 << 20;

/// Longest record of a listing without its path: mode, type, object id and
/// size.
const MAX_RECORD_HEAD: u64 = 128;

/// Read an `ls-tree -r -l -z` stream of at most `path_bytes` and `entries`,
/// giving each entry to `each`. `Ok(false)`: it holds more, or `each` said
/// to stop.
fn read_ls_tree(
    r: impl Read,
    path_bytes: u64,
    entries: usize,
    mut each: impl FnMut(TreeEntry) -> Result<bool>,
) -> Result<bool> {
    let mut r = BufReader::with_capacity(64 << 10, r);
    let (mut left, mut n) = (path_bytes, 0usize);
    let mut rec = Vec::new();
    loop {
        rec.clear();
        // Never a longer record than the bound leaves room for.
        let most = left.saturating_add(MAX_RECORD_HEAD);
        let got = (&mut r).take(most).read_until(0, &mut rec)?;
        if got as u64 == most || (got > 0 && n == entries) {
            return Ok(false);
        }
        if got == 0 {
            return Ok(true);
        }
        if rec.pop() != Some(0) {
            return Err(Error::Git("ls-tree output truncated".into()));
        }
        if !rec.is_empty() {
            let e = parse_ls_record(&rec)?;
            let Some(rest) = left.checked_sub(e.path.len() as u64) else {
                return Ok(false);
            };
            left = rest;
            n += 1;
            if !each(e)? {
                return Ok(false);
            }
        }
    }
}

/// One entry of a recursive tree listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// Entry mode.
    pub mode: EntryMode,
    /// Object id (hex). For gitlinks this is a commit in another repo.
    pub oid: String,
    /// Blob size in bytes; `None` for gitlinks.
    pub size: Option<u64>,
    /// Raw path bytes, `/`-separated, relative to the root tree.
    pub path: Vec<u8>,
}

impl TreeEntry {
    /// The path as UTF-8, if valid.
    pub fn path_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.path).ok()
    }
}

/// A bare repository opened for reading.
#[derive(Debug, Clone)]
pub struct GitRepo {
    git_dir: PathBuf,
    algo: HashAlgo,
    limits: ChildLimits,
}

impl GitRepo {
    /// Open a bare repository and detect its object format. Its git
    /// children run under [`ChildLimits::INDEX`].
    pub fn open(git_dir: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with(git_dir, ChildLimits::INDEX)
    }

    /// [`GitRepo::open`] with other limits for its git children.
    pub fn open_with(git_dir: impl Into<PathBuf>, limits: ChildLimits) -> Result<Self> {
        let git_dir = git_dir.into();
        if !git_dir.is_dir() {
            return Err(Error::Git(format!(
                "{} is not a directory",
                git_dir.display()
            )));
        }
        let mut cmd = git_cmd(&git_dir);
        cmd.args(["rev-parse", "--is-bare-repository", "--show-object-format"]);
        let out = String::from_utf8_lossy(&run(cmd, None, limits)?).into_owned();
        let mut lines = out.lines();
        if lines.next() != Some("true") {
            return Err(Error::Git(format!(
                "{} is not a bare repository",
                git_dir.display()
            )));
        }
        let algo = lines.next().unwrap_or("sha1").parse()?;
        Ok(GitRepo {
            git_dir,
            algo,
            limits,
        })
    }

    /// The same repository with other limits for its git children.
    pub fn with_limits(self, limits: ChildLimits) -> Self {
        GitRepo { limits, ..self }
    }

    /// The repository directory.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// The object-hash algorithm.
    pub fn hash_algo(&self) -> HashAlgo {
        self.algo
    }

    /// A [`git_cmd`] for this repository.
    pub fn command(&self) -> Command {
        git_cmd(&self.git_dir)
    }

    /// Start a [`GitRepo::command`] under this repository's limits.
    pub fn spawn(&self, cmd: &mut Command) -> Result<GitChild> {
        GitChild::spawn(cmd, self.limits)
    }

    /// Run a [`GitRepo::command`] under this repository's limits, with
    /// `input` on stdin ([`child::output`]).
    pub fn output(&self, cmd: &mut Command, input: Option<Vec<u8>>) -> Result<GitOutput> {
        child::output(cmd, input, self.limits, MAX_OUTPUT_BYTES)
    }

    fn run(&self, cmd: Command) -> Result<Vec<u8>> {
        run(cmd, None, self.limits)
    }

    /// The full ref name `HEAD` points to, if it is a symbolic ref.
    pub fn head_ref(&self) -> Result<Option<String>> {
        let mut cmd = self.command();
        cmd.args(["symbolic-ref", "-q", "HEAD"]);
        match self.run(cmd) {
            Ok(out) => Ok(Some(String::from_utf8_lossy(&out).trim().to_string())),
            Err(e @ Error::GitLimit { .. }) => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// Every ref under `refs/heads/` and `refs/tags/`, peeled to its commit
    /// and root tree, sorted by name. Tags that do not peel to a commit are
    /// omitted.
    pub fn list_refs(&self) -> Result<Vec<RefEntry>> {
        let mut cmd = self.command();
        cmd.args([
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/",
            "refs/tags/",
        ]);
        let out = self.run(cmd)?;
        let names: Vec<String> = String::from_utf8_lossy(&out)
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let mut input = String::new();
        for n in &names {
            input.push_str(&format!("{n}^{{commit}}\n{n}^{{tree}}\n"));
        }
        let mut cmd = self.command();
        cmd.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
        let out = run(cmd, Some(input.into_bytes()), self.limits)?;
        let text = String::from_utf8_lossy(&out);
        let mut lines = text.lines();
        let mut refs = Vec::new();
        for name in names {
            let (c, t) = (lines.next(), lines.next());
            let parse = |l: Option<&str>, want: &str| {
                l.and_then(|l| l.split_once(' '))
                    .filter(|(_, ty)| *ty == want)
                    .map(|(oid, _)| oid.to_string())
            };
            if let (Some(commit), Some(root_tree)) = (parse(c, "commit"), parse(t, "tree")) {
                refs.push(RefEntry {
                    name,
                    commit,
                    root_tree,
                });
            }
        }
        refs.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(refs)
    }

    /// Recursive listing of a tree (or commit-ish): `git ls-tree -r -l -z
    /// --full-tree`. Entries come in git's tree order.
    pub fn ls_tree(&self, treeish: &str) -> Result<Vec<TreeEntry>> {
        self.list(treeish, false)
    }

    fn list(&self, treeish: &str, trees: bool) -> Result<Vec<TreeEntry>> {
        let mut out = Vec::new();
        self.ls_tree_each(treeish, trees, |e| {
            out.push(e);
            Ok(true)
        })?;
        Ok(out)
    }

    /// [`GitRepo::ls_tree`] (with `trees`, [`GitRepo::ls_tree_with_trees`]),
    /// each entry given to `each` as git writes it. `each` answers whether
    /// to go on: a listing it stops is [`Error::GitLimit`], as one past the
    /// bounds is.
    pub fn ls_tree_each(
        &self,
        treeish: &str,
        trees: bool,
        mut each: impl FnMut(TreeEntry) -> Result<bool>,
    ) -> Result<()> {
        let mut cmd = self.command();
        cmd.args(["ls-tree", "-r", "-l", "-z", "--full-tree"]);
        if trees {
            cmd.arg("-t");
        }
        cmd.arg(treeish).stdout(Stdio::piped());
        let child = self.spawn(&mut cmd)?;
        let out = child.take_stdout().expect("piped stdout");
        // An error of `each` is its own, not the child's.
        let mut own = None;
        let whole = read_ls_tree(out, MAX_LISTING_PATH_BYTES, MAX_LISTING_ENTRIES, |e| {
            each(e).or_else(|e| {
                own = Some(e);
                Ok(false)
            })
        })
        .map_err(|e| child.cause(e))?;
        if let Some(e) = own {
            return Err(e);
        }
        if !whole {
            return Err(child.stopped(LimitKind::Output));
        }
        let (status, stderr) = child.finish()?;
        succeeded(&cmd, status, &stderr)
    }

    /// Whether `treeish` can be listed, with its subtrees, within the
    /// bounds: [`Error::GitLimit`] if not. Nothing of the listing is kept.
    pub fn check_listing(&self, treeish: &str) -> Result<()> {
        self.ls_tree_each(treeish, true, |_| Ok(true))
    }

    /// [`GitRepo::ls_tree`] with the subtrees listed too (`-t`): each
    /// tree entry (mode [`EntryMode::Tree`], no size) comes just before its
    /// contents, and the non-tree entries are exactly those of `ls_tree`, in
    /// the same order.
    pub fn ls_tree_with_trees(&self, treeish: &str) -> Result<Vec<TreeEntry>> {
        self.list(treeish, true)
    }

    /// Start a `git cat-file --batch` reader.
    pub fn blob_reader(&self) -> Result<BlobReader> {
        BlobReader::new(self)
    }

    /// Error unless `oid` is a full lowercase hex object id of this
    /// repository's hash algorithm (so it can never be read as an option).
    fn check_oid(&self, oid: &str) -> Result<()> {
        if oid.len() == self.algo.hex_len()
            && oid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            Ok(())
        } else {
            Err(Error::Invalid(format!("bad object id {oid:?}")))
        }
    }

    /// Whether `oid` itself (not peeled) is a commit object of the mirror.
    pub fn is_commit(&self, oid: &str) -> Result<bool> {
        self.check_oid(oid)?;
        let mut cmd = self.command();
        cmd.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
        let out = run(cmd, Some(format!("{oid}\n").into_bytes()), self.limits)?;
        let line = String::from_utf8_lossy(&out);
        let line = line.trim_end();
        if line.ends_with(" missing") {
            return Ok(false);
        }
        match line.split_once(' ') {
            Some((name, ty)) => Ok(name == oid && ty == "commit"),
            None => Err(Error::Git(format!("bad cat-file output {line:?}"))),
        }
    }

    /// Which of these ids are commits of the repo ([`GitRepo::is_commit`]), by
    /// one git process for all.
    pub fn commits_among(&self, oids: &[&str]) -> Result<HashSet<String>> {
        for oid in oids {
            self.check_oid(oid)?;
        }
        if oids.is_empty() {
            return Ok(HashSet::new());
        }
        let mut cmd = self.command();
        cmd.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
        let input = (oids.join("\n") + "\n").into_bytes();
        let out = run(cmd, Some(input), self.limits)?;
        let out = String::from_utf8_lossy(&out);
        let mut found = HashSet::new();
        let mut lines = out.lines();
        for oid in oids {
            let line = lines.next().unwrap_or("");
            match line.split_once(' ') {
                Some((name, "commit")) if name == *oid => {
                    found.insert(name.to_string());
                }
                Some(_) => {}
                None => return Err(Error::Git(format!("bad cat-file output {line:?}"))),
            }
        }
        Ok(found)
    }

    /// Whether commit `a` is an ancestor of (or equal to) commit `b`
    /// (`merge-base --is-ancestor`). A git failure is an error, never
    /// "not an ancestor".
    pub fn is_ancestor(&self, a: &str, b: &str) -> Result<bool> {
        self.check_oid(a)?;
        self.check_oid(b)?;
        let mut cmd = self.command();
        cmd.args(["merge-base", "--is-ancestor", a, b]);
        let st = self.output(&mut cmd, None)?.status;
        match st.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(Error::Git(format!("git merge-base failed ({st})"))),
        }
    }

    /// How the commits `refs` and `pins` (full commit ids) relate, each by its
    /// own history of at most `max` commits. The histories are read together.
    /// Where git ends that, or it is not to be relied on
    /// ([`GitRepo::history`]), they are read in two halves, and so on down to
    /// single ones: so what is said of a commit is what its own history says,
    /// whatever others are asked about with it.
    pub fn ways_between(&self, refs: &[&str], pins: &[&str], max: usize) -> Ways {
        let all: Vec<&str> = refs.iter().chain(pins).copied().collect();
        let mut trouble = None;
        let valid = all.iter().copied().filter(|id| self.check_oid(id).is_ok());
        let there: Vec<Option<bool>> = match self.commits_among(&valid.collect::<Vec<_>>()) {
            Ok(there) => all.iter().map(|id| Some(there.contains(*id))).collect(),
            Err(_) => {
                let mut is = |id: &&str| match self.is_commit(id) {
                    Ok(is) => Some(is),
                    Err(e) => {
                        trouble.get_or_insert(e);
                        None
                    }
                };
                all.iter().map(&mut is).collect()
            }
        };
        let mut out = Ways {
            of_refs: Leads::none(refs.len(), pins.len()),
            of_pins: Leads::none(pins.len(), refs.len()),
            pins: there[refs.len()..].to_vec(),
            trouble: None,
        };
        let read: Vec<usize> = (0..all.len()).filter(|n| there[*n] == Some(true)).collect();
        let mut failed = HashSet::new();
        let mut todo: Vec<_> = std::iter::once(0..read.len()).collect();
        while let Some(part) = todo.pop() {
            let of = &read[part.clone()];
            let ids: Vec<&str> = of.iter().map(|n| all[*n]).collect();
            match self.read_history(&ids, max, &failed) {
                Ok(history) => {
                    let (r, p) = ids.split_at(of.partition_point(|n| *n < refs.len()));
                    out.of_refs.put(&of[..r.len()], 0, &history.leads(r, pins));
                    out.of_pins
                        .put(&of[r.len()..], refs.len(), &history.leads(p, refs));
                }
                Err(e) if ids.len() == 1 => {
                    // What leads to this one can only fail as well if the commits
                    // are the reason. It may still be read where git was out of
                    // time or memory, or did not start.
                    if of_the_commits(&e) {
                        failed.extend(id_bytes(ids[0]));
                    }
                    trouble.get_or_insert(e);
                }
                Err(_) => {
                    let half = part.start + part.len() / 2;
                    todo.push(half..part.end);
                    todo.push(part.start..half);
                }
            }
        }
        out.trouble = trouble.map(|e| e.to_string());
        out
    }

    /// Every commit that `tips` (full commit ids) lead to, with its parents,
    /// read by one `rev-list --parents`. A commit that the mirror does not have
    /// is a gap: it is named and leads nowhere ([`Leads::is_whole`]). An error if
    /// a commit is there and cannot be read, or if there are more than
    /// [`MAX_HISTORY`].
    ///
    /// The history has to be that of the objects themselves, so nothing else may
    /// say what the parents of a commit are: replace refs and grafts are off as
    /// for every git process here, and the commit-graph file is off too, which
    /// can name commits that the mirror no longer has.
    pub fn history(&self, tips: &[&str]) -> Result<History> {
        self.read_history(tips, MAX_HISTORY, &HashSet::new())
    }

    /// The same with at most `max` commits. It ends as soon as it meets one of
    /// `failed`, commits whose own history cannot be read.
    fn read_history(
        &self,
        tips: &[&str],
        max: usize,
        failed: &HashSet<[u8; 32]>,
    ) -> Result<History> {
        for oid in tips {
            self.check_oid(oid)?;
        }
        let mut history = History::default();
        if tips.is_empty() {
            return Ok(history);
        }
        let mut cmd = self.command();
        cmd.args(["-c", "core.commitGraph=false"])
            .args(["rev-list", "--parents", "--missing=allow-any", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let child = self.spawn(&mut cmd)?;
        // Git reads all of its input before it writes.
        let mut stdin = child.take_stdin().expect("piped stdin");
        let sent = stdin.write_all((tips.join("\n") + "\n").as_bytes());
        drop(stdin);
        let stdout = BufReader::new(child.take_stdout().expect("piped stdout"));
        history
            .read(stdout, self.algo.hex_len(), max, failed)
            .map_err(|e| match e {
                // Given up here, with git still at work.
                Error::Invalid(_) | Error::GitLimit { .. } => e,
                e => child.cause(e),
            })?;
        // Nothing of it counts unless git says that it is all.
        let (status, stderr) = child.finish()?;
        succeeded(&cmd, status, &stderr).map_err(|e| match status.code() {
            Some(_) => Error::Invalid(e.to_string()),
            None => e,
        })?;
        sent?;
        history.add_tips(tips)?;
        // Git also goes past a commit that it has and cannot make out, and it
        // takes an id for what it first met it as: a commit for no commit if
        // another one names its tree as a parent. That can depend on what is read
        // together. That the mirror has nothing by an id does not.
        if !history.unread.is_empty() {
            let gaps: HashSet<u32> = history.unread.iter().copied().collect();
            let named = history.numbers.iter().filter(|(_, n)| gaps.contains(n));
            self.has_none_of(&named.map(|(id, _)| *id).collect::<Vec<_>>())?;
        }
        Ok(history)
    }

    /// An error if the repo has an object of any type by one of `ids`.
    fn has_none_of(&self, ids: &[[u8; 32]]) -> Result<()> {
        let mut cmd = self.command();
        cmd.args(["cat-file", "--batch-check=%(objectname)"]);
        let hex = |id: &[u8; 32]| -> String {
            let id = &id[..self.algo.hex_len() / 2];
            id.iter().map(|b| format!("{b:02x}")).collect()
        };
        let input: String = ids.iter().map(|id| hex(id) + "\n").collect();
        let out = run(cmd, Some(input.into_bytes()), self.limits)?;
        let out = String::from_utf8_lossy(&out);
        let mut lines = out.lines();
        for id in ids {
            let id = hex(id);
            let none = format!("{id} missing");
            if lines.next() != Some(none.as_str()) {
                return Err(Error::Invalid(format!("commit {id} cannot be read")));
            }
        }
        Ok(())
    }

    /// Commits reachable from `tip` and not from `base`
    /// (`rev-list --count base..tip`).
    pub fn count_between(&self, base: &str, tip: &str) -> Result<u64> {
        self.check_oid(base)?;
        self.check_oid(tip)?;
        let mut cmd = self.command();
        let range = format!("{base}..{tip}");
        cmd.args(["rev-list", "--count", range.as_str(), "--"]);
        let out = self.run(cmd)?;
        String::from_utf8_lossy(&out)
            .trim()
            .parse()
            .map_err(|_| Error::Git("bad rev-list --count output".into()))
    }
}

/// Most commits of one history that is held ([`GitRepo::history`]), for the
/// memory: about 100 bytes for each.
pub const MAX_HISTORY: usize = 7_000_000;

/// Whether a history was given up for its commits, so that it always is: git
/// refused one of them, or there are too many.
fn of_the_commits(e: &Error) -> bool {
    matches!(
        e,
        Error::Invalid(_)
            | Error::GitLimit {
                kind: LimitKind::Size,
                ..
            }
    )
}

/// How some refs and pins relate ([`GitRepo::ways_between`]).
#[derive(Debug)]
pub struct Ways {
    /// Of each ref, which of the pins it leads to.
    pub of_refs: Leads,
    /// Of each pin, which of the refs it leads to.
    pub of_pins: Leads,
    /// Of each pin, whether the mirror has it as a commit; `None` if git does not
    /// say.
    pub pins: Vec<Option<bool>>,
    /// The first reason why a history could not be read, if git gave one.
    pub trouble: Option<String>,
}

/// Commits and their parents in memory ([`GitRepo::history`]), for questions
/// about many pairs of them.
#[derive(Debug, Default)]
pub struct History {
    /// The number of each commit, by its id in bytes.
    numbers: HashMap<[u8; 32], u32>,
    /// Of each commit, where its parents are in `parents`.
    of: Vec<std::ops::Range<usize>>,
    parents: Vec<u32>,
    /// The gaps: commits that are named and were not read.
    unread: Vec<u32>,
}

/// Some commits of one [`History`].
#[derive(Debug, Clone)]
pub struct CommitSet {
    has: Vec<bool>,
    len: u64,
}

impl CommitSet {
    /// How many there are.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Where some commits of a [`History`] lead ([`History::leads`]).
#[derive(Debug)]
pub struct Leads {
    /// For each of the commits a bit for each of those asked about.
    to: Vec<u64>,
    /// Words of `to` for one commit.
    words: usize,
    len: Vec<u64>,
    whole: Vec<bool>,
}

impl Leads {
    /// `from` commits of which nothing is known, for `to` others.
    fn none(from: usize, to: usize) -> Leads {
        let words = to.div_ceil(64);
        Leads {
            to: vec![0; words * from],
            words,
            len: vec![0; from],
            whole: vec![false; from],
        }
    }

    /// Puts what is known of some commits in their place: `at`, less `first`.
    fn put(&mut self, at: &[usize], first: usize, of: &Leads) {
        for (n, at) in at.iter().map(|at| at - first).enumerate() {
            let words = &of.to[n * self.words..][..self.words];
            self.to[at * self.words..][..self.words].copy_from_slice(words);
            self.len[at] = of.len[n];
            self.whole[at] = of.whole[n];
        }
    }

    /// Whether the history of the `from`th commit was read and has no gap. With a
    /// gap it can lead to more than is said here; if it was not read, nothing is
    /// said.
    pub fn is_whole(&self, from: usize) -> bool {
        self.whole[from]
    }

    /// Whether the `from`th commit leads to the `to`th of those asked about, or
    /// is it.
    pub fn has(&self, from: usize, to: usize) -> bool {
        (self.to[from * self.words + to / 64] >> (to % 64)) & 1 == 1
    }

    /// How many commits the `from`th leads to, itself among them, as far as they
    /// are known.
    pub fn len(&self, from: usize) -> u64 {
        self.len[from]
    }
}

impl History {
    /// Lines of `<commit> <parent>...`, with ids of `hex` digits. A commit that is
    /// named and has no line of its own is a gap. An error if there are more than
    /// `max`, or two parents for each, or if one of them has `failed`.
    fn read(
        &mut self,
        mut lines: impl BufRead,
        hex: usize,
        max: usize,
        failed: &HashSet<[u8; 32]>,
    ) -> Result<()> {
        let bad = || Error::Git("bad rev-list output".into());
        let id = |id: &str| id_bytes(id).filter(|_| id.len() == hex).ok_or_else(bad);
        let mut line = String::new();
        let mut read: Vec<bool> = Vec::new();
        loop {
            line.clear();
            if lines.read_line(&mut line)? == 0 {
                break;
            }
            if !line.ends_with('\n') {
                return Err(bad());
            }
            let mut ids = line.split_whitespace();
            let commit = id(ids.next().ok_or_else(bad)?)?;
            if failed.contains(&commit) {
                return Err(Error::Invalid("leads to a failed commit".into()));
            }
            let commit = self.number(commit)?;
            let from = self.parents.len();
            for p in ids {
                let p = self.number(id(p)?)?;
                self.parents.push(p);
            }
            self.of[commit as usize] = from..self.parents.len();
            read.resize(self.of.len(), false);
            read[commit as usize] = true;
            if self.of.len() > max || self.parents.len() > max.saturating_mul(2) {
                return Err(Error::GitLimit {
                    git_dir: None,
                    kind: LimitKind::Size,
                });
            }
        }
        let gaps = (0..).zip(&read).filter(|(_, read)| !**read);
        self.unread = gaps.map(|(n, _)| n).collect();
        Ok(())
    }

    /// Each of `tips` that has no line is a gap too.
    fn add_tips(&mut self, tips: &[&str]) -> Result<()> {
        for t in tips {
            let id = id_bytes(t).ok_or_else(|| Error::Git(format!("bad object id {t:?}")))?;
            let before = self.of.len();
            let n = self.number(id)?;
            if self.of.len() > before {
                self.unread.push(n);
            }
        }
        Ok(())
    }

    fn number(&mut self, id: [u8; 32]) -> Result<u32> {
        if let Some(n) = self.numbers.get(&id) {
            return Ok(*n);
        }
        let n = u32::try_from(self.of.len()).map_err(|_| Error::Git("too many commits".into()))?;
        self.numbers.insert(id, n);
        self.of.push(0..0);
        Ok(n)
    }

    fn find(&self, id: &str) -> Option<u32> {
        self.numbers.get(&id_bytes(id)?).copied()
    }

    /// Commit `id` and every commit it leads to; none if it was not read.
    pub fn ancestors(&self, id: &str) -> CommitSet {
        let mut set = CommitSet {
            has: vec![false; self.of.len()],
            len: 0,
        };
        let mut todo: Vec<u32> = self.find(id).into_iter().collect();
        while let Some(n) = todo.pop() {
            if !std::mem::replace(&mut set.has[n as usize], true) {
                set.len += 1;
                todo.extend(&self.parents[self.of[n as usize].clone()]);
            }
        }
        set
    }

    /// Whether `set` has commit `id`.
    pub fn has(&self, set: &CommitSet, id: &str) -> bool {
        self.find(id).is_some_and(|n| set.has[n as usize])
    }

    /// The commits, each before those it leads to.
    fn order(&self) -> Vec<u32> {
        let mut children = vec![0u32; self.of.len()];
        for p in &self.parents {
            children[*p as usize] += 1;
        }
        let mut order: Vec<u32> = (0..children.len() as u32)
            .filter(|n| children[*n as usize] == 0)
            .collect();
        let mut at = 0;
        while let Some(&n) = order.get(at) {
            at += 1;
            for &p in &self.parents[self.of[n as usize].clone()] {
                children[p as usize] -= 1;
                if children[p as usize] == 0 {
                    order.push(p);
                }
            }
        }
        order
    }

    /// For each of `from`: which of `to` it leads to, and how many commits. The
    /// history is gone through once for 64 of `from`, so that many refs cost
    /// little.
    pub fn leads(&self, from: &[&str], to: &[&str]) -> Leads {
        let words = to.len().div_ceil(64);
        let mut out = Leads {
            to: vec![0; words * from.len()],
            words,
            len: Vec::with_capacity(from.len()),
            whole: Vec::with_capacity(from.len()),
        };
        if from.is_empty() {
            return out;
        }
        let to: Vec<Option<u32>> = to.iter().map(|id| self.find(id)).collect();
        let order = self.order();
        // Of each commit, which of the 64 lead to it.
        let mut by = vec![0u64; self.of.len()];
        for (block, from) in from.chunks(64).enumerate() {
            by.fill(0);
            for (bit, id) in from.iter().enumerate() {
                if let Some(n) = self.find(id) {
                    by[n as usize] |= 1 << bit;
                }
            }
            let mut len = [0u64; 64];
            for &n in &order {
                let bits = by[n as usize];
                if bits == 0 {
                    continue;
                }
                for (bit, len) in len.iter_mut().enumerate() {
                    *len += (bits >> bit) & 1;
                }
                for &p in &self.parents[self.of[n as usize].clone()] {
                    by[p as usize] |= bits;
                }
            }
            out.len.extend(&len[..from.len()]);
            let gaps = self
                .unread
                .iter()
                .fold(0u64, |all, n| all | by[*n as usize]);
            let whole =
                |(bit, id): (usize, &&str)| self.find(id).is_some() && (gaps >> bit) & 1 == 0;
            out.whole.extend(from.iter().enumerate().map(whole));
            for (n, id) in to.iter().enumerate() {
                let mut bits = id.map_or(0, |id| by[id as usize]);
                while bits != 0 {
                    let one = block * 64 + bits.trailing_zeros() as usize;
                    out.to[one * words + n / 64] |= 1 << (n % 64);
                    bits &= bits - 1;
                }
            }
        }
        out
    }
}

/// A full object id in bytes, a shorter one with zeros behind it.
fn id_bytes(id: &str) -> Option<[u8; 32]> {
    let mut out = [0; 32];
    if id.len() % 2 != 0 || id.len() > 64 {
        return None;
    }
    for (to, two) in out.iter_mut().zip(id.as_bytes().chunks(2)) {
        *to = u8::from_str_radix(std::str::from_utf8(two).ok()?, 16).ok()?;
    }
    Some(out)
}

fn run(mut cmd: Command, input: Option<Vec<u8>>, limits: ChildLimits) -> Result<Vec<u8>> {
    let out = child::output(&mut cmd, input, limits, MAX_OUTPUT_BYTES)?;
    succeeded(&cmd, out.status, &out.stderr)?;
    Ok(out.stdout)
}

/// An error unless git exited with success.
fn succeeded(cmd: &Command, status: std::process::ExitStatus, stderr: &[u8]) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    let args: Vec<_> = cmd.get_args().map(OsStr::to_string_lossy).collect();
    Err(Error::Git(format!(
        "git {} failed ({status}): {}",
        args.join(" "),
        String::from_utf8_lossy(stderr).trim()
    )))
}

/// Parse `git ls-tree -r -l -z` output:
/// `<mode> SP <type> SP <oid> SP+ <size|-> TAB <path> NUL`.
pub fn parse_ls_tree(out: &[u8]) -> Result<Vec<TreeEntry>> {
    out.split(|&b| b == 0)
        .filter(|r| !r.is_empty())
        .map(parse_ls_record)
        .collect()
}

/// One record of [`parse_ls_tree`], without its NUL.
fn parse_ls_record(rec: &[u8]) -> Result<TreeEntry> {
    let bad = || {
        Error::Git(format!(
            "bad ls-tree record {:?}",
            String::from_utf8_lossy(&rec[..rec.len().min(200)])
        ))
    };
    let tab = rec.iter().position(|&b| b == b'\t').ok_or_else(bad)?;
    let meta = std::str::from_utf8(&rec[..tab]).map_err(|_| bad())?;
    let mut f = meta.split_ascii_whitespace();
    let (Some(mode), Some(_ty), Some(oid), Some(size)) = (f.next(), f.next(), f.next(), f.next())
    else {
        return Err(bad());
    };
    Ok(TreeEntry {
        mode: EntryMode::from_octal(mode).ok_or_else(bad)?,
        oid: oid.to_string(),
        size: if size == "-" {
            None
        } else {
            Some(size.parse().map_err(|_| bad())?)
        },
        path: rec[tab + 1..].to_vec(),
    })
}

/// A blob read with a size bound ([`BlobReader::read_bounded`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bounded {
    /// The whole blob.
    Content(Vec<u8>),
    /// The blob's size, over the bound; its bytes were not kept.
    TooLarge(u64),
}

/// A long-lived `git cat-file --batch` process for reading blobs.
#[derive(Debug)]
pub struct BlobReader {
    child: GitChild,
    time: std::time::Duration,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    algo: HashAlgo,
}

impl BlobReader {
    fn new(repo: &GitRepo) -> Result<Self> {
        let mut cmd = repo.command();
        cmd.args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let child = repo.spawn(&mut cmd)?;
        // The deadline runs during a read only.
        child.disarm();
        let stdin = BufWriter::new(child.take_stdin().expect("piped stdin"));
        let stdout = BufReader::new(child.take_stdout().expect("piped stdout"));
        Ok(BlobReader {
            child,
            time: repo.limits.time,
            stdin,
            stdout,
            algo: repo.algo,
        })
    }

    /// Read a blob by hex oid. Returns `Ok(None)` if the object is missing;
    /// errors if it exists but is not a blob.
    pub fn read(&mut self, oid: &str) -> Result<Option<Vec<u8>>> {
        match self.read_bounded(oid, u64::MAX)? {
            None => Ok(None),
            Some(Bounded::Content(c)) => Ok(Some(c)),
            Some(Bounded::TooLarge(_)) => unreachable!("no blob is larger than u64::MAX"),
        }
    }

    /// [`BlobReader::read`], but a blob larger than `max` bytes is not held
    /// in memory: its bytes are drained and only its size is returned
    /// (repository content is untrusted; the content cap is also the bound
    /// on what one blob may cost).
    pub fn read_bounded(&mut self, oid: &str, max: u64) -> Result<Option<Bounded>> {
        self.timed(|r| r.read_bounded_now(oid, max, "blob"))
    }

    /// [`BlobReader::read_bounded`] for a raw tree object.
    pub(crate) fn read_tree(&mut self, oid: &str, max: u64) -> Result<Option<Bounded>> {
        self.timed(|r| r.read_bounded_now(oid, max, "tree"))
    }

    /// Mode and object id of the entry at `path` below the tree `root`
    /// (`None`: there is none), reading only the directories on the way.
    pub fn find_in_tree(&mut self, root: &str, path: &[u8]) -> Result<Option<(EntryMode, String)>> {
        let mut at = (EntryMode::Tree, root.to_owned());
        for name in path.split(|&b| b == b'/') {
            if at.0 != EntryMode::Tree {
                return Ok(None);
            }
            let raw = match self.read_tree(&at.1, size::TREE_BYTES as u64)? {
                Some(Bounded::Content(raw)) => raw,
                Some(Bounded::TooLarge(_)) => return Err(self.child.stopped(LimitKind::Output)),
                None => return Err(Error::Git(format!("missing tree {}", at.1))),
            };
            match size::find_entry(&raw, name, self.algo.hex_len() / 2)? {
                Some(e) => at = e,
                None => return Ok(None),
            }
        }
        Ok(Some(at))
    }

    /// [`BlobReader::read_tree`] of several, asked for together. Few enough
    /// that git takes all their ids before it has to be read from.
    pub(crate) fn read_trees(&mut self, oids: &[&str], max: u64) -> Result<Vec<Option<Bounded>>> {
        self.timed(|r| {
            for oid in oids {
                r.ask(oid)?;
            }
            r.stdin.flush()?;
            oids.iter().map(|o| r.answer(o, max, "tree")).collect()
        })
    }

    /// One read under the deadline; a failure is the limit that ended git,
    /// if one did.
    fn timed<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.child.arm(self.time);
        let r = read(self);
        self.child.disarm();
        r.map_err(|e| match e {
            Error::Invalid(_) => e,
            e => self.child.cause(e),
        })
    }

    fn read_bounded_now(&mut self, oid: &str, max: u64, want: &str) -> Result<Option<Bounded>> {
        self.ask(oid)?;
        self.stdin.flush()?;
        self.answer(oid, max, want)
    }

    fn ask(&mut self, oid: &str) -> Result<()> {
        if oid.len() != self.algo.hex_len() || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Invalid(format!("bad object id {oid:?}")));
        }
        Ok(writeln!(self.stdin, "{oid}")?)
    }

    fn answer(&mut self, oid: &str, max: u64, want: &str) -> Result<Option<Bounded>> {
        let mut header = String::new();
        self.stdout.read_line(&mut header)?;
        let header = header.trim_end();
        if header.ends_with(" missing") {
            return Ok(None);
        }
        let mut f = header.split(' ');
        let (Some(_), Some(ty), Some(size)) = (f.next(), f.next(), f.next()) else {
            return Err(Error::Git(format!("bad cat-file header {header:?}")));
        };
        let size: u64 = size
            .parse()
            .map_err(|_| Error::Git(format!("bad cat-file header {header:?}")))?;
        if size > max {
            let n = std::io::copy(&mut (&mut self.stdout).take(size + 1), &mut std::io::sink())?;
            if n != size + 1 {
                return Err(Error::Git("cat-file output truncated".into()));
            }
            if ty != want {
                return Err(Error::Git(format!("{oid} is a {ty}, not a {want}")));
            }
            return Ok(Some(Bounded::TooLarge(size)));
        }
        let size = usize::try_from(size)
            .map_err(|_| Error::Git(format!("bad cat-file header {header:?}")))?;
        let mut buf = vec![0u8; size + 1];
        self.stdout.read_exact(&mut buf)?;
        if buf.pop() != Some(b'\n') {
            return Err(Error::Git("cat-file output not newline-terminated".into()));
        }
        if ty != want {
            return Err(Error::Git(format!("{oid} is a {ty}, not a {want}")));
        }
        Ok(Some(Bounded::Content(buf)))
    }

    /// The size of blob `oid` and its first `n` bytes (fewer if it is
    /// shorter); the rest is drained, never held. `Ok(None)` if missing.
    /// Classification needs only a prefix
    /// ([`crate::SkipRules::content_probe_len`]): a probe costs `n` bytes of
    /// memory whatever the blob's size.
    pub fn read_prefix(&mut self, oid: &str, n: usize) -> Result<Option<(u64, Vec<u8>)>> {
        self.timed(|r| r.read_prefix_now(oid, n))
    }

    fn read_prefix_now(&mut self, oid: &str, n: usize) -> Result<Option<(u64, Vec<u8>)>> {
        if oid.len() != self.algo.hex_len() || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Invalid(format!("bad object id {oid:?}")));
        }
        writeln!(self.stdin, "{oid}")?;
        self.stdin.flush()?;
        let mut header = String::new();
        self.stdout.read_line(&mut header)?;
        let header = header.trim_end();
        if header.ends_with(" missing") {
            return Ok(None);
        }
        let mut f = header.split(' ');
        let (Some(_), Some(ty), Some(size)) = (f.next(), f.next(), f.next()) else {
            return Err(Error::Git(format!("bad cat-file header {header:?}")));
        };
        let size: u64 = size
            .parse()
            .map_err(|_| Error::Git(format!("bad cat-file header {header:?}")))?;
        let keep = size.min(n as u64);
        let mut buf = vec![0u8; keep as usize];
        self.stdout.read_exact(&mut buf)?;
        // The rest of the object and its terminating newline.
        let rest = size - keep + 1;
        let mut tail = Vec::new();
        let drained = std::io::copy(&mut (&mut self.stdout).take(rest - 1), &mut std::io::sink())?;
        (&mut self.stdout).take(1).read_to_end(&mut tail)?;
        if drained != rest - 1 || tail != b"\n" {
            return Err(Error::Git("cat-file output truncated".into()));
        }
        if ty != "blob" {
            return Err(Error::Git(format!("{oid} is a {ty}, not a blob")));
        }
        Ok(Some((size, buf)))
    }

    /// [`BlobReader::read_bounded`] by key.
    pub fn read_key_bounded(&mut self, key: &BlobKey, max: u64) -> Result<Option<Bounded>> {
        if key.algo() != self.algo {
            return Err(Error::Invalid(format!(
                "{key} does not match repository hash {}",
                self.algo
            )));
        }
        self.read_bounded(key.oid(), max)
    }

    /// Read a blob by key.
    pub fn read_key(&mut self, key: &BlobKey) -> Result<Option<Vec<u8>>> {
        if key.algo() != self.algo {
            return Err(Error::Invalid(format!(
                "{key} does not match repository hash {}",
                self.algo
            )));
        }
        self.read(key.oid())
    }
}

impl Drop for BlobReader {
    fn drop(&mut self) {
        let _ = self.stdin.flush();
        self.child.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every pair of a history with merges, two roots and a commit off the
    /// others, against git's own answers; then the same history cut short.
    #[test]
    fn a_history_read_once_says_what_git_says_of_each_pair() {
        let d = tempfile::tempdir().unwrap();
        let mut init = hardened_git();
        init.args(["init", "-q", "--bare"]).arg(d.path());
        assert!(init.status().unwrap().success());
        let repo = GitRepo::open(d.path()).unwrap();
        let put = |kind: &str, text: &str| {
            let mut cmd = repo.command();
            cmd.args(["hash-object", "-t", kind, "-w", "--stdin"]);
            let input = Some(text.as_bytes().to_vec());
            let out = run(cmd, input, ChildLimits::INDEX).unwrap();
            String::from_utf8(out).unwrap().trim().to_string()
        };
        let tree = put("tree", "");
        let commit = |n: usize, parents: &[&str]| {
            let up: String = parents.iter().map(|p| format!("parent {p}\n")).collect();
            let who = format!("t <t@example.test> {n} +0000");
            put(
                "commit",
                &format!("tree {tree}\n{up}author {who}\ncommitter {who}\n\nc{n}\n"),
            )
        };
        let mut all: Vec<String> = Vec::new();
        for n in 0..30usize {
            let parents: Vec<&str> = match n {
                0 | 7 => vec![],
                _ if n % 5 == 0 => vec![all[n - 1].as_str(), all[n / 2].as_str()],
                _ if n % 3 == 0 => vec![all[n - 3].as_str()],
                _ => vec![all[n - 1].as_str()],
            };
            all.push(commit(n, &parents));
        }
        let tips: Vec<&str> = all.iter().map(String::as_str).collect();
        let every_pair = || {
            let history = repo.history(&tips).unwrap();
            // More than 64, which are gone through together.
            let from = tips.repeat(3);
            let leads = history.leads(&from, &from);
            for (n, a) in from.iter().enumerate() {
                let up = history.ancestors(a);
                assert_eq!((leads.len(n), leads.is_whole(n)), (up.len(), true), "{a}");
                for (m, b) in from.iter().enumerate() {
                    assert_eq!(leads.has(n, m), history.has(&up, b), "{b} {a}");
                }
            }
            let mut related = 0;
            for a in &tips {
                let up = history.ancestors(a);
                for b in &tips {
                    let is = repo.is_ancestor(b, a).unwrap();
                    assert_eq!(history.has(&up, b), is, "{b} {a}");
                    if is {
                        related += 1;
                        let between = up.len() - history.ancestors(b).len();
                        assert_eq!(between, repo.count_between(b, a).unwrap(), "{b}..{a}");
                    }
                }
            }
            related
        };
        let whole = every_pair();
        // A replacement is not looked at, here as in the pairs.
        let replace = format!("refs/replace/{}", tips[12]);
        let mut cmd = repo.command();
        cmd.args(["update-ref", &replace, tips[1]]);
        repo.run(cmd).unwrap();
        assert_eq!(every_pair(), whole);
        let absent = "ab".repeat(20);
        let history = repo.history(&tips[..3]).unwrap();
        assert!(history.ancestors(&absent).is_empty());
        assert!(!history.has(&history.ancestors(tips[2]), &absent));
        // In a shallow mirror the history ends where it does for git.
        std::fs::write(d.path().join("shallow"), format!("{}\n", tips[13])).unwrap();
        assert!(every_pair() < whole);
        // A parent that is not there is a gap, not a shorter history.
        let above = commit(40, &[&commit(39, &[&absent])]);
        let leads = repo
            .history(&[&above])
            .unwrap()
            .leads(&[&above], &[&absent]);
        assert!(!leads.is_whole(0) && leads.has(0, 0));
        assert!(repo.history(&["--all"]).is_err());
        assert!(repo.history(&[]).is_ok());
    }

    /// What is said of a commit is what its own history says, whatever others are
    /// asked about with it: some with a gap, some that git cannot read, some with
    /// too many commits, and some that use an id as another kind of object.
    #[test]
    fn a_history_that_cannot_be_read_changes_no_other() {
        let d = tempfile::tempdir().unwrap();
        let mut init = hardened_git();
        init.args(["init", "-q", "--bare"]).arg(d.path());
        assert!(init.status().unwrap().success());
        let repo = GitRepo::open(d.path()).unwrap();
        let put = |args: &[&str], text: &str| {
            let mut cmd = repo.command();
            cmd.args(args);
            let out = run(cmd, Some(text.into()), ChildLimits::INDEX).unwrap();
            String::from_utf8(out).unwrap().trim().to_string()
        };
        // `head` is what stands before the author.
        let raw = |head: &str, n: usize| {
            let who = format!("t <t@example.test> {n} +0000");
            let args = [
                "hash-object",
                "-t",
                "commit",
                "-w",
                "--literally",
                "--stdin",
            ];
            put(
                &args,
                &format!("{head}author {who}\ncommitter {who}\n\nx\n"),
            )
        };
        let blob = put(&["hash-object", "-w", "--stdin"], "x");
        let trees = ["f", "g"].map(|f| put(&["mktree"], &format!("100644 blob {blob}\t{f}\n")));
        let commit = |tree: &str, n: usize, parents: &[&str]| {
            let up: String = parents.iter().map(|p| format!("parent {p}\n")).collect();
            raw(&format!("tree {tree}\n{up}"), n)
        };
        let tree = trees[0].as_str();
        let row = |from: usize, len: usize, first: &[&str]| {
            let mut row = vec![commit(tree, from, first)];
            for n in 1..len {
                row.push(commit(tree, from + n, &[&row[n - 1]]));
            }
            row
        };
        let absent = "ab".repeat(20);
        let (a, b) = (row(100, 10, &[]), row(200, 10, &[]));
        let long = row(300, 14, &[&a[1]]);
        let torn = row(400, 6, &[&absent]);
        let mixed = commit(tree, 500, &[&torn[5], &a[3]]);
        // Odd, and git reads them.
        let odd = raw(&format!("tree {tree}\nparent {}\npx y\n", a[2]), 501);
        let odd = commit(tree, 502, &[&odd]);
        let capital = commit(tree, 503, &[&a[4].to_uppercase()]);
        // A usual commit, and one that names its tree as a parent.
        let usual = commit(&trees[1], 504, &[&a[5]]);
        let crossed = commit(tree, 505, &[&a[5], &trees[1]]);
        // What is no commit in truth, and what is no object.
        let broken = commit(tree, 506, &[&raw("tree zz\n", 507)]);
        let cut_short = commit(tree, 508, &[&a[1]]);
        let on_cut = commit(tree, 509, &[&cut_short]);
        let (dir, file) = cut_short.split_at(2);
        let file = d.path().join("objects").join(dir).join(file);
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, "no object").unwrap();

        // What git says of each when it is asked for this one alone.
        let alone = |ids: &[&str], max: usize| -> HashMap<String, Option<History>> {
            let own = |id: &&str| {
                let there = repo.is_commit(id).unwrap_or(false);
                let own = repo.read_history(&[*id], max, &HashSet::new());
                (id.to_string(), own.ok().filter(|_| there))
            };
            ids.iter().map(own).collect()
        };
        // For each of `refs` and `pins`, whether its history is whole and how many
        // commits it has, which has to be the same as alone.
        let whole = |own: &HashMap<String, Option<History>>, refs: &[&str], pins: &[&str], max| {
            let ways = repo.ways_between(refs, pins, max);
            let mut whole = Vec::new();
            for (leads, from, to) in [(&ways.of_refs, refs, pins), (&ways.of_pins, pins, refs)] {
                for (n, id) in from.iter().enumerate() {
                    let up = own[*id].as_ref().map(|h| (h, h.ancestors(id)));
                    let len = up.as_ref().map_or(0, |(_, up)| up.len());
                    let no_gap = up.as_ref().is_some_and(|(h, _)| h.unread.is_empty());
                    let said = (leads.is_whole(n), leads.len(n));
                    assert_eq!(said, (no_gap, len), "{id} in {refs:?} {pins:?} {max}");
                    for (m, t) in to.iter().enumerate() {
                        let has = up.as_ref().is_some_and(|(h, up)| h.has(up, t));
                        assert_eq!(leads.has(n, m), has, "{id} {t} {max}");
                    }
                    whole.push(said);
                }
            }
            whole
        };
        let all: [(&str, (bool, u64)); 17] = [
            (&a[9], (true, 10)),
            (&b[9], (true, 10)),
            (&a[3], (true, 4)),
            (&long[13], (true, 16)),
            (&torn[5], (false, 7)),
            (&torn[1], (false, 3)),
            (&mixed, (false, 12)),
            (&odd, (true, 5)),
            (&capital, (true, 6)),
            (&usual, (true, 7)),
            (&crossed, (false, 0)),
            (&broken, (false, 0)),
            (&on_cut, (false, 0)),
            (&cut_short, (false, 0)),
            (&absent, (false, 0)),
            (tree, (false, 0)),
            ("zz", (false, 0)),
        ];
        let ids = all.map(|(id, _)| id);
        let own = alone(&ids, MAX_HISTORY);
        for (id, said) in all {
            for other in ids {
                let two = whole(&own, &[id], &[other], MAX_HISTORY);
                assert_eq!(two[0], said, "{id} {other}");
            }
        }
        let said = all.map(|(_, said)| said);
        let mut back = ids;
        back.reverse();
        assert_eq!(whole(&own, &ids, &back, MAX_HISTORY)[..ids.len()], said);
        assert_eq!(whole(&own, &back, &ids, MAX_HISTORY)[ids.len()..], said);
        // Together they are over the bound; alone one is, or none.
        for max in [12, 20] {
            let mut said = said;
            if max == 12 {
                said[3] = (false, 0);
            }
            let own = alone(&ids, max);
            assert_eq!(whole(&own, &ids, &back, max)[..ids.len()], said);
            assert_eq!(whole(&own, &back, &ids, max)[ids.len()..], said);
        }

        // Which failures are those of the commits, and so of all that lead to them.
        let failure = |id: &str, max: usize| {
            let own = repo.read_history(&[id], max, &HashSet::new());
            own.unwrap_err()
        };
        for (id, max) in [
            (&crossed, MAX_HISTORY),
            (&broken, MAX_HISTORY),
            (&on_cut, MAX_HISTORY),
            (&long[13], 12),
        ] {
            assert!(of_the_commits(&failure(id, max)), "{id}");
        }
        for kind in [LimitKind::Time, LimitKind::Memory] {
            let git_dir = None;
            assert!(!of_the_commits(&Error::GitLimit { git_dir, kind }));
        }
        assert!(!of_the_commits(&Error::Git("spawn git".into())));

        // The commit-graph file still has a commit that is gone.
        let mut cmd = repo.command();
        cmd.args(["update-ref", "refs/heads/main", &b[9]]);
        repo.run(cmd).unwrap();
        let mut cmd = repo.command();
        cmd.args(["commit-graph", "write", "--reachable"]);
        repo.run(cmd).unwrap();
        assert!(d.path().join("objects/info/commit-graph").is_file());
        let (dir, file) = b[4].split_at(2);
        std::fs::remove_file(d.path().join("objects").join(dir).join(file)).unwrap();
        let two = [b[9].as_str(), &b[3]];
        let two = whole(&alone(&two, MAX_HISTORY), &two, &[], MAX_HISTORY);
        assert_eq!(two, [(false, 6), (true, 4)]);
    }

    /// Output that ends early is an error or has a gap, wherever it ends.
    #[test]
    fn a_history_that_ends_early_is_none() {
        let id = |n: u8| format!("{n:02x}").repeat(20);
        let (a, b, c) = (id(1), id(2), id(3));
        let text = format!("{a} {b} {c}\n{b} {c}\n{c}\n");
        let none = HashSet::new();
        let read = |text: &str| {
            let mut history = History::default();
            let read = history.read(text.as_bytes(), 40, 3, &none);
            read.is_ok() && history.unread.is_empty()
        };
        for end in 1..text.len() {
            assert!(!read(&text[..end]), "ends at {end}");
        }
        assert!(read(&text));
        let of = |max: usize, failed: &str| {
            let failed = HashSet::from([id_bytes(failed).unwrap()]);
            History::default().read(text.as_bytes(), 40, max, &failed)
        };
        assert!(of(3, &id(4)).is_ok());
        assert!(of(3, &c).is_err());
        assert!(of(2, &id(4)).is_err());
        // What came is whole by itself, and yet a commit asked for is not there.
        let mut history = History::default();
        history.read(text.as_bytes(), 40, 3, &none).unwrap();
        history.add_tips(&[&b, &a]).unwrap();
        assert!(history.unread.is_empty());
        history.add_tips(&[&a, &id(4), &id(4)]).unwrap();
        assert_eq!(history.unread, [3]);
        assert!(!history.leads(&[&id(4)], &[]).is_whole(0));
    }

    /// R160: the first executable `git` in an absolute `PATH` entry;
    /// relative and empty entries, directories named `git`, and files
    /// without an execute bit are passed over; a link is returned as
    /// found.
    #[test]
    fn git_on_path_takes_the_first_absolute_executable() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let mk = |sub: &str, mode: u32| {
            let dir = d.path().join(sub);
            std::fs::create_dir_all(&dir).unwrap();
            let g = dir.join("git");
            std::fs::write(&g, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&g, std::fs::Permissions::from_mode(mode)).unwrap();
            dir
        };
        let noexec = mk("noexec", 0o644);
        let isdir = d.path().join("isdir");
        std::fs::create_dir_all(isdir.join("git")).unwrap();
        let good = mk("good", 0o755);
        let later = mk("later", 0o755);
        let path = std::env::join_paths([
            Path::new(""),
            Path::new("good"),
            &noexec,
            &isdir,
            d.path().join("absent").as_path(),
            &good,
            &later,
        ])
        .unwrap();
        assert_eq!(git_on_path(&path), Some(good.join("git")));
        // A relative entry naming the good directory is never taken, nor
        // an empty one. `up` is relative but resolves, from the working
        // directory, to the good git: kept, it would be found.
        assert_eq!(git_on_path(OsStr::new(":good:.:")), None);
        let cwd = std::env::current_dir().unwrap();
        let up: PathBuf = cwd
            .components()
            .skip(1)
            .map(|_| Path::new(".."))
            .chain(good.strip_prefix("/"))
            .collect();
        assert!(up.is_relative() && up.join("git").is_file(), "{up:?}");
        assert_eq!(git_on_path(up.as_os_str()), None, "a relative entry");
        let p = std::env::join_paths([up.as_path(), later.as_path()]).unwrap();
        assert_eq!(git_on_path(&p), Some(later.join("git")));
        assert_eq!(git_on_path(OsStr::new("")), None);
        let link = d.path().join("link");
        std::fs::create_dir_all(&link).unwrap();
        std::os::unix::fs::symlink(good.join("git"), link.join("git")).unwrap();
        assert_eq!(
            git_on_path(link.as_os_str()),
            Some(link.join("git")),
            "a link is returned as found"
        );
        std::fs::remove_file(good.join("git")).unwrap();
        assert_eq!(git_on_path(link.as_os_str()), None, "a dangling link");
    }

    /// A tree whose listing is long: ten entries for one shared subtree at
    /// each of `levels` levels.
    fn nested(git_dir: &Path, levels: usize) -> String {
        let run = |args: &[&str], input: &str| {
            let input = input.as_bytes().to_vec();
            let out = run(
                {
                    let mut c = git_cmd(git_dir);
                    c.args(args);
                    c
                },
                Some(input),
                ChildLimits::INDEX,
            )
            .unwrap();
            String::from_utf8(out).unwrap().trim().to_owned()
        };
        run(&["init", "-q", "--bare"], "");
        let blob = run(&["hash-object", "-w", "--stdin"], "x\n");
        let mut t = run(&["mktree"], &format!("100644 blob {blob}\tf\n"));
        for _ in 0..levels {
            let list: String = (0..10)
                .map(|i| format!("040000 tree {t}\td{i}\n"))
                .collect();
            t = run(&["mktree"], &list);
        }
        t
    }

    /// A listing that passes a bound is an error that names the
    /// repository, never a shorter listing.
    #[test]
    fn a_listing_over_its_bounds_is_a_limit_never_a_short_listing() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("r.git");
        let tree = nested(&dir, 3);
        let repo = GitRepo::open(&dir).unwrap();
        assert_eq!(repo.ls_tree(&tree).unwrap().len(), 1000);
        assert_eq!(repo.ls_tree_with_trees(&tree).unwrap().len(), 2110);
        repo.check_listing(&tree).unwrap();

        let list = |bytes, entries| {
            let mut cmd = repo.command();
            cmd.args(["ls-tree", "-r", "-l", "-z", &tree]);
            let out = run(cmd, None, ChildLimits::INDEX).unwrap();
            let (mut n, mut size) = (0, 0);
            let whole = read_ls_tree(&out[..], bytes, entries, |e| {
                (n, size) = (n + 1, size + e.path.len() as u64);
                Ok(true)
            })
            .unwrap();
            (whole, n, size)
        };
        let (_, _, size) = list(1 << 40, usize::MAX);
        assert_eq!(list(size, 1000), (true, 1000, size));
        assert!(!list(size - 1, 1000).0);
        assert!(!list(size, 999).0);

        // Time: the deadline of a repository opened with none left.
        let none = ChildLimits {
            time: std::time::Duration::ZERO,
            ..ChildLimits::INDEX
        };
        let repo = repo.with_limits(none);
        match repo.check_listing(&tree) {
            Err(Error::GitLimit { git_dir, kind }) => {
                assert_eq!(git_dir.as_deref(), Some(dir.as_path()));
                assert_eq!(kind, LimitKind::Time);
            }
            other => panic!("{other:?}"),
        }
    }

    /// A reader whose git runs out of memory says so, not that the object
    /// is missing or malformed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_blob_git_cannot_hold_is_a_limit() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("r.git");
        nested(&dir, 0);
        let git = |args: &[&str], input: Vec<u8>| {
            let mut cmd = git_cmd(&dir);
            cmd.args(args);
            let out = run(cmd, Some(input), ChildLimits::INDEX).unwrap();
            String::from_utf8(out).unwrap().trim().to_owned()
        };
        // Packed as a difference from a like one, so git holds both.
        let pair = [0u8, 1].map(|last| {
            let mut b = vec![0; 40 << 20];
            b.push(last);
            git(&["hash-object", "-w", "--stdin"], b)
        });
        let pack = dir.join("objects/pack/pack");
        let ids = (pair.join("\n") + "\n").into_bytes();
        git(&["pack-objects", "-q", pack.to_str().unwrap()], ids);
        git(&["prune-packed", "-q"], Vec::new());
        let limits = ChildLimits {
            memory: 32 << 20,
            ..ChildLimits::INDEX
        };
        let repo = GitRepo::open_with(&dir, limits).unwrap();
        let stopped =
            pair.iter().filter(
                |id| match repo.blob_reader().unwrap().read_bounded(id, 10) {
                    Err(Error::GitLimit { kind, .. }) => kind == LimitKind::Memory,
                    Ok(Some(Bounded::TooLarge(_))) => false,
                    other => panic!("{other:?}"),
                },
            );
        assert!(stopped.count() > 0);
    }

    /// A read of a blob has a deadline too. Git is stopped before it is
    /// asked, so it cannot answer in time on any machine.
    #[test]
    fn a_blob_that_takes_too_long_is_a_limit() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("r.git");
        nested(&dir, 0);
        let mut cmd = git_cmd(&dir);
        cmd.args(["hash-object", "-w", "--stdin"]);
        let out = run(cmd, Some(b"x\n".to_vec()), ChildLimits::INDEX).unwrap();
        let id = String::from_utf8(out).unwrap().trim().to_owned();
        let limits = ChildLimits {
            time: std::time::Duration::from_millis(100),
            ..ChildLimits::INDEX
        };
        let repo = GitRepo::open(&dir).unwrap().with_limits(limits);
        let mut reader = repo.blob_reader().unwrap();
        reader.child.suspend();
        match reader.read(&id) {
            Err(Error::GitLimit { kind, .. }) => assert_eq!(kind, LimitKind::Time),
            other => panic!("{:?}", other.map(|b| b.map(|b| b.len()))),
        }
    }

    #[test]
    fn only_allowlisted_variables_pass_through() {
        let env = [
            ("PATH", "/usr/bin"),
            ("HOME", "/h"),
            ("GIT_ALLOW_PROTOCOL", "file"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "protocol.file.allow"),
            ("GIT_CONFIG_VALUE_0", "always"),
            ("GIT_CONFIG_PARAMETERS", "'protocol.file.allow'='always'"),
            ("GIT_PROXY_COMMAND", "/tmp/x"),
            ("GIT_SSH_COMMAND", "/tmp/x"),
            ("GIT_EXEC_PATH", "/tmp"),
            ("GIT_ASKPASS", "/tmp/x"),
            ("GIT_DIR", "/elsewhere"),
            ("https_proxy", "http://proxy:3128"),
        ];
        let kept: Vec<&str> = passthrough_env(env).into_iter().map(|(k, _)| k).collect();
        assert_eq!(kept, vec!["PATH", "HOME", "https_proxy"]);
        let mut cmd = hardened_git();
        cmd.env("GIT_AUTHOR_NAME", "t");
        let set: Vec<String> = cmd
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(set.contains(&"GIT_CONFIG_GLOBAL".to_owned()));
        assert!(set.contains(&"GIT_AUTHOR_NAME".to_owned()));
        let cfg = hardened_config_env();
        assert_eq!(
            cfg[0],
            ("GIT_CONFIG_COUNT".into(), HARDENED_CONFIG.len().to_string())
        );
        assert!(cfg.contains(&("GIT_CONFIG_KEY_0".into(), "core.hooksPath".into())));
        assert!(cfg.contains(&("GIT_CONFIG_VALUE_0".into(), "/dev/null".into())));
    }

    #[test]
    fn parse_ls_tree_records() {
        let out = b"100644 blob e69de29bb2d1d6434b8b29ae775ad8c2e48c5391       0\tempty.txt\0\
160000 commit 1111111111111111111111111111111111111111       -\tvendor/sub\0\
120000 blob 2222222222222222222222222222222222222222       5\tdir/a b\tc\0";
        let e = parse_ls_tree(out).unwrap();
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].size, Some(0));
        assert_eq!(e[1].mode, EntryMode::Gitlink);
        assert_eq!(e[1].size, None);
        assert_eq!(e[2].path, b"dir/a b\tc");
        assert_eq!(e[2].path_str(), Some("dir/a b\tc"));
    }
}

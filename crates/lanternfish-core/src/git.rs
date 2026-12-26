//! Shared, hardened git access (strategy principle 11: C git subprocesses;
//! `gix` may replace the read path later, with `cat-file` kept for parity).
//!
//! Every lane reads mirrors through this module so that all oracles and
//! engines see byte-identical trees and blobs.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use crate::blob::{BlobKey, HashAlgo};
use crate::error::{Error, Result};
use crate::manifest::RefEntry;
use crate::skip::EntryMode;

pub mod history;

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

fn run(mut cmd: Command) -> Result<Vec<u8>> {
    let out = cmd
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| Error::Git(format!("spawn {:?}: {e}", cmd.get_program())))?;
    if !out.status.success() {
        let args: Vec<_> = cmd.get_args().map(OsStr::to_string_lossy).collect();
        return Err(Error::Git(format!(
            "git {} failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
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
}

impl GitRepo {
    /// Open a bare repository and detect its object format.
    pub fn open(git_dir: impl Into<PathBuf>) -> Result<Self> {
        let git_dir = git_dir.into();
        if !git_dir.is_dir() {
            return Err(Error::Git(format!(
                "{} is not a directory",
                git_dir.display()
            )));
        }
        let mut cmd = git_cmd(&git_dir);
        cmd.args(["rev-parse", "--is-bare-repository", "--show-object-format"]);
        let out = String::from_utf8_lossy(&run(cmd)?).into_owned();
        let mut lines = out.lines();
        if lines.next() != Some("true") {
            return Err(Error::Git(format!(
                "{} is not a bare repository",
                git_dir.display()
            )));
        }
        let algo = lines.next().unwrap_or("sha1").parse()?;
        Ok(GitRepo { git_dir, algo })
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

    /// The full ref name `HEAD` points to, if it is a symbolic ref.
    pub fn head_ref(&self) -> Result<Option<String>> {
        let mut cmd = self.command();
        cmd.args(["symbolic-ref", "-q", "HEAD"]);
        match run(cmd) {
            Ok(out) => Ok(Some(String::from_utf8_lossy(&out).trim().to_string())),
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
        let out = run(cmd)?;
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
        let out = run_with_input(cmd, input.as_bytes())?;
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
        let mut cmd = self.command();
        cmd.args(["ls-tree", "-r", "-l", "-z", "--full-tree", treeish]);
        parse_ls_tree(&run(cmd)?)
    }

    /// [`GitRepo::ls_tree`] with the subtrees listed too (`-t`): each
    /// tree entry (mode [`EntryMode::Tree`], no size) comes just before its
    /// contents, and the non-tree entries are exactly those of `ls_tree`, in
    /// the same order.
    pub fn ls_tree_with_trees(&self, treeish: &str) -> Result<Vec<TreeEntry>> {
        let mut cmd = self.command();
        cmd.args(["ls-tree", "-r", "-t", "-l", "-z", "--full-tree", treeish]);
        parse_ls_tree(&run(cmd)?)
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
        let out = run_with_input(cmd, format!("{oid}\n").as_bytes())?;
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
        let out = run_with_input(cmd, (oids.join("\n") + "\n").as_bytes())?;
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
        cmd.args(["merge-base", "--is-ancestor", a, b])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let st = cmd
            .status()
            .map_err(|e| Error::Git(format!("spawn git merge-base: {e}")))?;
        match st.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(Error::Git(format!("git merge-base failed ({st})"))),
        }
    }

    /// Every commit that `tips` (full commit ids) lead to, with its parents,
    /// read by one `rev-list --parents`. An error if any of them cannot be read,
    /// or if there are more than [`MAX_HISTORY`].
    pub fn history(&self, tips: &[&str]) -> Result<History> {
        for oid in tips {
            self.check_oid(oid)?;
        }
        let mut history = History::default();
        if tips.is_empty() {
            return Ok(history);
        }
        let mut cmd = self.command();
        cmd.args(["rev-list", "--parents", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::Git(format!("spawn git rev-list: {e}")))?;
        // Git reads all of its input before it writes.
        let mut stdin = child.stdin.take().expect("piped stdin");
        let sent = stdin.write_all((tips.join("\n") + "\n").as_bytes());
        drop(stdin);
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let read = history.read(stdout, self.algo.hex_len(), MAX_HISTORY);
        if read.is_err() {
            let _ = child.kill();
        }
        // Nothing of it counts unless git says that it is all.
        let status = child.wait()?;
        read?;
        sent?;
        if !status.success() {
            return Err(Error::Git(format!("git rev-list failed ({status})")));
        }
        history.leads_from(tips)?;
        Ok(history)
    }

    /// Commits reachable from `tip` and not from `base`
    /// (`rev-list --count base..tip`).
    pub fn count_between(&self, base: &str, tip: &str) -> Result<u64> {
        self.check_oid(base)?;
        self.check_oid(tip)?;
        let mut cmd = self.command();
        let range = format!("{base}..{tip}");
        cmd.args(["rev-list", "--count", range.as_str(), "--"]);
        let out = run(cmd)?;
        String::from_utf8_lossy(&out)
            .trim()
            .parse()
            .map_err(|_| Error::Git("bad rev-list --count output".into()))
    }
}

/// Most commits that [`GitRepo::history`] holds, for the memory: about 80 bytes
/// for each, while its table grows somewhat more.
pub const MAX_HISTORY: usize = 3_500_000;

/// Commits and their parents in memory ([`GitRepo::history`]), for questions
/// about many pairs of them.
#[derive(Debug, Default)]
pub struct History {
    /// The number of each commit, by its id in bytes.
    numbers: HashMap<[u8; 32], u32>,
    /// Of each commit, where its parents are in `parents`.
    of: Vec<std::ops::Range<usize>>,
    parents: Vec<u32>,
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

impl History {
    /// Lines of `<commit> <parent>...`, with ids of `hex` digits: each commit
    /// that is named has to have a line of its own, and there are at most `max`.
    fn read(&mut self, mut lines: impl BufRead, hex: usize, max: usize) -> Result<()> {
        let bad = || Error::Git("bad rev-list output".into());
        let id = |id: &str| id_bytes(id).filter(|_| id.len() == hex).ok_or_else(bad);
        let mut line = String::new();
        let mut read = 0;
        loop {
            line.clear();
            if lines.read_line(&mut line)? == 0 {
                break;
            }
            if !line.ends_with('\n') {
                return Err(bad());
            }
            let mut ids = line.split_whitespace();
            let commit = self.number(id(ids.next().ok_or_else(bad)?)?)?;
            let from = self.parents.len();
            for p in ids {
                let p = self.number(id(p)?)?;
                self.parents.push(p);
            }
            self.of[commit as usize] = from..self.parents.len();
            read += 1;
            if self.of.len() > max || self.parents.len() > max.saturating_mul(2) {
                return Err(Error::Git("too many commits".into()));
            }
        }
        if read != self.of.len() {
            return Err(bad());
        }
        Ok(())
    }

    /// An error unless each of `tips` was read.
    fn leads_from(&self, tips: &[&str]) -> Result<()> {
        match tips.iter().find(|t| self.find(t).is_none()) {
            Some(t) => Err(Error::Git(format!("git rev-list left out {t}"))),
            None => Ok(()),
        }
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

fn run_with_input(mut cmd: Command, input: &[u8]) -> Result<Vec<u8>> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Git(format!("spawn git: {e}")))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child
        .wait_with_output()
        .map_err(|e| Error::Git(format!("git: {e}")))?;
    writer
        .join()
        .map_err(|_| Error::Git("stdin writer panicked".into()))??;
    if !out.status.success() {
        return Err(Error::Git(format!(
            "git failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

/// Parse `git ls-tree -r -l -z` output:
/// `<mode> SP <type> SP <oid> SP+ <size|-> TAB <path> NUL`.
pub fn parse_ls_tree(out: &[u8]) -> Result<Vec<TreeEntry>> {
    let bad = |rec: &[u8]| {
        Error::Git(format!(
            "bad ls-tree record {:?}",
            String::from_utf8_lossy(rec)
        ))
    };
    let mut entries = Vec::new();
    for rec in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let tab = rec
            .iter()
            .position(|&b| b == b'\t')
            .ok_or_else(|| bad(rec))?;
        let meta = std::str::from_utf8(&rec[..tab]).map_err(|_| bad(rec))?;
        let mut f = meta.split_ascii_whitespace();
        let (Some(mode), Some(_ty), Some(oid), Some(size)) =
            (f.next(), f.next(), f.next(), f.next())
        else {
            return Err(bad(rec));
        };
        entries.push(TreeEntry {
            mode: EntryMode::from_octal(mode).ok_or_else(|| bad(rec))?,
            oid: oid.to_string(),
            size: if size == "-" {
                None
            } else {
                Some(size.parse().map_err(|_| bad(rec))?)
            },
            path: rec[tab + 1..].to_vec(),
        });
    }
    Ok(entries)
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
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    algo: HashAlgo,
}

impl BlobReader {
    fn new(repo: &GitRepo) -> Result<Self> {
        let mut cmd = repo.command();
        cmd.args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::Git(format!("spawn cat-file: {e}")))?;
        let stdin = BufWriter::new(child.stdin.take().expect("piped stdin"));
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        Ok(BlobReader {
            child,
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
        if size > max {
            let n = std::io::copy(&mut (&mut self.stdout).take(size + 1), &mut std::io::sink())?;
            if n != size + 1 {
                return Err(Error::Git("cat-file output truncated".into()));
            }
            if ty != "blob" {
                return Err(Error::Git(format!("{oid} is a {ty}, not a blob")));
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
        if ty != "blob" {
            return Err(Error::Git(format!("{oid} is a {ty}, not a blob")));
        }
        Ok(Some(Bounded::Content(buf)))
    }

    /// The size of blob `oid` and its first `n` bytes (fewer if it is
    /// shorter); the rest is drained, never held. `Ok(None)` if missing.
    /// Classification needs only a prefix
    /// ([`crate::SkipRules::content_probe_len`]): a probe costs `n` bytes of
    /// memory whatever the blob's size.
    pub fn read_prefix(&mut self, oid: &str, n: usize) -> Result<Option<(u64, Vec<u8>)>> {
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
        let _ = self.child.kill();
        let _ = self.child.wait();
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
            let out = run_with_input(cmd, text.as_bytes()).unwrap();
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
        run(cmd).unwrap();
        assert_eq!(every_pair(), whole);
        let absent = "ab".repeat(20);
        let history = repo.history(&tips[..3]).unwrap();
        assert!(history.ancestors(&absent).is_empty());
        assert!(!history.has(&history.ancestors(tips[2]), &absent));
        // In a shallow mirror the history ends where it does for git.
        std::fs::write(d.path().join("shallow"), format!("{}\n", tips[13])).unwrap();
        assert!(every_pair() < whole);
        // A parent that is not there is an error, not a shorter history.
        let above = commit(40, &[&commit(39, &[&absent])]);
        assert!(repo.history(&[&above]).is_err());
        assert!(repo.history(&["--all"]).is_err());
        assert!(repo.history(&[]).is_ok());
    }

    /// Output that ends early is an error wherever it ends; so are too many
    /// commits.
    #[test]
    fn a_history_that_ends_early_is_none() {
        let id = |n: u8| format!("{n:02x}").repeat(20);
        let (a, b, c) = (id(1), id(2), id(3));
        let text = format!("{a} {b} {c}\n{b} {c}\n{c}\n");
        let read = |text: &str, max: usize| History::default().read(text.as_bytes(), 40, max);
        for end in 1..text.len() {
            assert!(read(&text[..end], 3).is_err(), "ends at {end}");
        }
        assert!(read(&text, 3).is_ok());
        assert!(read(&text, 2).is_err());
        // What came is whole by itself, and yet a commit asked for is not there.
        let mut history = History::default();
        history.read(text.as_bytes(), 40, 3).unwrap();
        assert!(history.leads_from(&[&b, &a]).is_ok());
        assert!(history.leads_from(&[&a, &id(4)]).is_err());
        assert!(History::default().leads_from(&[&a]).is_err());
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

//! `lanternfish-daemon quickstart scan | init | token`: the generator of the
//! one-command quick start (design `docs/design/install.md` §3.3–§3.6).
//!
//! - [`scan`] walks a mounted directory of git repositories with directory
//!   entries and `lstat` only (it never follows a symlink, never reads a
//!   file and never runs git), to at most [`MAX_DEPTH`] levels and
//!   [`MAX_REPOS`] repositories, and reports everything it did not take
//!   with a reason, `depth_limit` and `cap_reached` included.
//! - [`init`] turns the scan (re-validated, never trusted) and a list of
//!   `https://` URLs into a single-user evaluation config: one principal,
//!   one static token, an explicit `[[grant]]` per repository (never
//!   `visibility = "public"`), the `published_loopback` transport. It
//!   generates the sign-in and ops tokens with `SystemRandom`, writes them
//!   `O_EXCL` at `0600` in a `0700` `secrets/`, keeps them on a re-run unless
//!   asked to rotate, writes the TOML by hand (the workspace's `toml` has no
//!   serializer) through a temporary file and `rename`, and validates it
//!   with [`Config::validate`] at the paths it wrote to. It never prints a
//!   token.
//! - [`token`] prints the stored sign-in token.
//!
//! Every directory name is untrusted input: names that leave the scan are
//! escaped ([`escape_name`]) and `init` prints only [`printable`] text.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::config::Config;

/// Directory levels below the root the scan looks at **[T]**.
pub const MAX_DEPTH: usize = 3;
/// Repositories the scan takes before it stops **[T]**.
pub const MAX_REPOS: usize = 1000;
/// The largest scan report `init` reads **[T]**.
pub const MAX_SCAN_BYTES: usize = 4 << 20;
/// The longest repository URL (as `gitx::check_url`).
pub const MAX_URL_BYTES: usize = 4096;
/// The scan report's format.
pub const SCAN_FORMAT: u32 = 1;
/// Where the daemon's container mounts the `conf` volume.
pub const CONTAINER_CONF: &str = "/etc/lanternfish";
/// The daemon's `data_dir` in the container (the image's `VOLUME`).
pub const CONTAINER_DATA: &str = "/var/lib/lanternfish";
/// The query listener inside the container (published by compose).
pub const QUERY_LISTEN: &str = "0.0.0.0:18765";
/// The ops listener inside the container (the image's `HEALTHCHECK`).
pub const OPS_LISTEN: &str = "127.0.0.1:18766";
/// The one principal of the quick start.
pub const PRINCIPAL: &str = "evaluator";
/// `secrets/` under the conf directory.
pub const SECRETS_DIR: &str = "secrets";
/// The raw sign-in token (kept so `token` can print it again; OD3).
pub const SIGNIN_TOKEN: &str = "signin.token";
/// The raw ops listener token.
pub const OPS_TOKEN: &str = "ops.token";
/// The static token file (BLAKE3 hashes only).
pub const TOKENS_JSON: &str = "tokens.json";
/// The generated config.
pub const CONFIG_FILE: &str = "lanternfish.toml";
/// Length of a generated token: 32 random bytes, base64url, no padding.
pub const TOKEN_LEN: usize = 43;
/// Skipped entries `init` prints one by one; the rest are counted.
const MAX_PRINTED_SKIPS: usize = 1000;

// --------------------------------------------------------------- names

/// `name` with every control byte, non-printable character, quote and
/// backslash escaped as Rust's `escape_debug` does, and every byte that is
/// not UTF-8 as `\xNN`: safe to print to a terminal and to put in JSON.
pub fn escape_name(name: &[u8]) -> String {
    let mut out = String::with_capacity(name.len());
    for chunk in name.utf8_chunks() {
        for c in chunk.valid().chars() {
            out.extend(c.escape_debug());
        }
        for b in chunk.invalid() {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
    out
}

/// `s` with control and non-printable characters escaped, everything else
/// (backslashes and quotes included) as is: how `init` prints text that
/// came from its input, which may already be escaped once.
pub fn printable(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '"' | '\'') || c.escape_debug().nth(1).is_none() {
            out.push(c);
        } else {
            out.extend(c.escape_debug());
        }
    }
    out
}

/// The generator's name rule for one path segment (design §3.3):
/// `[A-Za-z0-9._-]`, not starting with `.` or `-`. Names outside it are
/// skipped and named (open question Q1).
pub fn valid_segment(s: &[u8]) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s[0] != b'.'
        && s[0] != b'-'
        && s.iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_rel_path(p: &str) -> bool {
    let segs: Vec<&str> = p.split('/').collect();
    segs.len() <= MAX_DEPTH && segs.iter().all(|s| valid_segment(s.as_bytes()))
}

// ---------------------------------------------------------------- scan

/// One repository the scan found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanRepo {
    /// Its directory, relative to the root (`/`-separated); for the root
    /// itself, the `--root-name`.
    pub path: String,
    /// The git directory relative to the root: `<path>/.git` (a working
    /// copy) or `<path>` (bare); for the root, `.git` or empty.
    pub git_dir: String,
    pub bare: bool,
    /// The root itself is the repository.
    #[serde(default)]
    pub root: bool,
}

/// One directory the scan did not take, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanSkip {
    /// The escaped relative path ([`escape_name`] per segment).
    pub path: String,
    /// `symlink`, `git_file`, `git_dir_incomplete`, `unreadable`, `name`,
    /// `depth_limit`, `cap_reached` (and, from `init`, `path_collision`).
    pub reason: String,
    /// With `cap_reached`: the directories left unvisited, this one
    /// included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unvisited: Option<u64>,
}

/// What `scan` prints: one JSON object, `done` last (a truncated pipe is
/// never a valid report).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanReport {
    pub format: u32,
    pub repos: Vec<ScanRepo>,
    pub skipped: Vec<ScanSkip>,
    pub done: bool,
}

/// What an entry is, by `lstat` alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bare,
    WorkingCopy,
    /// `.git` is a file: a linked worktree or a submodule (points
    /// elsewhere).
    GitFile,
    GitSymlink,
    /// `.git` is a directory without `HEAD`, `objects/` and `refs/`.
    GitIncomplete,
    Plain,
}

fn lstat(p: &Path) -> std::io::Result<fs::Metadata> {
    fs::symlink_metadata(p)
}

/// `HEAD` a regular file, `objects/` and `refs/` directories (none a
/// symlink).
fn repo_shape(dir: &Path) -> std::io::Result<bool> {
    let is = |name: &str, dir_wanted: bool| -> std::io::Result<bool> {
        match lstat(&dir.join(name)) {
            Ok(m) => Ok(if dir_wanted {
                m.file_type().is_dir()
            } else {
                m.file_type().is_file()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    };
    Ok(is("HEAD", false)? && is("objects", true)? && is("refs", true)?)
}

fn classify(dir: &Path) -> std::io::Result<Kind> {
    match lstat(&dir.join(".git")) {
        Ok(m) if m.file_type().is_symlink() => Ok(Kind::GitSymlink),
        Ok(m) if m.file_type().is_dir() => Ok(if repo_shape(&dir.join(".git"))? {
            Kind::WorkingCopy
        } else {
            Kind::GitIncomplete
        }),
        Ok(_) => Ok(Kind::GitFile),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(if repo_shape(dir)? {
            Kind::Bare
        } else {
            Kind::Plain
        }),
        Err(e) => Err(e),
    }
}

/// Entries of `dir` that are directories or symlinks, sorted by name
/// bytes: `(name, is_symlink)`.
fn subdirs(dir: &Path) -> std::io::Result<Vec<(Vec<u8>, bool)>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let e = e?;
        let ft = lstat(&e.path())?.file_type();
        if ft.is_dir() || ft.is_symlink() {
            out.push((e.file_name().as_bytes().to_vec(), ft.is_symlink()));
        }
    }
    out.sort();
    Ok(out)
}

fn join_rel(parent: &[String], name: &[u8]) -> String {
    let mut p = parent.join("/");
    if !p.is_empty() {
        p.push('/');
    }
    p.push_str(&escape_name(name));
    p
}

/// Walk `root` (design §3.3). `root_name` names the root when it is a
/// repository itself (default: its own file name).
pub fn scan(root: &Path, root_name: Option<&[u8]>) -> Result<ScanReport> {
    let mut rep = ScanReport {
        format: SCAN_FORMAT,
        repos: Vec::new(),
        skipped: Vec::new(),
        done: true,
    };
    let m = lstat(root).with_context(|| format!("scan root {}", root.display()))?;
    ensure!(
        m.file_type().is_dir(),
        "scan root {} is not a directory (symlinks are not followed)",
        escape_name(root.as_os_str().as_bytes())
    );
    let root_kind = classify(root).with_context(|| format!("scan root {}", root.display()))?;
    if matches!(root_kind, Kind::Bare | Kind::WorkingCopy) {
        let name = root_name
            .map(<[u8]>::to_vec)
            .or_else(|| root.file_name().map(|n| n.as_bytes().to_vec()))
            .unwrap_or_default();
        if valid_segment(&name) {
            let bare = root_kind == Kind::Bare;
            rep.repos.push(ScanRepo {
                path: String::from_utf8(name).expect("ASCII by the name rule"),
                git_dir: if bare { String::new() } else { ".git".into() },
                bare,
                root: true,
            });
        } else {
            rep.skipped.push(ScanSkip {
                path: escape_name(&name),
                reason: "name".into(),
                unvisited: None,
            });
        }
        return Ok(rep);
    }
    // Depth-first, children in name order. Each stack entry is a directory
    // to list, with its relative path segments (escaped; all valid).
    let mut stack: Vec<(PathBuf, Vec<String>)> = vec![(root.to_path_buf(), Vec::new())];
    let skip = |rep: &mut ScanReport, path: String, reason: &str| {
        rep.skipped.push(ScanSkip {
            path,
            reason: reason.into(),
            unvisited: None,
        })
    };
    while let Some((dir, rel)) = stack.pop() {
        let children = match subdirs(&dir) {
            Ok(c) => c,
            Err(_) if rel.is_empty() => bail!("scan root {} is not readable", root.display()),
            Err(_) => {
                skip(&mut rep, rel.join("/"), "unreadable");
                continue;
            }
        };
        let depth = rel.len() + 1;
        let mut descend = Vec::new();
        for (i, (name, is_link)) in children.iter().enumerate() {
            let path = join_rel(&rel, name);
            if *is_link {
                skip(&mut rep, path, "symlink");
                continue;
            }
            if !valid_segment(name) {
                skip(&mut rep, path, "name");
                continue;
            }
            let child = dir.join(std::ffi::OsStr::from_bytes(name));
            let kind = match classify(&child) {
                Ok(k) => k,
                Err(_) => {
                    skip(&mut rep, path, "unreadable");
                    continue;
                }
            };
            match kind {
                Kind::Bare | Kind::WorkingCopy => {
                    if rep.repos.len() == MAX_REPOS {
                        // This one, its unvisited siblings, and every
                        // directory still on the stack or queued here.
                        let siblings = children[i + 1..].iter().filter(|(_, l)| !l).count();
                        let n = 1 + siblings + descend.len() + stack.len();
                        rep.skipped.push(ScanSkip {
                            path,
                            reason: "cap_reached".into(),
                            unvisited: Some(n as u64),
                        });
                        return Ok(rep);
                    }
                    let bare = kind == Kind::Bare;
                    rep.repos.push(ScanRepo {
                        git_dir: if bare {
                            path.clone()
                        } else {
                            format!("{path}/.git")
                        },
                        path,
                        bare,
                        root: false,
                    });
                }
                Kind::GitFile => skip(&mut rep, path, "git_file"),
                Kind::GitSymlink => skip(&mut rep, path, "symlink"),
                Kind::GitIncomplete => skip(&mut rep, path, "git_dir_incomplete"),
                Kind::Plain if depth < MAX_DEPTH => {
                    let mut r = rel.clone();
                    r.push(escape_name(name));
                    descend.push((child, r));
                }
                Kind::Plain => {
                    // Not descended: named when it could hold a repository
                    // (a subdirectory or a symlink) or cannot be listed.
                    match subdirs(&child) {
                        Ok(c) if c.is_empty() => {}
                        Ok(_) => skip(&mut rep, path, "depth_limit"),
                        Err(_) => skip(&mut rep, path, "unreadable"),
                    }
                }
            }
        }
        // Reverse, so the stack pops them in name order.
        stack.extend(descend.into_iter().rev());
    }
    Ok(rep)
}

// ---------------------------------------------------------------- init

/// One `[[host.repo]]` of the generated config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoEntry {
    pub path: String,
    pub url: String,
}

/// Everything the generated config depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// The host port compose publishes on `127.0.0.1` (`public_url`).
    pub port: u16,
    pub disk_floor_gb: u64,
    /// Repositories served by the git sidecar (`local` host).
    pub local: Vec<RepoEntry>,
    /// Repositories by `https://` URL (`urls` host).
    pub urls: Vec<RepoEntry>,
}

/// A TOML basic string: `"`, `\` and every control character escaped.
pub fn toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The generated config (design §3.5). `conf` and `data` are where the
/// daemon sees the conf volume and its `data_dir`.
pub fn render(spec: &Spec, conf: &Path, data: &Path) -> String {
    let secret = |name: &str| {
        conf.join(SECRETS_DIR)
            .join(name)
            .to_string_lossy()
            .into_owned()
    };
    let mut t = String::new();
    let _ = write!(
        t,
        "# Generated by `lanternfish-daemon quickstart init`. Single-user evaluation\n\
         # mode: one static token, plaintext on the host's loopback only, every\n\
         # repository granted to one principal. Not a deployment: see the operator\n\
         # guide §1.5.\n\
         data_dir = {data}\n\
         roles = [\"sync\", \"index\", \"serve\"]\n\
         \n\
         [serve]\n\
         listen = {listen}\n\
         transport = \"published_loopback\"\n\
         published_loopback_note = {note}\n\
         allow_dev_tokens_on_network = true\n\
         \n\
         [serve.ui]\n\
         enabled = true\n\
         public_url = {public}\n\
         \n\
         [ops]\n\
         listen = {ops}\n\
         token = {ops_token}\n\
         \n\
         [auth]\n\
         mode = \"static\"\n\
         static_tokens = {tokens}\n\
         \n\
         [index]\n\
         disk_floor_gb = {floor}\n\
         \n\
         [sync]\n\
         min_interval_s = 10\n\
         max_interval_s = 300\n\
         \n\
         [perms]\n\
         repo_sweep_interval_s = 60\n",
        data = toml_str(&data.to_string_lossy()),
        listen = toml_str(QUERY_LISTEN),
        note = toml_str(&format!(
            "lanternfish quick start: compose publishes 127.0.0.1:{} only",
            spec.port
        )),
        public = toml_str(&format!("http://127.0.0.1:{}", spec.port)),
        ops = toml_str(OPS_LISTEN),
        ops_token = toml_str(&format!("file:{}", secret(OPS_TOKEN))),
        tokens = toml_str(&secret(TOKENS_JSON)),
        floor = spec.disk_floor_gb,
    );
    let host = |t: &mut String, id: &str, base: &str, git: bool, repos: &[RepoEntry]| {
        let _ = write!(
            t,
            "\n[[host]]\nid = {id}\nkind = \"plain_git\"\ndisplay = {id}\nbase_url = {base}\n",
            id = toml_str(id),
            base = toml_str(base),
        );
        if git {
            t.push_str(
                "# The git sidecar listens on the loopback of this container's own network\n\
                 # namespace; nothing else can reach it (TM G11 is about on-path tampering).\n\
                 allow_insecure_git_protocol = true\n",
            );
        }
        for r in repos {
            let _ = write!(
                t,
                "\n[[host.repo]]\npath = {}\nurl = {}\n",
                toml_str(&r.path),
                toml_str(&r.url)
            );
        }
    };
    if let Some(first) = spec.local.first() {
        let base = first.url.split('/').take(3).collect::<Vec<_>>().join("/");
        host(&mut t, "local", &base, true, &spec.local);
    }
    if let Some(first) = spec.urls.first() {
        let base = first.url.split('/').take(3).collect::<Vec<_>>().join("/");
        host(&mut t, "urls", &base, false, &spec.urls);
    }
    let _ = write!(
        t,
        "\n[[principal]]\nid = {p}\ndisplay = {p}\n",
        p = toml_str(PRINCIPAL)
    );
    for (h, repos) in [("local", &spec.local), ("urls", &spec.urls)] {
        for r in repos {
            let _ = write!(
                t,
                "\n[[grant]]\nhost = {}\nrepo = {}\nprincipals = [{}]\n",
                toml_str(h),
                toml_str(&r.url),
                toml_str(PRINCIPAL)
            );
        }
    }
    t
}

/// The `[[host.repo]] path` of an `https://` URL: `<authority>/<path>`
/// without a trailing `.git` (design §3.4, review amendment A8).
///
/// A URL that may carry a credential (`@` anywhere: userinfo such as
/// `user:token@host`) or a query or fragment (`?`, `#`: tokens are often
/// passed there) is refused first, and its refusal never shows the URL:
/// every later refusal may show it, because by then it holds none of them.
pub fn url_repo_path(url: &str) -> Result<String> {
    ensure!(
        !url.is_empty() && url.len() <= MAX_URL_BYTES,
        "URL is empty or longer than {MAX_URL_BYTES} bytes"
    );
    ensure!(
        !url.contains('@'),
        "the URL holds '@': a user name, password or token before the host \
         (user:token@host) is refused, and the URL is not shown. The quick start \
         fetches public repositories without credentials; private repositories \
         need the deployment path (operator guide §1.5)"
    );
    ensure!(
        !url.contains(['?', '#']),
        "the URL holds a query or a fragment ('?' or '#'), which is refused, and \
         the URL is not shown; give the repository's plain https:// clone URL"
    );
    let shown = printable(url);
    ensure!(
        url.bytes().all(|b| (0x21..=0x7e).contains(&b)),
        "URL {shown:?}: printable ASCII only (no space, control or non-ASCII character)"
    );
    ensure!(
        !url.contains(['"', '\\', '\'', '`']),
        "URL {shown:?}: quote characters and backslashes are refused"
    );
    let rest = url.strip_prefix("https://").with_context(|| {
        format!("URL {shown:?}: https:// only (the quick start fetches public repositories)")
    })?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    ensure!(!authority.is_empty(), "URL {shown:?}: no host");
    let mut git = lanternfish_scm::gitx::GitOptions::new(Path::new(CONTAINER_DATA).join("tmp"));
    git.allow_git_protocol = false;
    lanternfish_scm::gitx::check_url(url, &git)
        .map_err(|e| anyhow::anyhow!("URL {shown:?}: {e}"))?;
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    ensure!(!path.is_empty(), "URL {shown:?}: no repository path");
    let p = format!("{authority}/{path}");
    ensure!(
        crate::config::valid_repo_path(&p),
        "URL {shown:?}: {p:?} is not a valid repository path"
    );
    Ok(p)
}

/// The URL host's repositories; refused on a duplicate or a path
/// collision.
pub fn url_entries(urls: &[String]) -> Result<Vec<RepoEntry>> {
    let (mut seen, mut paths, mut out) = (BTreeSet::new(), BTreeSet::new(), Vec::new());
    for (i, u) in urls.iter().enumerate() {
        // The argument's position, as quickstart.sh names it.
        let at = format!("--url number {}", i + 1);
        let path = url_repo_path(u).map_err(|e| anyhow::anyhow!("{at}: {e}"))?;
        ensure!(
            seen.insert(u.clone()),
            "{at}: URL {:?} given twice",
            printable(u)
        );
        ensure!(
            paths.insert(path.clone()),
            "{at}: URL {:?}: repository path {path:?} collides with another URL",
            printable(u)
        );
        out.push(RepoEntry {
            path,
            url: u.clone(),
        });
    }
    Ok(out)
}

/// Read a scan report: at most [`MAX_SCAN_BYTES`], complete, valid JSON of
/// the current format. Refusals never fall back to an empty list.
pub fn read_scan(input: &mut dyn Read) -> Result<ScanReport> {
    let mut buf = Vec::new();
    input
        .take(MAX_SCAN_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .context("reading the scan report")?;
    ensure!(
        buf.len() <= MAX_SCAN_BYTES,
        "the scan report is larger than {MAX_SCAN_BYTES} bytes; refusing it"
    );
    ensure!(
        !buf.iter().all(u8::is_ascii_whitespace),
        "the scan report is empty (did the scan fail?); nothing is configured"
    );
    let r: ScanReport = serde_json::from_slice(&buf).map_err(|e| {
        anyhow::anyhow!("the scan report is not valid (truncated or malformed): {e}")
    })?;
    ensure!(
        r.format == SCAN_FORMAT,
        "the scan report has format {}, not {SCAN_FORMAT}",
        r.format
    );
    ensure!(r.done, "the scan report is not complete (done = false)");
    Ok(r)
}

/// The local host's repositories from a scan report, re-validated: the
/// name rule, the git directory each entry must have, collisions. Entries
/// that fail are added to `skipped` with the reason, never dropped
/// silently.
pub fn local_entries(r: &ScanReport, git_port: u16, skipped: &mut Vec<ScanSkip>) -> Vec<RepoEntry> {
    let mut out = Vec::new();
    let mut names = BTreeSet::new();
    let roots = r.repos.iter().filter(|x| x.root).count();
    for x in &r.repos {
        let ok = if x.root {
            roots == 1
                && r.repos.len() == 1
                && valid_segment(x.path.as_bytes())
                && x.git_dir == if x.bare { "" } else { ".git" }
        } else {
            valid_rel_path(&x.path)
                && x.git_dir
                    == if x.bare {
                        x.path.clone()
                    } else {
                        format!("{}/.git", x.path)
                    }
        };
        if !ok {
            skipped.push(ScanSkip {
                path: escape_name(x.path.as_bytes()),
                reason: "name".into(),
                unvisited: None,
            });
            continue;
        }
        let name = if x.bare {
            match x.path.strip_suffix(".git") {
                Some(n) if !n.is_empty() && !n.ends_with('/') => n.to_string(),
                _ => x.path.clone(),
            }
        } else {
            x.path.clone()
        };
        if !crate::config::valid_repo_path(&name) || !names.insert(name.clone()) {
            skipped.push(ScanSkip {
                path: escape_name(x.path.as_bytes()),
                reason: "path_collision".into(),
                unvisited: None,
            });
            continue;
        }
        out.push(RepoEntry {
            path: name,
            url: format!("git://127.0.0.1:{git_port}/{}", x.git_dir),
        });
    }
    out
}

/// `quickstart init` options.
#[derive(Debug, Clone)]
pub struct InitOpts {
    /// The conf volume as `init` sees it.
    pub conf: PathBuf,
    pub port: u16,
    /// Read a scan report (from the given reader).
    pub local: bool,
    pub git_port: u16,
    pub urls: Vec<String>,
    pub disk_floor_gb: u64,
    pub rotate_token: bool,
    /// Where the daemon sees the conf volume.
    pub conf_mount: PathBuf,
    /// The daemon's `data_dir`.
    pub data_dir: PathBuf,
}

/// What `init` did (printed by the binary; tests check it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitSummary {
    pub local: usize,
    pub urls: usize,
    pub skipped: Vec<ScanSkip>,
    /// A new sign-in token was generated (first run or rotation).
    pub new_token: bool,
}

/// `dir` is a directory (not a symlink) owned by the effective uid with
/// no group or other bits.
fn check_private_dir(what: &str, dir: &Path) -> Result<()> {
    check_private_dir_as(what, dir, lanternfish_scm::secfile::Ids::current().euid)
}

/// [`check_private_dir`] against a given effective uid (tests).
fn check_private_dir_as(what: &str, dir: &Path, euid: u32) -> Result<()> {
    let m = lstat(dir).with_context(|| format!("{what} {}", dir.display()))?;
    ensure!(
        m.file_type().is_dir(),
        "{what} {} is not a directory (symlinks are refused)",
        dir.display()
    );
    ensure!(
        m.uid() == euid,
        "{what} {} is owned by uid {}, not by this process (uid {euid}); refusing to write \
         secrets there",
        dir.display(),
        m.uid()
    );
    ensure!(
        m.mode() & 0o077 == 0,
        "{what} {} has mode {:04o}; it must be 0700 (no group or other access)",
        dir.display(),
        m.mode() & 0o7777
    );
    Ok(())
}

/// A fresh token: 32 bytes from `SystemRandom`, base64url (43 characters).
pub fn new_token() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| anyhow::anyhow!("the system random generator failed"))?;
    Ok(lanternfish_server::web::url::b64url(&b))
}

/// A generated token's shape.
pub fn valid_token(t: &str) -> bool {
    t.len() == TOKEN_LEN
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Create `path` exclusively at `0600` (never follows or replaces
/// anything) and write `body`.
fn write_new(path: &Path, body: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    f.write_all(body)?;
    f.sync_all()?;
    Ok(())
}

/// Replace `dir/name` with `body` through an exclusive temporary file and
/// `rename`.
fn replace(dir: &Path, name: &str, body: &[u8]) -> Result<()> {
    let tmp = dir.join(format!(".{name}.tmp-{}", &new_token()?[..12]));
    if let Err(e) = write_new(&tmp, body) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, dir.join(name)).with_context(|| format!("renaming into {name}"))?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Read a stored token through the secret-file checks; `None` when absent.
fn read_token(path: &Path) -> Result<Option<String>> {
    match lstat(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => {}
    }
    let b = lanternfish_scm::secfile::read_checked(
        path,
        lanternfish_scm::secfile::FileClass::Secret {
            allow_group_read: false,
        },
    )
    .with_context(|| format!("stored token {}", path.display()))?;
    let t = String::from_utf8(b).unwrap_or_default();
    let t = t.trim_end_matches('\n');
    ensure!(
        valid_token(t),
        "the stored token {} is malformed; run init with --rotate-token",
        path.display()
    );
    Ok(Some(t.to_string()))
}

/// The token at `secrets/name`: kept, or generated (always with `rotate`).
fn ensure_token(secrets: &Path, name: &str, rotate: bool) -> Result<(String, bool)> {
    if !rotate && let Some(t) = read_token(&secrets.join(name))? {
        return Ok((t, false));
    }
    let t = new_token()?;
    if rotate {
        replace(secrets, name, t.as_bytes())?;
    } else {
        write_new(&secrets.join(name), t.as_bytes())?;
    }
    Ok((t, true))
}

/// The static token file for the sign-in token (hash only).
pub fn tokens_json(token: &str) -> String {
    serde_json::json!({"tokens": [{
        "blake3": lanternfish_server::principal::token_hash_hex(token),
        "principal": {"id": PRINCIPAL, "display": PRINCIPAL},
    }]})
    .to_string()
}

/// `quickstart init` (design §3.6). `scan_input` is read only when
/// `opts.local`. Input is refused before anything is written.
pub fn init(opts: &InitOpts, scan_input: &mut dyn Read) -> Result<InitSummary> {
    ensure!(opts.port != 0, "--port must be 1..65535");
    ensure!(
        opts.local || !opts.urls.is_empty(),
        "nothing to index: give a scan report (--repos-from) or at least one --url"
    );
    ensure!(
        opts.conf_mount.is_absolute() && opts.data_dir.is_absolute(),
        "--conf-mount and --data-dir must be absolute"
    );
    let mut skipped = Vec::new();
    let local = if opts.local {
        let r = read_scan(scan_input)?;
        skipped.extend(r.skipped.iter().cloned());
        let l = local_entries(&r, opts.git_port, &mut skipped);
        ensure!(
            !l.is_empty(),
            "no git repositories found in the scanned directory ({} skipped); nothing to index",
            skipped.len()
        );
        l
    } else {
        Vec::new()
    };
    let urls = url_entries(&opts.urls)?;
    let spec = Spec {
        port: opts.port,
        disk_floor_gb: opts.disk_floor_gb,
        local,
        urls,
    };

    check_private_dir("--conf", &opts.conf)?;
    let secrets = opts.conf.join(SECRETS_DIR);
    match lstat(&secrets) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::DirBuilder::new()
            .mode(0o700)
            .create(&secrets)
            .with_context(|| format!("creating {}", secrets.display()))?,
        _ => {}
    }
    check_private_dir("secrets directory", &secrets)?;
    let (token, new_token) = ensure_token(&secrets, SIGNIN_TOKEN, opts.rotate_token)?;
    ensure_token(&secrets, OPS_TOKEN, opts.rotate_token)?;
    // Derived from the sign-in token on every run, so the pair never
    // disagrees after an interrupted run.
    replace(&secrets, TOKENS_JSON, tokens_json(&token).as_bytes())?;

    // Validate the config with the secret paths where this process wrote
    // them (review amendment A9), then write the real one.
    let check = render(&spec, &opts.conf, &opts.data_dir);
    let c = Config::parse(&check).context("the generated config does not parse")?;
    c.validate()
        .context("the generated config does not pass check-config")?;
    let text = render(&spec, &opts.conf_mount, &opts.data_dir);
    Config::parse(&text).context("the generated config does not parse")?;
    replace(&opts.conf, CONFIG_FILE, text.as_bytes())?;
    Ok(InitSummary {
        local: spec.local.len(),
        urls: spec.urls.len(),
        skipped,
        new_token,
    })
}

/// The lines `init` prints: every skipped entry (escaped), then a summary.
/// Never a token.
pub fn summary_lines(s: &InitSummary) -> Vec<String> {
    let mut out = Vec::new();
    for k in s.skipped.iter().take(MAX_PRINTED_SKIPS) {
        let path = printable(&k.path);
        let reason = printable(&k.reason);
        out.push(match k.unvisited {
            Some(n) => format!(
                "skipped: {path} ({reason}: {n} director{} not visited)",
                if n == 1 { "y" } else { "ies" }
            ),
            None => format!("skipped: {path} ({reason})"),
        });
    }
    if s.skipped.len() > MAX_PRINTED_SKIPS {
        out.push(format!(
            "skipped: … and {} more",
            s.skipped.len() - MAX_PRINTED_SKIPS
        ));
    }
    out.push(format!(
        "configured: {} repositories ({} local, {} by URL); skipped: {}; sign-in token: {}",
        s.local + s.urls,
        s.local,
        s.urls,
        s.skipped.len(),
        if s.new_token { "new" } else { "kept" }
    ));
    out
}

/// `quickstart token`: the stored sign-in token.
pub fn token(conf: &Path) -> Result<String> {
    read_token(&conf.join(SECRETS_DIR).join(SIGNIN_TOKEN))?
        .context("no sign-in token stored yet; run quickstart init first")
}

// ---------------------------------------------------------------- team

/// The quick start's certificate (`secrets/`, design `team-eval.md` §2.1).
pub const TLS_CERT: &str = "tls.crt";
/// Its private key.
pub const TLS_KEY: &str = "tls.key";
/// The `--name` the kept certificate was made for.
pub const TLS_NAME: &str = "tls.name";
/// The enrollment key (32 random bytes; outside `data_dir`).
pub const ENROLL_KEY: &str = "enroll.key";
/// The GitLab sync token (`--sync-token-file`).
pub const GITLAB_TOKEN: &str = "gitlab.token";
/// The GitLab instance's CA (`--ca-file`).
pub const GITLAB_CA: &str = "gitlab-ca.pem";
/// The Bitbucket Cloud permission identity's API token.
pub const BBC_PERMS_TOKEN: &str = "bbc-perms.token";
/// The Bitbucket Cloud inventory identity's API token.
pub const BBC_INVENTORY_TOKEN: &str = "bbc-inventory.token";
/// The `--host-file` (the escape hatch for other host kinds).
pub const HOSTS_FILE: &str = "hosts.toml";
/// Default trial length in days (**[T]**, design answer 1).
pub const DEFAULT_TRIAL_DAYS: i64 = 30;
/// The largest team input `init` reads (**[T]**).
pub const MAX_TEAM_INPUT_BYTES: usize = 1 << 20;
/// The largest single file in it (**[T]**).
pub const MAX_TEAM_FILE_BYTES: usize = 256 << 10;
/// The team input's first line.
pub const TEAM_INPUT_MAGIC: &str = "lf-team-input 1";

const DAY_MS: i64 = 86_400_000;

/// Files of `secrets/` the team input may not name.
const RESERVED_SECRETS: [&str; 7] = [
    SIGNIN_TOKEN,
    OPS_TOKEN,
    TOKENS_JSON,
    TLS_CERT,
    TLS_KEY,
    TLS_NAME,
    ENROLL_KEY,
];

/// `quickstart init --team` options (beside [`InitOpts`]).
#[derive(Debug, Clone, Default)]
pub struct TeamOpts {
    /// The name members use (`--name`): a lowercase DNS name or an IPv4
    /// address. The certificate's SAN, `public_url` and `allowed_hosts`
    /// all derive from it.
    pub name: String,
    /// `YYYY-MM-DD`; default: the kept one, else today + 30 days.
    pub trial_ends: Option<String>,
    /// `--gitlab URL` (its token is the input file `gitlab.token`).
    pub gitlab: Option<String>,
    /// `--bbc-workspace W` (its tokens are `bbc-perms.token` and
    /// `bbc-inventory.token`).
    pub bbc_workspace: Option<String>,
    /// Make a new certificate even if one is kept (members re-pin).
    pub rotate_cert: bool,
}

/// What `init --team` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamSummary {
    pub url: String,
    pub hosts: Vec<String>,
    pub trial_ends: String,
    pub pin: String,
    pub new_cert: bool,
}

/// `--name`: a lowercase DNS name (letters, digits, `-`; a last label
/// that is not all digits) or a dotted IPv4 address. The member bundle's
/// host rule (`lfrg setup`) accepts exactly these (IPv6 is not offered).
pub fn valid_team_name(n: &str) -> bool {
    if let Ok(ip) = n.parse::<std::net::Ipv4Addr>() {
        // 0.0.0.0 names no machine a member can reach.
        return !ip.is_unspecified() && n.split('.').all(|o| o == "0" || !o.starts_with('0'));
    }
    if n.is_empty() || n.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = n.split('.').collect();
    labels.iter().all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    }) && !labels
        .last()
        .is_some_and(|l| l.bytes().all(|c| c.is_ascii_digit()))
}

fn valid_input_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && !n.starts_with('.')
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The team input on `init`'s stdin: the operator's files, which the
/// one-shot (uid 10001, no network) cannot read itself. Never in argv or
/// the environment.
///
/// ```text
/// lf-team-input 1
/// file <name> <length>
/// <length bytes>
/// …
/// end
/// ```
///
/// Bounded ([`MAX_TEAM_INPUT_BYTES`], [`MAX_TEAM_FILE_BYTES`]); names are
/// `[A-Za-z0-9._-]`, not hidden, each once. Refusals never quote a file.
pub fn read_team_input(
    input: &mut dyn Read,
) -> Result<std::collections::BTreeMap<String, Vec<u8>>> {
    let mut buf = Vec::new();
    input
        .take(MAX_TEAM_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .context("reading the team input")?;
    ensure!(
        buf.len() <= MAX_TEAM_INPUT_BYTES,
        "the team input is larger than {MAX_TEAM_INPUT_BYTES} bytes"
    );
    let mut files = std::collections::BTreeMap::new();
    if buf.is_empty() {
        return Ok(files);
    }
    let mut rest: &[u8] = &buf;
    let line = |rest: &mut &[u8]| -> Result<String> {
        let i = rest
            .iter()
            .position(|b| *b == b'\n')
            .context("the team input is cut short")?;
        let l = std::str::from_utf8(&rest[..i])
            .ok()
            .filter(|l| l.len() <= 128)
            .context("the team input has a malformed header line")?
            .to_string();
        *rest = &rest[i + 1..];
        Ok(l)
    };
    ensure!(
        line(&mut rest)? == TEAM_INPUT_MAGIC,
        "the team input does not start with {TEAM_INPUT_MAGIC:?}"
    );
    loop {
        let h = line(&mut rest)?;
        if h == "end" {
            ensure!(rest.is_empty(), "the team input has bytes after its end");
            return Ok(files);
        }
        let mut it = h.split(' ');
        let (Some("file"), Some(name), Some(len), None) =
            (it.next(), it.next(), it.next(), it.next())
        else {
            bail!("the team input has a malformed header line");
        };
        ensure!(
            valid_input_name(name),
            "the team input names a file outside [A-Za-z0-9._-]"
        );
        let len: usize = len
            .parse()
            .ok()
            .filter(|n| *n <= MAX_TEAM_FILE_BYTES)
            .with_context(|| {
                format!(
                    "team input file {name}: the length is not a number up to {MAX_TEAM_FILE_BYTES}"
                )
            })?;
        ensure!(
            rest.len() > len && rest[len] == b'\n',
            "team input file {name}: cut short"
        );
        ensure!(
            files
                .insert(name.to_string(), rest[..len].to_vec())
                .is_none(),
            "the team input names {name} twice"
        );
        rest = &rest[len + 1..];
    }
}

/// A credential file's value: one line, trailing newline trimmed, no
/// space or control character. Errors name the flag, never the value.
fn credential(flag: &str, b: &[u8]) -> Result<String> {
    let s = std::str::from_utf8(b)
        .ok()
        .context(format!("{flag}: not UTF-8 text"))?;
    let s = s.trim_end_matches(['\n', '\r']);
    ensure!(!s.is_empty(), "{flag}: the file is empty");
    ensure!(
        s.len() <= 4096 && !s.chars().any(|c| c.is_whitespace() || c.is_control()),
        "{flag}: the file must hold one token on one line (no spaces or control characters)"
    );
    Ok(s.to_string())
}

/// The `--host-file` fragment: TOML whose only top-level key is `host`,
/// an array of tables (`[[host]]` blocks), so it cannot change any other
/// setting of the generated config.
fn host_fragment(b: &[u8]) -> Result<(String, Vec<String>)> {
    let text = std::str::from_utf8(b)
        .ok()
        .context("--host-file: not UTF-8 text")?;
    // The position only: toml's own message quotes the offending line,
    // which may hold an inline secret.
    let t: toml::Table = toml::from_str(text).map_err(|e| match e.span() {
        Some(r) => {
            let before = &text[..r.start.min(text.len())];
            let line = before.matches('\n').count() + 1;
            let col = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
            anyhow::anyhow!("--host-file: not valid TOML (line {line}, column {col})")
        }
        None => anyhow::anyhow!("--host-file: not valid TOML"),
    })?;
    ensure!(
        t.keys().all(|k| k == "host"),
        "--host-file may hold only [[host]] tables (found other top-level keys: {})",
        t.keys()
            .filter(|k| *k != "host")
            .map(|k| printable(k))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let hosts = t
        .get("host")
        .and_then(|h| h.as_array())
        .filter(|a| !a.is_empty() && a.iter().all(|h| h.is_table()))
        .context("--host-file must hold at least one [[host]] table")?;
    // Review LOW-4: no path in a host table may name the quick start's own
    // files (the daemon would send `file:…/enroll.key` to the host as a
    // bearer credential).
    fn reserved_path(v: &toml::Value) -> Option<&'static str> {
        match v {
            toml::Value::String(s) if s.contains('/') => {
                let name = s.rsplit('/').next()?;
                RESERVED_SECRETS.iter().copied().find(|r| *r == name)
            }
            toml::Value::Array(a) => a.iter().find_map(reserved_path),
            toml::Value::Table(t) => t.values().find_map(reserved_path),
            _ => None,
        }
    }
    if let Some(r) = hosts.iter().find_map(reserved_path) {
        bail!(
            "--host-file names {r}, one of the quick start's own files, as a path: a host may not use it"
        );
    }
    let ids = hosts
        .iter()
        .map(|h| {
            h.get("id")
                .and_then(|i| i.as_str())
                .map(printable)
                .unwrap_or_else(|| "?".into())
        })
        .collect();
    Ok((text.to_string(), ids))
}

/// Everything the team config depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamSpec {
    pub name: String,
    pub port: u16,
    pub disk_floor_gb: u64,
    pub trial_ends: String,
    /// `(base_url, with a CA file)`.
    pub gitlab: Option<(String, bool)>,
    pub bbc_workspace: Option<String>,
    /// The `--host-file` text (secrets named under the container's
    /// `secrets/` path).
    pub host_file: Option<String>,
}

impl TeamSpec {
    /// `https://<name>:<port>`.
    pub fn url(&self) -> String {
        format!("https://{}:{}", self.name, self.port)
    }
}

/// The team config (design `team-eval.md` §2.1): in-process TLS with the
/// quick start's own certificate, an https `public_url` and
/// `allowed_hosts` from `--name`, enrolled principals (an enrollment key
/// and `trial_ends`), an **empty** static token file (the operator
/// enrolls themself), no principal and no grant, `[ops]` on loopback,
/// and the hosts from the flags.
pub fn render_team(s: &TeamSpec, conf: &Path, data: &Path) -> String {
    let secret = |name: &str| {
        conf.join(SECRETS_DIR)
            .join(name)
            .to_string_lossy()
            .into_owned()
    };
    let mut t = String::new();
    let _ = write!(
        t,
        "# Generated by `lanternfish-daemon quickstart init --team`. Team evaluation\n\
         # mode: TLS with the quick start's own certificate, enrolled principals\n\
         # (`lanternfish-daemon principal add`), every token expiring by trial_ends.\n\
         # Not a deployment: see the operator guide §1.0 and §4.1.1.\n\
         data_dir = {data}\n\
         roles = [\"sync\", \"index\", \"serve\"]\n\
         \n\
         [serve]\n\
         listen = {listen}\n\
         transport = \"tls\"\n\
         allow_dev_tokens_on_network = true\n\
         allowed_hosts = [{name}]\n\
         \n\
         [serve.tls]\n\
         cert_file = {cert}\n\
         key_file = {key}\n\
         \n\
         [serve.ui]\n\
         enabled = true\n\
         public_url = {public}\n\
         \n\
         [ops]\n\
         listen = {ops}\n\
         token = {ops_token}\n\
         \n\
         [auth]\n\
         mode = \"static\"\n\
         static_tokens = {tokens}\n\
         enrollment_key = {ekey}\n\
         trial_ends = {trial}\n\
         \n\
         [index]\n\
         disk_floor_gb = {floor}\n",
        data = toml_str(&data.to_string_lossy()),
        listen = toml_str(QUERY_LISTEN),
        name = toml_str(&s.name),
        cert = toml_str(&secret(TLS_CERT)),
        key = toml_str(&secret(TLS_KEY)),
        public = toml_str(&s.url()),
        ops = toml_str(OPS_LISTEN),
        ops_token = toml_str(&format!("file:{}", secret(OPS_TOKEN))),
        tokens = toml_str(&secret(TOKENS_JSON)),
        ekey = toml_str(&format!("file:{}", secret(ENROLL_KEY))),
        trial = toml_str(&s.trial_ends),
        floor = s.disk_floor_gb,
    );
    if let Some((url, ca)) = &s.gitlab {
        let _ = write!(
            t,
            "\n# operator guide §2.2.2: a dedicated instance administrator with no\n\
             # memberships; the token is read_api, sudo and read_repository.\n\
             [[host]]\nid = \"gitlab\"\nkind = \"gitlab\"\nbase_url = {}\n",
            toml_str(url)
        );
        if *ca {
            let _ = writeln!(t, "ca_file = {}", toml_str(&secret(GITLAB_CA)));
        }
        let _ = write!(
            t,
            "\n[host.sync_identity]\ncred_kind = \"pat\"\nsecret = {}\n\
             scopes = [\"read_api\", \"sudo\", \"read_repository\"]\n",
            toml_str(&format!("file:{}", secret(GITLAB_TOKEN)))
        );
    }
    if let Some(w) = &s.bbc_workspace {
        let _ = write!(
            t,
            "\n# operator guide §2.2.3 (ops/pilot/bitbucket-cloud.toml.example): a\n\
             # workspace administrator for permissions, a member for inventory and git.\n\
             [[host]]\nid = \"bbc\"\nkind = \"bbc\"\nbase_url = \"https://api.bitbucket.org\"\n\
             webhooks = false\n\
             \n[host.sync_identity]\ncred_kind = \"api_token\"\nsecret = {perms}\n\
             \n[host.bbc]\nworkspaces = [{w}]\n\
             \n[host.bbc.inventory_identity]\ncred_kind = \"api_token\"\nsecret = {inv}\n",
            perms = toml_str(&format!("file:{}", secret(BBC_PERMS_TOKEN))),
            w = toml_str(w),
            inv = toml_str(&format!("file:{}", secret(BBC_INVENTORY_TOKEN))),
        );
    }
    if let Some(f) = &s.host_file {
        // Secrets are named at the daemon's path; this rendering's own.
        let from = format!("{CONTAINER_CONF}/{SECRETS_DIR}/");
        let to = format!("{}/", conf.join(SECRETS_DIR).to_string_lossy());
        let _ = write!(
            t,
            "\n# --host-file (only [[host]] tables are accepted)\n{}\n",
            f.replace(&from, &to).trim_end()
        );
    }
    t
}

/// The kept trial end of an earlier `init --team` in `conf`, if any.
fn kept_trial_end(conf: &Path) -> Option<String> {
    let text = fs::read_to_string(conf.join(CONFIG_FILE)).ok()?;
    let t: toml::Table = toml::from_str(&text).ok()?;
    t.get("auth")?
        .get("trial_ends")?
        .as_str()
        .map(str::to_string)
}

/// The trial end `init --team` writes: the given date, else the kept one
/// while it is still ahead, else today + [`DEFAULT_TRIAL_DAYS`]. Refused
/// when past or more than [`crate::config::MAX_TRIAL_DAYS`] ahead.
pub fn team_trial_end(given: Option<&str>, kept: Option<&str>, now_ms: i64) -> Result<String> {
    let max = now_ms + (crate::config::MAX_TRIAL_DAYS + 1) * DAY_MS;
    let ok = |t: &str| crate::config::trial_end_ms(t).is_some_and(|e| e > now_ms && e <= max);
    let kept_ms = kept.and_then(crate::config::trial_end_ms);
    match given {
        Some(t) => {
            let end =
                crate::config::trial_end_ms(t).context("--trial-ends must be a date YYYY-MM-DD")?;
            ensure!(end > now_ms, "--trial-ends {t} is already past");
            ensure!(
                end <= max,
                "--trial-ends {t} is more than {} days ahead (the most a trial may run; extend it \
                 later with a new date and `principal extend --all`)",
                crate::config::MAX_TRIAL_DAYS
            );
            // Review LOW-2: tokens already issued keep their expiry, so an
            // earlier end would not shorten them.
            if let (Some(k), Some(k_ms)) = (kept, kept_ms) {
                ensure!(
                    end >= k_ms,
                    "--trial-ends {t} is earlier than the kept trial end {k}: member tokens already \
                     issued keep their expiry, so it would not shorten them. To end the trial \
                     sooner, `principal revoke` the members (`principal list` shows each expiry)"
                );
            }
            Ok(t.to_string())
        }
        None => match kept {
            Some(k) if ok(k) => Ok(k.to_string()),
            // Review LOW-3: an ended trial is not renewed without a date.
            Some(k) if kept_ms.is_some_and(|e| e <= now_ms) => bail!(
                "the trial ended {k}: pass --trial-ends YYYY-MM-DD (at most {} days ahead) to start \
                 a new one, then `principal extend --all --until <date>` (or `principal rotate`) \
                 for the members who should keep working",
                crate::config::MAX_TRIAL_DAYS
            ),
            _ => Ok(crate::config::ms_date(now_ms + DEFAULT_TRIAL_DAYS * DAY_MS)),
        },
    }
}

/// The 32-byte enrollment key: kept, or made once. Never replaced here
/// (a new key suspends every member: `rotate-enrollment-key`).
fn ensure_enroll_key(secrets: &Path) -> Result<()> {
    let p = secrets.join(ENROLL_KEY);
    match lstat(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write_new(&p, &crate::enroll_cli::new_key_bytes()?)
        }
        _ => {
            let b = lanternfish_scm::secfile::read_checked(
                &p,
                lanternfish_scm::secfile::FileClass::Secret {
                    allow_group_read: false,
                },
            )
            .with_context(|| format!("the kept enrollment key {}", p.display()))?;
            ensure!(
                b.len() == 32,
                "the kept enrollment key {} is not 32 bytes",
                p.display()
            );
            Ok(())
        }
    }
}

/// The certificate: kept when it was made for this `name`, else made
/// (always with `rotate`). A kept certificate for another name is
/// refused: replacing it would break every member's pin unannounced.
fn ensure_cert(secrets: &Path, name: &str, rotate: bool, now_ms: i64) -> Result<bool> {
    let have = [TLS_CERT, TLS_KEY, TLS_NAME]
        .iter()
        .all(|f| lstat(&secrets.join(f)).is_ok());
    if have && !rotate {
        let kept = fs::read_to_string(secrets.join(TLS_NAME)).unwrap_or_default();
        let kept = kept.trim_end();
        ensure!(
            kept == name,
            "the kept certificate was made for {:?}, not --name {name}: pass --rotate-cert to make a \
             new one (every member then runs `lfrg setup --repin` with the new fingerprint)",
            printable(kept)
        );
        return Ok(false);
    }
    let c = crate::selfcert::generate(name, now_ms.div_euclid(1000))?;
    replace(secrets, TLS_KEY, c.key_pem.as_bytes())?;
    replace(secrets, TLS_CERT, c.cert_pem.as_bytes())?;
    replace(secrets, TLS_NAME, format!("{name}\n").as_bytes())?;
    Ok(true)
}

/// Where `init --team` stages its writes (inside `--conf`, `0700`).
const TEAM_STAGE_DIR: &str = ".team-stage";

/// Remove a staging directory left by an interrupted run (never following
/// a symlink).
fn remove_stage(stage: &Path) -> Result<()> {
    match lstat(stage) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("reading {}", stage.display())),
        Ok(m) if m.is_dir() => {
            fs::remove_dir_all(stage).with_context(|| format!("removing {}", stage.display()))
        }
        Ok(_) => fs::remove_file(stage).with_context(|| format!("removing {}", stage.display())),
    }
}

/// The regular files directly in `dir` (no symlink followed), with their
/// permission bits.
fn regular_files(dir: &Path) -> Result<Vec<(String, u32)>> {
    let mut v = Vec::new();
    for e in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let e = e?;
        let m = lstat(&e.path())?;
        if m.is_file()
            && let Some(n) = e.file_name().to_str()
        {
            v.push((n.to_string(), m.mode() & 0o7777));
        }
    }
    v.sort();
    Ok(v)
}

/// Copy a regular file with its permission bits (so the staged checks see
/// what the real file would give).
fn copy_keeping_mode(from: &Path, to: &Path) -> Result<()> {
    let m = lstat(from)?;
    let body = fs::read(from).with_context(|| format!("reading {}", from.display()))?;
    write_new(to, &body)?;
    fs::set_permissions(
        to,
        std::os::unix::fs::PermissionsExt::from_mode(m.mode() & 0o7777),
    )?;
    Ok(())
}

/// `quickstart init --team` (design `team-eval.md` §2.1). `input` is the
/// team input ([`read_team_input`]). The input is checked first; then
/// every write is staged and the config validated as `check-config` would
/// against the staged files; only a run that passes changes `--conf`
/// (review M-3).
pub fn init_team(opts: &InitOpts, team: &TeamOpts, input: &mut dyn Read) -> Result<TeamSummary> {
    ensure!(
        !opts.local && opts.urls.is_empty(),
        "--team refuses --repos and --url: plain-git repositories are granted per principal, and \
         enrolled principals have no grants (use --gitlab, --bbc-workspace or --host-file)"
    );
    ensure!(opts.port != 0, "--port must be 1..65535");
    ensure!(
        opts.conf_mount.is_absolute() && opts.data_dir.is_absolute(),
        "--conf-mount and --data-dir must be absolute"
    );
    ensure!(
        valid_team_name(&team.name),
        "--name must be a lowercase DNS name (search.corp.example) or an IPv4 address: the \
         name members' agents and browsers use"
    );
    let now = lanternfish_scm::model::UnixMillis::now().0;
    let mut files = read_team_input(input)?;

    let gitlab = match &team.gitlab {
        Some(u) => {
            ensure!(
                u.starts_with("https://") && u.len() <= MAX_URL_BYTES,
                "--gitlab must be the instance's https:// URL"
            );
            // A user or password in the URL would be written into the
            // config (quickstart.sh refuses it too; this is the one-shot's
            // own rule). Never echoed.
            ensure!(
                !u.contains(['@', '?', '#'])
                    && !u.chars().any(|c| c.is_whitespace() || c.is_control()),
                "--gitlab must be the instance's plain https:// URL (no user, password, query or \
                 fragment; the sync token goes in --sync-token-file)"
            );
            let tok = files
                .remove(GITLAB_TOKEN)
                .context("--gitlab needs --sync-token-file (the sync administrator's PAT)")?;
            let tok = credential("--sync-token-file", &tok)?;
            let ca = files.remove(GITLAB_CA);
            Some((u.trim_end_matches('/').to_string(), tok, ca))
        }
        None => None,
    };
    let bbc = match &team.bbc_workspace {
        Some(w) => {
            let p = files.remove(BBC_PERMS_TOKEN).context(
                "--bbc-workspace needs --bbc-perms-token-file (the workspace administrator's API token)",
            )?;
            let i = files.remove(BBC_INVENTORY_TOKEN).context(
                "--bbc-workspace needs --bbc-inventory-token-file (the member account's API token)",
            )?;
            Some((
                w.clone(),
                credential("--bbc-perms-token-file", &p)?,
                credential("--bbc-inventory-token-file", &i)?,
            ))
        }
        None => None,
    };
    for (f, flag) in [
        (GITLAB_TOKEN, "--sync-token-file without --gitlab"),
        (GITLAB_CA, "--ca-file without --gitlab"),
        (
            BBC_PERMS_TOKEN,
            "--bbc-perms-token-file without --bbc-workspace",
        ),
        (
            BBC_INVENTORY_TOKEN,
            "--bbc-inventory-token-file without --bbc-workspace",
        ),
    ] {
        ensure!(!files.contains_key(f), "{flag}");
    }
    let host_file = match files.remove(HOSTS_FILE) {
        Some(b) => Some(host_fragment(&b)?),
        None => None,
    };
    // What is left: the secrets a --host-file names.
    for n in files.keys() {
        ensure!(
            host_file.is_some(),
            "a host secret ({n}) without --host-file"
        );
        ensure!(
            !RESERVED_SECRETS.contains(&n.as_str()),
            "a host secret may not be named {n} (the quick start's own file)"
        );
    }
    ensure!(
        gitlab.is_some() || bbc.is_some() || host_file.is_some(),
        "--team needs a permission-aware host: --gitlab, --bbc-workspace or --host-file"
    );
    let trial_ends = team_trial_end(
        team.trial_ends.as_deref(),
        kept_trial_end(&opts.conf).as_deref(),
        now,
    )?;
    let mut hosts = Vec::new();
    if gitlab.is_some() {
        hosts.push("gitlab".to_string());
    }
    if bbc.is_some() {
        hosts.push("bbc".to_string());
    }
    if let Some((_, ids)) = &host_file {
        hosts.extend(ids.iter().cloned());
    }
    let spec = TeamSpec {
        name: team.name.clone(),
        port: opts.port,
        disk_floor_gb: opts.disk_floor_gb,
        trial_ends: trial_ends.clone(),
        gitlab: gitlab.as_ref().map(|(u, _, ca)| (u.clone(), ca.is_some())),
        bbc_workspace: bbc.as_ref().map(|(w, _, _)| w.clone()),
        host_file: host_file.as_ref().map(|(t, _)| t.clone()),
    };

    check_private_dir("--conf", &opts.conf)?;
    let secrets = opts.conf.join(SECRETS_DIR);
    let have_secrets = match lstat(&secrets) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("reading {}", secrets.display())),
        Ok(_) => {
            check_private_dir("secrets directory", &secrets)?;
            true
        }
    };

    // Review M-3: every write goes to a staged copy of `secrets/` first,
    // and the config is validated against that copy as check-config
    // would. Only a run that passes touches the real files, so a refused
    // run leaves a solo sign-in token, the token file and a pinned
    // certificate exactly as they were.
    let stage = opts.conf.join(TEAM_STAGE_DIR);
    remove_stage(&stage)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&stage)
        .with_context(|| format!("creating {}", stage.display()))?;
    let staged = (|| -> Result<(bool, String)> {
        let st = stage.join(SECRETS_DIR);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&st)
            .with_context(|| format!("creating {}", st.display()))?;
        if have_secrets {
            for (name, _) in regular_files(&secrets)? {
                copy_keeping_mode(&secrets.join(&name), &st.join(&name))?;
            }
        }
        if let Some((_, tok, ca)) = &gitlab {
            replace(&st, GITLAB_TOKEN, tok.as_bytes())?;
            if let Some(ca) = ca {
                replace(&st, GITLAB_CA, ca)?;
            }
        }
        if let Some((_, p, i)) = &bbc {
            replace(&st, BBC_PERMS_TOKEN, p.as_bytes())?;
            replace(&st, BBC_INVENTORY_TOKEN, i.as_bytes())?;
        }
        for (n, b) in &files {
            replace(&st, n, b)?;
        }
        ensure_token(&st, OPS_TOKEN, false)?;
        // No shared sign-in token in team mode (OD3's kept raw token does
        // not exist here): the token file is empty, everyone is enrolled.
        match fs::remove_file(st.join(SIGNIN_TOKEN)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        replace(&st, TOKENS_JSON, br#"{"tokens":[]}"#)?;
        ensure_enroll_key(&st)?;
        let new_cert = ensure_cert(&st, &team.name, team.rotate_cert, now)?;

        // Validate with the paths this process wrote to (review amendment
        // A9). In the one-shot the conf volume is mounted at the daemon's
        // data_dir path, so the check uses a data_dir beside it: the key's
        // "outside data_dir" rule holds for the daemon's real mounts.
        let check = render_team(&spec, &stage, &stage.join(".check-data-dir"));
        let c = Config::parse(&check).context("the generated config does not parse")?;
        c.validate()
            .context("the generated config does not pass check-config")?;
        c.check_startup_files()
            .context("the generated config does not pass check-config")?;
        let text = render_team(&spec, &opts.conf_mount, &opts.data_dir);
        Config::parse(&text).context("the generated config does not parse")?;
        Ok((new_cert, text))
    })();
    let (new_cert, text) = match staged {
        Ok(v) => v,
        Err(e) => {
            let _ = remove_stage(&stage);
            return Err(e);
        }
    };

    // Commit: only files whose bytes or mode changed are moved in (each by
    // one rename); then the sign-in token goes and the config is written.
    // Residual: an I/O failure part way through this step can leave some
    // files new and some old (fail closed: check-config runs before start).
    if !have_secrets {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&secrets)
            .with_context(|| format!("creating {}", secrets.display()))?;
    }
    let st = stage.join(SECRETS_DIR);
    for (name, mode) in regular_files(&st)? {
        let dst = secrets.join(&name);
        let same = lstat(&dst).is_ok_and(|m| {
            m.is_file()
                && m.mode() & 0o7777 == mode
                && fs::read(&dst).ok() == fs::read(st.join(&name)).ok()
        });
        if !same {
            fs::rename(st.join(&name), &dst).with_context(|| format!("renaming into {name}"))?;
        }
    }
    match fs::remove_file(secrets.join(SIGNIN_TOKEN)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    fs::File::open(&secrets)?.sync_all()?;
    replace(&opts.conf, CONFIG_FILE, text.as_bytes())?;
    remove_stage(&stage)?;
    Ok(TeamSummary {
        url: spec.url(),
        hosts,
        trial_ends,
        pin: crate::selfcert::leaf_pin(&secrets.join(TLS_CERT))?,
        new_cert,
    })
}

/// The lines `init --team` prints. Never a token.
pub fn team_summary_lines(s: &TeamSummary, now_ms: i64) -> Vec<String> {
    let mut out = vec![format!(
        "configured: team evaluation at {}; hosts: {}; trial ends {}; certificate: {} {}",
        s.url,
        s.hosts.join(", "),
        s.trial_ends,
        if s.new_cert { "new" } else { "kept" },
        s.pin
    )];
    let host = s
        .url
        .strip_prefix("https://")
        .and_then(|a| a.rsplit_once(':'))
        .map_or("", |(h, _)| h);
    if host == "localhost"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        out.push(format!(
            "warning: --name {host} is a loopback name: only this machine can use the URL and the \
             member bundles; for members on other machines, use a name they reach this machine by"
        ));
    }
    if crate::config::trial_end_ms(&s.trial_ends)
        .is_some_and(|e| e - now_ms <= crate::enroll_cli::EXPIRING_DAYS * DAY_MS)
    {
        out.push(format!(
            "warning: the trial ends {} (3 days or less): run up again with a later --trial-ends \
             and `principal extend --all --until <date>`",
            s.trial_ends
        ));
    }
    out
}

/// `quickstart fingerprint`: the pin of the kept certificate.
pub fn fingerprint(conf: &Path) -> Result<String> {
    let p = conf.join(SECRETS_DIR).join(TLS_CERT);
    ensure!(
        lstat(&p).is_ok(),
        "no certificate in {}: this is not a team quick start (up --team)",
        conf.display()
    );
    crate::selfcert::leaf_pin(&p)
}

// ----------------------------------------------------------------- CLI

/// `lanternfish-daemon quickstart …` (design §3.6; OD5).
// Parsed once per process; `Init`'s team flags make it large, which costs
// nothing here.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, clap::Subcommand)]
pub enum Cmd {
    /// Print a JSON report of the git repositories under --root (directory
    /// entries and lstat only; symlinks are never followed).
    Scan {
        #[arg(long)]
        root: PathBuf,
        /// The name of the root when it is a repository itself.
        #[arg(long)]
        root_name: Option<std::ffi::OsString>,
    },
    /// Generate the quick start's config and tokens into --conf.
    Init {
        /// The conf volume (owned by this uid, mode 0700).
        #[arg(long)]
        conf: PathBuf,
        /// The port published on the host's 127.0.0.1.
        #[arg(long)]
        port: u16,
        /// A scan report: a file, or `-` for stdin.
        #[arg(long)]
        repos_from: Option<PathBuf>,
        /// The git sidecar's port on the shared loopback.
        #[arg(long, default_value_t = 9418)]
        git_port: u16,
        /// A public https:// repository URL (repeatable).
        #[arg(long = "url")]
        urls: Vec<String>,
        #[arg(long, default_value_t = 5)]
        disk_floor_gb: u64,
        /// Replace the sign-in and ops tokens.
        #[arg(long)]
        rotate_token: bool,
        /// Where the daemon mounts the conf volume.
        #[arg(long, default_value = CONTAINER_CONF)]
        conf_mount: PathBuf,
        /// The daemon's data_dir.
        #[arg(long, default_value = CONTAINER_DATA)]
        data_dir: PathBuf,
        /// Team evaluation (TLS, enrolled principals; design team-eval.md
        /// §2): needs --name and a host, refuses --repos-from and --url.
        #[arg(long, requires = "name", conflicts_with_all = ["repos_from", "urls", "rotate_token"])]
        team: bool,
        /// The name members use: a DNS name or an IPv4 address.
        #[arg(long, requires = "team")]
        name: Option<String>,
        /// The trial end, YYYY-MM-DD (default: kept, else 30 days; at most 90).
        #[arg(long, requires = "team")]
        trial_ends: Option<String>,
        /// A GitLab instance's https:// URL (token: team input gitlab.token).
        #[arg(long, requires = "team")]
        gitlab: Option<String>,
        /// A Bitbucket Cloud workspace (tokens: bbc-perms.token,
        /// bbc-inventory.token in the team input).
        #[arg(long, requires = "team")]
        bbc_workspace: Option<String>,
        /// Make a new certificate (members re-pin).
        #[arg(long, requires = "team")]
        rotate_cert: bool,
        /// The team input (the operator's files): a file, or `-` for stdin.
        #[arg(long, requires = "team")]
        team_input: Option<PathBuf>,
    },
    /// Print the stored sign-in token.
    Token {
        #[arg(long)]
        conf: PathBuf,
    },
    /// Print the team certificate's pin (sha256/<hex>).
    Fingerprint {
        #[arg(long)]
        conf: PathBuf,
    },
}

/// Run one `quickstart` subcommand.
pub fn main(cmd: Cmd) -> Result<()> {
    let mut out = std::io::stdout().lock();
    match cmd {
        Cmd::Scan { root, root_name } => {
            let r = scan(&root, root_name.as_deref().map(|n| n.as_bytes()))?;
            writeln!(out, "{}", serde_json::to_string(&r)?)?;
        }
        Cmd::Init {
            conf,
            port,
            repos_from,
            git_port,
            urls,
            disk_floor_gb,
            rotate_token,
            conf_mount,
            data_dir,
            team,
            name,
            trial_ends,
            gitlab,
            bbc_workspace,
            rotate_cert,
            team_input,
        } => {
            if team {
                let opts = InitOpts {
                    conf,
                    port,
                    local: false,
                    git_port,
                    urls,
                    disk_floor_gb,
                    rotate_token: false,
                    conf_mount,
                    data_dir,
                };
                let t = TeamOpts {
                    name: name.unwrap_or_default(),
                    trial_ends,
                    gitlab,
                    bbc_workspace,
                    rotate_cert,
                };
                let s = match team_input.as_deref() {
                    Some(p) if p == Path::new("-") => {
                        init_team(&opts, &t, &mut std::io::stdin().lock())?
                    }
                    Some(p) => init_team(
                        &opts,
                        &t,
                        &mut fs::File::open(p).with_context(|| format!("{}", p.display()))?,
                    )?,
                    None => init_team(&opts, &t, &mut std::io::empty())?,
                };
                for l in team_summary_lines(&s, lanternfish_scm::model::UnixMillis::now().0) {
                    writeln!(out, "{l}")?;
                }
                return Ok(());
            }
            let opts = InitOpts {
                conf,
                port,
                local: repos_from.is_some(),
                git_port,
                urls,
                disk_floor_gb,
                rotate_token,
                conf_mount,
                data_dir,
            };
            let s = match repos_from.as_deref() {
                Some(p) if p == Path::new("-") => init(&opts, &mut std::io::stdin().lock())?,
                Some(p) => init(
                    &opts,
                    &mut fs::File::open(p).with_context(|| format!("{}", p.display()))?,
                )?,
                None => init(&opts, &mut std::io::empty())?,
            };
            for l in summary_lines(&s) {
                writeln!(out, "{l}")?;
            }
        }
        Cmd::Token { conf } => writeln!(out, "{}", token(&conf)?)?,
        Cmd::Fingerprint { conf } => writeln!(out, "{}", fingerprint(&conf)?)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Design `install.md` §8.1 items 1–6 (offline, no network).

    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn opts(conf: &Path) -> InitOpts {
        InitOpts {
            conf: conf.to_path_buf(),
            port: 8765,
            local: true,
            git_port: 9418,
            urls: Vec::new(),
            disk_floor_gb: 5,
            rotate_token: false,
            conf_mount: PathBuf::from(CONTAINER_CONF),
            data_dir: PathBuf::from(CONTAINER_DATA),
        }
    }

    /// A private conf directory inside a fresh temp dir.
    fn conf_dir() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let c = d.path().join("conf");
        fs::DirBuilder::new().mode(0o700).create(&c).unwrap();
        (d, c)
    }

    fn report(repos: &[(&str, bool)]) -> String {
        let r = ScanReport {
            format: SCAN_FORMAT,
            repos: repos
                .iter()
                .map(|(p, bare)| ScanRepo {
                    path: p.to_string(),
                    git_dir: if *bare {
                        p.to_string()
                    } else {
                        format!("{p}/.git")
                    },
                    bare: *bare,
                    root: false,
                })
                .collect(),
            skipped: Vec::new(),
            done: true,
        };
        serde_json::to_string(&r).unwrap()
    }

    fn run_init(o: &InitOpts, scan: &str) -> Result<InitSummary> {
        init(o, &mut scan.as_bytes())
    }

    fn mode(p: &Path) -> u32 {
        fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap()
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// The config as the daemon would load it, with the conf mount pointed
    /// at `conf` (where the secrets really are).
    fn relocated(conf: &Path) -> Config {
        let text = read(&conf.join(CONFIG_FILE)).replace(
            &format!("{CONTAINER_CONF}/"),
            &format!("{}/", conf.display()),
        );
        Config::parse(&text).unwrap()
    }

    // ---------------------------------------------------- 1. token

    #[test]
    fn tokens_are_random_base64url_and_hashed() {
        let t = new_token().unwrap();
        assert_eq!(t.len(), TOKEN_LEN);
        assert!(valid_token(&t), "{t}");
        let (_a, ca) = conf_dir();
        let (_b, cb) = conf_dir();
        run_init(&opts(&ca), &report(&[("api", false)])).unwrap();
        run_init(&opts(&cb), &report(&[("api", false)])).unwrap();
        let (ta, tb) = (token(&ca).unwrap(), token(&cb).unwrap());
        assert_ne!(ta, tb, "two installs, two tokens");
        assert!(valid_token(&ta) && valid_token(&tb));
        assert_eq!(
            read(&ca.join("secrets/signin.token")),
            ta,
            "token prints it"
        );
        let ops = read(&ca.join("secrets/ops.token"));
        assert!(valid_token(&ops) && ops != ta);
        let j: serde_json::Value =
            serde_json::from_str(&read(&ca.join("secrets/tokens.json"))).unwrap();
        assert_eq!(
            j["tokens"][0]["blake3"],
            lanternfish_server::principal::token_hash_hex(&ta)
        );
        assert_eq!(j["tokens"][0]["principal"]["id"], PRINCIPAL);
        assert_eq!(j["tokens"].as_array().unwrap().len(), 1);
        // The static token file the daemon reads accepts it.
        lanternfish_server::principal::StaticTokens::from_json_str(&j.to_string()).unwrap();
    }

    // ---------------------------------------------- 2. idempotence

    #[test]
    fn rerun_keeps_tokens_and_rotation_replaces_them() {
        let (_d, c) = conf_dir();
        let s = run_init(&opts(&c), &report(&[("api", false)])).unwrap();
        assert!(s.new_token);
        let (t1, o1, h1) = (
            token(&c).unwrap(),
            read(&c.join("secrets/ops.token")),
            read(&c.join("secrets/tokens.json")),
        );
        let mut o = opts(&c);
        o.port = 9999;
        let s = run_init(&o, &report(&[("api", false), ("web", true)])).unwrap();
        assert!(!s.new_token);
        assert_eq!(token(&c).unwrap(), t1);
        assert_eq!(read(&c.join("secrets/ops.token")), o1);
        assert_eq!(read(&c.join("secrets/tokens.json")), h1);
        let cfg = read(&c.join(CONFIG_FILE));
        assert!(cfg.contains("http://127.0.0.1:9999") && cfg.contains("/web\""));

        o.rotate_token = true;
        let s = run_init(&o, &report(&[("api", false)])).unwrap();
        assert!(s.new_token);
        let t2 = token(&c).unwrap();
        assert_ne!(t2, t1);
        assert_ne!(read(&c.join("secrets/ops.token")), o1);
        let h2 = read(&c.join("secrets/tokens.json"));
        assert!(!h2.contains(&lanternfish_server::principal::token_hash_hex(&t1)));
        assert!(h2.contains(&lanternfish_server::principal::token_hash_hex(&t2)));
        // No temporary file is left behind.
        assert_eq!(
            entries(&c.join("secrets")),
            ["ops.token", "signin.token", "tokens.json"]
        );
        assert_eq!(entries(&c), [CONFIG_FILE, SECRETS_DIR]);
    }

    #[test]
    fn a_malformed_stored_token_is_refused_not_reused() {
        let (_d, c) = conf_dir();
        run_init(&opts(&c), &report(&[("api", false)])).unwrap();
        fs::write(c.join("secrets/signin.token"), "short").unwrap();
        let e = run_init(&opts(&c), &report(&[("api", false)])).unwrap_err();
        assert!(format!("{e:#}").contains("--rotate-token"), "{e:#}");
        assert!(token(&c).is_err());
        let mut o = opts(&c);
        o.rotate_token = true;
        run_init(&o, &report(&[("api", false)])).unwrap();
        assert!(valid_token(&token(&c).unwrap()));
    }

    // ---------------------------------------------------- 3. modes

    #[test]
    fn files_are_private_and_a_shared_conf_is_refused() {
        let (_d, c) = conf_dir();
        run_init(&opts(&c), &report(&[("api", false)])).unwrap();
        assert_eq!(mode(&c.join("secrets")), 0o700);
        for f in [
            "secrets/signin.token",
            "secrets/ops.token",
            "secrets/tokens.json",
        ] {
            assert_eq!(mode(&c.join(f)), 0o600, "{f}");
        }
        assert_eq!(mode(&c.join(CONFIG_FILE)), 0o600);
        // A token file someone else could read is not read (secfile).
        fs::set_permissions(
            c.join("secrets/signin.token"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(token(&c).is_err());

        for m in [0o750, 0o705, 0o770, 0o755] {
            let (_d, c) = conf_dir();
            fs::set_permissions(&c, fs::Permissions::from_mode(m)).unwrap();
            let e = run_init(&opts(&c), &report(&[("api", false)])).unwrap_err();
            assert!(format!("{e:#}").contains("must be 0700"), "{m:o}: {e:#}");
            assert!(entries(&c).is_empty(), "{m:o}: nothing written");
        }
        // Owned by another uid.
        let (_d, c) = conf_dir();
        let me = lanternfish_scm::secfile::Ids::current().euid;
        check_private_dir_as("--conf", &c, me).unwrap();
        let e = check_private_dir_as("--conf", &c, me.wrapping_add(1)).unwrap_err();
        assert!(e.to_string().contains("is owned by uid"), "{e}");
        // A symlink to a private directory is refused, and nothing is
        // written through it.
        let (_d2, real) = conf_dir();
        let link = c.parent().unwrap().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let e = run_init(&opts(&link), &report(&[("api", false)])).unwrap_err();
        assert!(format!("{e:#}").contains("not a directory"), "{e:#}");
        assert!(entries(&real).is_empty());
        // A secrets/ that others can enter is refused too.
        let (_d, c) = conf_dir();
        fs::DirBuilder::new()
            .mode(0o755)
            .create(c.join("secrets"))
            .unwrap();
        fs::set_permissions(c.join("secrets"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(run_init(&opts(&c), &report(&[("api", false)])).is_err());
        assert!(entries(&c.join("secrets")).is_empty());
    }

    // --------------------------------------------------- 4. config

    fn check_invariants(c: &Path, cfg: &Config, n: usize) {
        let text = read(&c.join(CONFIG_FILE));
        for bad in ["visibility", "anonymous_public", "allowed_hosts"] {
            assert!(!text.contains(bad), "{bad} in\n{text}");
        }
        for s in ["signin.token", "ops.token"] {
            let v = read(&c.join("secrets").join(s));
            assert!(!text.contains(&v), "a secret value is in the config");
        }
        assert_eq!(cfg.principals.len(), 1);
        assert_eq!(cfg.principals[0].id, PRINCIPAL);
        let repos: Vec<(&str, &str)> = cfg
            .hosts
            .iter()
            .flat_map(|h| h.repos.iter().map(move |r| (h.id.as_str(), r.url.as_str())))
            .collect();
        assert_eq!(repos.len(), n);
        for (h, u) in &repos {
            assert!(
                cfg.grants
                    .iter()
                    .any(|g| g.host == *h && g.repo == *u && g.principals == [PRINCIPAL]),
                "no grant for {u}"
            );
            let r = cfg.host(h).unwrap().repos.iter().find(|r| r.url == *u);
            assert_eq!(
                r.unwrap().visibility,
                crate::config::RepoVisibilityConfig::Private
            );
        }
        assert_eq!(cfg.grants.len(), n);
        assert_eq!(cfg.auth.mode, crate::config::AuthMode::Static);
        assert_eq!(
            cfg.serve.transport,
            crate::config::Transport::PublishedLoopback
        );
        assert!(cfg.serve.allowed_hosts.is_empty());
        assert!(cfg.hosts.iter().all(|h| h.anonymous_public.is_none()));
    }

    #[test]
    fn generated_configs_validate_with_their_invariants() {
        // Local only.
        let (_d, c) = conf_dir();
        let s = run_init(
            &opts(&c),
            &report(&[("api", false), ("tools/cli.git", true)]),
        )
        .unwrap();
        assert_eq!((s.local, s.urls), (2, 0));
        let cfg = relocated(&c);
        cfg.validate().unwrap();
        check_invariants(&c, &cfg, 2);
        let local = cfg.host("local").unwrap();
        assert!(local.allow_insecure_git_protocol);
        assert_eq!(local.base_url, "git://127.0.0.1:9418");
        assert_eq!(local.repos[1].path, "tools/cli");
        assert_eq!(local.repos[1].url, "git://127.0.0.1:9418/tools/cli.git");
        assert!(cfg.host("urls").is_none());

        // URLs only.
        let (_d, c) = conf_dir();
        let mut o = opts(&c);
        o.local = false;
        o.urls = vec![
            "https://git.example.test/org/repo.git".into(),
            "https://other.example.test:8443/a/b".into(),
        ];
        let s = init(&o, &mut std::io::empty()).unwrap();
        assert_eq!((s.local, s.urls), (0, 2));
        let cfg = relocated(&c);
        cfg.validate().unwrap();
        check_invariants(&c, &cfg, 2);
        let h = cfg.host("urls").unwrap();
        assert!(!h.allow_insecure_git_protocol);
        assert_eq!(h.base_url, "https://git.example.test");
        assert_eq!(h.repos[0].path, "git.example.test/org/repo");
        assert_eq!(h.repos[1].path, "other.example.test:8443/a/b");
        assert!(cfg.host("local").is_none());

        // Mixed, with a git port.
        let (_d, c) = conf_dir();
        let mut o = opts(&c);
        o.git_port = 19418;
        o.urls = vec!["https://git.example.test/org/repo".into()];
        run_init(&o, &report(&[("api", false)])).unwrap();
        let cfg = relocated(&c);
        cfg.validate().unwrap();
        check_invariants(&c, &cfg, 2);
        assert_eq!(
            cfg.host("local").unwrap().repos[0].url,
            "git://127.0.0.1:19418/api/.git"
        );
        assert_eq!(
            cfg.serve.ui.as_ref().unwrap().public_url.as_deref(),
            Some("http://127.0.0.1:8765")
        );
        assert_eq!(
            cfg.auth.static_tokens.as_deref(),
            Some(c.join("secrets/tokens.json").as_path())
        );
        // As written: the container's paths.
        let raw = Config::parse(&read(&c.join(CONFIG_FILE))).unwrap();
        assert_eq!(raw.data_dir, Path::new(CONTAINER_DATA));
        assert_eq!(
            raw.auth.static_tokens.as_deref(),
            Some(Path::new("/etc/lanternfish/secrets/tokens.json"))
        );
    }

    #[test]
    fn the_toml_writer_round_trips() {
        let nasty = "a\"b\\c\u{1b}d\ne\tf\u{7f}g'h`i\u{202e}j";
        let t: toml::Table = toml::from_str(&format!("k = {}\n", toml_str(nasty))).unwrap();
        assert_eq!(t["k"].as_str(), Some(nasty));
        // Every string the generator writes comes back from the parse.
        let spec = Spec {
            port: 8765,
            disk_floor_gb: 7,
            local: vec![RepoEntry {
                path: "a/b".into(),
                url: "git://127.0.0.1:9418/a/b/.git".into(),
            }],
            urls: vec![RepoEntry {
                path: "h.example.test/x".into(),
                url: "https://h.example.test/x.git".into(),
            }],
        };
        let conf = Path::new("/c o\"nf\\");
        let text = render(&spec, conf, Path::new("/d"));
        let c = Config::parse(&text).unwrap();
        assert_eq!(
            c.auth.static_tokens.unwrap(),
            conf.join("secrets/tokens.json")
        );
        assert_eq!(c.index.unwrap().disk_floor_gb, Some(7));
        assert_eq!(c.hosts[0].repos[0].path, "a/b");
        assert_eq!(c.hosts[0].repos[0].url, spec.local[0].url);
        assert_eq!(c.hosts[1].repos[0].path, "h.example.test/x");
        assert_eq!(c.hosts[1].repos[0].url, spec.urls[0].url);
        assert_eq!(c.grants[1].repo, spec.urls[0].url);
    }

    #[test]
    fn bad_scan_input_is_refused_and_nothing_is_written() {
        let ok = report(&[("api", false)]);
        let big = format!("{}{}", " ".repeat(MAX_SCAN_BYTES), ok);
        let cases: Vec<(&str, String)> = vec![
            ("zero repositories", report(&[])),
            ("empty", String::new()),
            ("blank", "\n  \n".into()),
            ("invalid JSON", "not json".into()),
            ("truncated", ok[..ok.len() - 1].to_string()),
            ("cut early", ok[..ok.len() / 2].to_string()),
            ("not done", ok.replace("\"done\":true", "\"done\":false")),
            ("other format", ok.replace("\"format\":1", "\"format\":2")),
            (
                "unknown field",
                ok.replace("\"done\":true", "\"done\":true,\"x\":1"),
            ),
            ("over the cap", big),
            (
                "only invalid names",
                ok.replace("\"api\"", "\"../x\"")
                    .replace("\"api/.git\"", "\"../x/.git\""),
            ),
        ];
        for (what, input) in cases {
            let (_d, c) = conf_dir();
            let e = run_init(&opts(&c), &input).expect_err(what);
            assert!(entries(&c).is_empty(), "{what}: wrote {:?}", entries(&c));
            let m = format!("{e:#}");
            let want = match what {
                "over the cap" => "larger than",
                "zero repositories" | "only invalid names" => "no git repositories found",
                "empty" | "blank" => "is empty",
                "not done" => "not complete",
                "other format" => "format 2",
                _ => "not valid",
            };
            assert!(m.contains(want), "{what}: {m}");
        }
        // No input source at all.
        let (_d, c) = conf_dir();
        let mut o = opts(&c);
        o.local = false;
        assert!(init(&o, &mut std::io::empty()).is_err());
        assert!(entries(&c).is_empty());
    }

    #[test]
    fn init_rechecks_every_scan_entry() {
        // Hand-fed entries that a real scan never prints: each is skipped
        // with a reason, never configured, and printed escaped.
        let r = serde_json::json!({
            "format": 1,
            "repos": [
                {"path": "ok", "git_dir": "ok/.git", "bare": false},
                {"path": "x/../etc", "git_dir": "x/../etc/.git", "bare": false},
                {"path": "ev\u{1b}[31mil", "git_dir": "ev\u{1b}[31mil/.git", "bare": false},
                {"path": "redirect", "git_dir": "elsewhere/.git", "bare": false},
                {"path": "a/b/c/d", "git_dir": "a/b/c/d/.git", "bare": false},
                {"path": "-x", "git_dir": "-x", "bare": true},
                {"path": "dup.git", "git_dir": "dup.git", "bare": true},
                {"path": "dup", "git_dir": "dup/.git", "bare": false},
                {"path": "root", "git_dir": ".git", "bare": false, "root": true},
            ],
            "skipped": [{"path": "\u{1b}]0;pwned\u{7}\nline", "reason": "symlink\u{1b}"}],
            "done": true,
        });
        let (_d, c) = conf_dir();
        let s = run_init(&opts(&c), &r.to_string()).unwrap();
        assert_eq!(s.local, 2, "ok and dup.git: {s:?}");
        let cfg = relocated(&c);
        let paths: Vec<_> = cfg.hosts[0].repos.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["ok", "dup"]);
        let reasons: Vec<_> = s.skipped.iter().map(|k| k.reason.as_str()).collect();
        assert_eq!(
            reasons,
            [
                "symlink\u{1b}",
                "name",
                "name",
                "name",
                "name",
                "name",
                "path_collision",
                "name"
            ]
        );
        let lines = summary_lines(&s).join("\n");
        assert!(
            !lines.bytes().any(|b| b < 0x20 && b != b'\n' || b == 0x7f),
            "{lines:?}"
        );
        assert_eq!(lines.lines().count(), s.skipped.len() + 1);
        assert!(lines.contains("\\u{1b}]0;pwned\\u{7}\\nline (symlink\\u{1b})"));
        assert!(lines.ends_with(
            "configured: 2 repositories (2 local, 0 by URL); skipped: 8; sign-in token: new"
        ));
        assert!(!lines.contains(&token(&c).unwrap()));
    }

    // ----------------------------------------------------- 5. scan

    fn mkrepo(dir: &Path, bare: bool) {
        let g = if bare {
            dir.to_path_buf()
        } else {
            dir.join(".git")
        };
        fs::create_dir_all(g.join("objects")).unwrap();
        fs::create_dir_all(g.join("refs")).unwrap();
        fs::write(g.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(g.join("config"), "[core]\n").unwrap();
    }

    fn skip_of<'a>(r: &'a ScanReport, path: &str) -> Option<&'a ScanSkip> {
        r.skipped.iter().find(|k| k.path == path)
    }

    #[test]
    fn scan_finds_repos_and_names_everything_it_skips() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("tree");
        mkrepo(&t.join("bare.git"), true);
        mkrepo(&t.join("wc"), false);
        mkrepo(&t.join("wc/nested"), false); // inside a working copy
        mkrepo(&t.join("grp/inner.git"), true);
        mkrepo(&t.join("real"), false);
        std::os::unix::fs::symlink(t.join("real"), t.join("link")).unwrap();
        fs::create_dir_all(t.join("wt")).unwrap();
        fs::write(t.join("wt/.git"), "gitdir: /elsewhere\n").unwrap();
        fs::create_dir_all(t.join("half/.git")).unwrap();
        for n in ["has space", "-dash", "..dots", "new\nline", "esc\u{1b}[2J"] {
            mkrepo(&t.join(n), false);
        }
        // Non-UTF-8: APFS refuses such names (EILSEQ); where the file
        // system takes one, it must come out escaped.
        let raw = std::ffi::OsStr::from_bytes(b"bad\xffname");
        let non_utf8 = fs::create_dir(t.join(raw)).is_ok();
        if non_utf8 {
            mkrepo(&t.join(raw), false);
        }
        // Depth: a/b/c is at the limit; the repo at depth 4 is not reached.
        mkrepo(&t.join("a/b/c/deep4"), false);
        mkrepo(&t.join("a/b/three"), false);
        fs::create_dir_all(t.join("a/b/leaf")).unwrap(); // nothing below
        // A repo whose config cannot be read is still found (no reads).
        mkrepo(&t.join("locked"), false);
        fs::set_permissions(
            t.join("locked/.git/config"),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        fs::write(t.join("file.txt"), "x").unwrap();

        let r = scan(&t, None).unwrap();
        let repos: Vec<(&str, &str, bool)> = r
            .repos
            .iter()
            .map(|x| (x.path.as_str(), x.git_dir.as_str(), x.bare))
            .collect();
        let mut sorted = repos.clone();
        sorted.sort();
        assert_eq!(
            sorted,
            [
                ("a/b/three", "a/b/three/.git", false),
                ("bare.git", "bare.git", true),
                ("grp/inner.git", "grp/inner.git", true),
                ("locked", "locked/.git", false),
                ("real", "real/.git", false),
                ("wc", "wc/.git", false),
            ]
        );
        let reason = |p: &str| skip_of(&r, p).map(|k| k.reason.as_str());
        assert_eq!(reason("link"), Some("symlink"));
        assert_eq!(reason("wt"), Some("git_file"));
        assert_eq!(reason("half"), Some("git_dir_incomplete"));
        assert_eq!(reason("has space"), Some("name"));
        assert_eq!(reason("-dash"), Some("name"));
        assert_eq!(reason("..dots"), Some("name"));
        assert_eq!(reason("new\\nline"), Some("name"));
        assert_eq!(reason("esc\\u{1b}[2J"), Some("name"));
        assert_eq!(reason("a/b/c"), Some("depth_limit"));
        assert_eq!(reason("a/b/leaf"), None, "no subdirectory: nothing unseen");
        if non_utf8 {
            assert_eq!(reason("bad\\xffname"), Some("name"));
        }
        assert!(!r.repos.iter().any(|x| x.path.contains("nested")));
        assert!(!r.repos.iter().any(|x| x.path.contains("deep4")));
        assert_eq!(
            r.skipped.len(),
            9 + usize::from(non_utf8),
            "{:?}",
            r.skipped
        );
        // The printed report holds no raw control byte.
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.bytes().any(|b| b < 0x20 || b == 0x7f), "{json:?}");
        // And init configures exactly the repos.
        let (_d, c) = conf_dir();
        let s = run_init(&opts(&c), &json).unwrap();
        assert_eq!(s.local, 6);
        assert_eq!(s.skipped.len(), r.skipped.len());
    }

    #[test]
    fn unreadable_directories_are_named() {
        if lanternfish_scm::secfile::Ids::current().euid == 0 {
            return; // root reads everything
        }
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("tree");
        mkrepo(&t.join("ok"), false);
        mkrepo(&t.join("shut/inside"), false);
        fs::set_permissions(t.join("shut"), fs::Permissions::from_mode(0o000)).unwrap();
        let r = scan(&t, None);
        fs::set_permissions(t.join("shut"), fs::Permissions::from_mode(0o700)).unwrap();
        let r = r.unwrap();
        assert_eq!(r.repos.len(), 1);
        assert_eq!(
            skip_of(&r, "shut").map(|k| k.reason.as_str()),
            Some("unreadable")
        );
    }

    #[test]
    fn escaping_covers_control_and_non_utf8_bytes() {
        assert_eq!(escape_name(b"plain-name_1.0"), "plain-name_1.0");
        assert_eq!(escape_name(b"a\x1bb\nc\td"), "a\\u{1b}b\\nc\\td");
        assert_eq!(escape_name(b"q\"b\\"), "q\\\"b\\\\");
        assert_eq!(escape_name(b"x\xff\xfey"), "x\\xff\\xfey");
        assert_eq!(escape_name("r\u{202e}l".as_bytes()), "r\\u{202e}l");
        assert_eq!(printable("a\\nb\"c"), "a\\nb\"c");
        assert_eq!(printable("a\u{1b}b\u{202e}"), "a\\u{1b}b\\u{202e}");
        for n in [
            &b".."[..],
            b".",
            b"",
            b".git",
            b"-x",
            b"a b",
            b"a/b",
            b"\xff",
        ] {
            assert!(!valid_segment(n), "{n:?}");
        }
        for n in [&b"a"[..], b"a.git", b"A-1_b.c"] {
            assert!(valid_segment(n), "{n:?}");
        }
    }

    #[test]
    fn scan_stops_at_the_cap_and_counts_what_is_left() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("many");
        for i in 0..=MAX_REPOS {
            mkrepo(&t.join(format!("r{i:04}")), true);
        }
        let r = scan(&t, None).unwrap();
        assert_eq!(r.repos.len(), MAX_REPOS);
        let k = r.skipped.last().unwrap();
        assert_eq!(
            (k.path.as_str(), k.reason.as_str(), k.unvisited),
            ("r1000", "cap_reached", Some(1))
        );
        mkrepo(&t.join("r1001"), true);
        mkrepo(&t.join("zz/r"), true);
        let r = scan(&t, None).unwrap();
        assert_eq!(r.skipped.last().unwrap().unvisited, Some(3));
        let (_d, c) = conf_dir();
        let s = run_init(&opts(&c), &serde_json::to_string(&r).unwrap()).unwrap();
        assert!(summary_lines(&s)[0].contains("(cap_reached: 3 directories not visited)"));
    }

    #[test]
    fn a_root_that_is_a_repository() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("checkout");
        mkrepo(&t, false);
        mkrepo(&t.join("sub"), false);
        let r = scan(&t, Some(b"myrepo")).unwrap();
        assert_eq!(
            r.repos,
            [ScanRepo {
                path: "myrepo".into(),
                git_dir: ".git".into(),
                bare: false,
                root: true
            }]
        );
        assert!(r.skipped.is_empty());
        let (_d, c) = conf_dir();
        run_init(&opts(&c), &serde_json::to_string(&r).unwrap()).unwrap();
        let cfg = relocated(&c);
        assert_eq!(cfg.hosts[0].repos[0].path, "myrepo");
        assert_eq!(cfg.hosts[0].repos[0].url, "git://127.0.0.1:9418/.git");
        // Default name: the directory's own; a bad name is skipped.
        assert_eq!(scan(&t, None).unwrap().repos[0].path, "checkout");
        let r = scan(&t, Some(b"bad name\x1b")).unwrap();
        assert!(r.repos.is_empty());
        assert_eq!(r.skipped[0].path, "bad name\\u{1b}");
        // A bare root.
        let b = d.path().join("b.git");
        mkrepo(&b, true);
        let r = scan(&b, Some(b"b")).unwrap();
        assert_eq!((r.repos[0].git_dir.as_str(), r.repos[0].bare), ("", true));
        // A symlink root is refused.
        std::os::unix::fs::symlink(&t, d.path().join("ln")).unwrap();
        assert!(scan(&d.path().join("ln"), None).is_err());
    }

    // ----------------------------------------------- 6. URL rules

    #[test]
    fn url_rules() {
        assert_eq!(
            url_repo_path("https://github.com/org/repo.git").unwrap(),
            "github.com/org/repo"
        );
        assert_eq!(
            url_repo_path("https://h.example.test:8443/a/b/").unwrap(),
            "h.example.test:8443/a/b"
        );
        let long = format!("https://h.example.test/{}", "a".repeat(MAX_URL_BYTES));
        for u in [
            "http://h.example.test/r",
            "git://h.example.test/r",
            "ssh://h.example.test/r",
            "file:///srv/r",
            "/srv/r",
            "h.example.test/r",
            "https://user@h.example.test/r",
            "https://user:pw@h.example.test/r",
            "https://h.example.test/r?x=1",
            "https://h.example.test/r#frag",
            "https://h.example.test/r\u{1b}",
            "https://h.example.test/r\n",
            "https://h.example.test/r x",
            "https://h.example.test/ré",
            "https://h.example.test/r\"",
            "https://h.example.test/r\\",
            "https://h.example.test/r'",
            "https://h.example.test/r`",
            "https://h.example.test/",
            "https://h.example.test",
            "https:///r",
            "https://h.example.test/a/../b",
            "https://h.example.test/a//b",
            "",
            long.as_str(),
        ] {
            assert!(url_repo_path(u).is_err(), "{u:?} accepted");
        }
        // A refusal never echoes a raw control character.
        let e = url_repo_path("https://h.example.test/\u{1b}[2J").unwrap_err();
        assert!(!e.to_string().contains('\u{1b}'), "{e}");
        // Collisions and duplicates, named by position.
        let e = url_entries(&[
            "https://h.example.test/a.git".into(),
            "https://h.example.test/a".into(),
        ])
        .unwrap_err();
        assert!(e.to_string().starts_with("--url number 2: "), "{e}");
        let e = url_entries(&[
            "https://h.example.test/b".into(),
            "https://h.example.test/a".into(),
            "https://h.example.test/a".into(),
        ])
        .unwrap_err();
        assert!(e.to_string().starts_with("--url number 3: "), "{e}");
        // Zero URLs and no scan: refused, nothing written.
        let (_d, c) = conf_dir();
        let mut o = opts(&c);
        o.local = false;
        assert!(init(&o, &mut std::io::empty()).is_err());
        o.urls = vec!["http://h.example.test/r".into()];
        assert!(init(&o, &mut std::io::empty()).is_err());
        assert!(entries(&c).is_empty());
    }

    /// Review finding (install, LOW): a URL that may carry a credential is
    /// refused with the argument's position, and the refusal never echoes
    /// any part of it; nothing is written.
    #[test]
    fn a_credential_in_a_url_is_refused_and_never_echoed() {
        let good = "https://h.example.test/ok.git".to_string();
        for bad in [
            "https://user:s3cr3t@h.example.test/r.git",
            "https://s3cr3t@h.example.test/r.git",
            "https://h.example.test/r.git?private_token=s3cr3t",
            "https://h.example.test/r.git#s3cr3t",
            "http://user:s3cr3t@h.example.test/r.git",
            "https://user:s3cr3t x@h.example.test/r.git",
            "https://user:s3cr3t\u{1b}@h.example.test/r.git",
            "https:/user:s3cr3t@h.example.test/r.git",
            "user:s3cr3t@h.example.test/r.git",
        ] {
            let e = url_entries(&[good.clone(), bad.to_string()]).unwrap_err();
            let shown = format!("{e:#} {e:?}");
            assert!(
                !shown.contains("s3cr3t") && !shown.contains("example.test"),
                "{bad:?}: {shown}"
            );
            assert!(shown.contains("--url number 2"), "{bad:?}: {shown}");
            let (_d, c) = conf_dir();
            let mut o = opts(&c);
            o.local = false;
            o.urls = vec![good.clone(), bad.to_string()];
            let e = init(&o, &mut std::io::empty()).unwrap_err();
            assert!(!format!("{e:#} {e:?}").contains("s3cr3t"), "{e:?}");
            assert!(entries(&c).is_empty(), "{bad:?}: something was written");
        }
    }
}

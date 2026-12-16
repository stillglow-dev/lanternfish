//! The Zoekt adapter (strategy P0.4 / P0.5).
//!
//! - **Build.** Zoekt is built from source at the commit in `ZOEKT_PIN`
//!   (see `scripts/build_zoekt.sh`); binaries live in `~/go/bin`, or in
//!   `$LANTERNFISH_ZOEKT_BIN` when set.
//! - **Index.** One `zoekt-git-index` run per manifest repo, with
//!   `-branches` set to the manifest's full ref names (default branch first,
//!   at most [`MAX_BRANCHES`]), `-file_limit 1048576` to match
//!   `crate::EVAL_RULES`, ctags off, submodules off, and a `-meta` file
//!   that names the repo by its `repo_id`. Zoekt records the branch names
//!   exactly as given, so a result's `Branches` are already full ref names.
//! - **Pinning.** zoekt-git-index indexes branch *names* at whatever they
//!   point to, while every other engine reads the manifest's pinned trees.
//!   Before and after each run, every selected ref of the directory handed
//!   to it must peel to the manifest's commit (`check_pins`); after the
//!   build, and on every reopen, the server's `Branches[].Version` must equal
//!   those pins, which are recorded in the state file. Drift (a mirror
//!   refreshed in place) is an index error, never a different corpus.
//! - **Reftable mirrors.** zoekt-git-index (go-git) cannot open a repo
//!   with the `reftable` ref backend, which the corpus uses for repos whose
//!   refs differ only in case. Such a repo is indexed from a private copy
//!   under `index_dir` (objects hard-linked) converted with
//!   `git refs migrate --ref-format=files`; the copy's refs must equal the
//!   original's exactly, and it is deleted after indexing. Converted repos
//!   are listed in `IndexStats.extra.zoekt_reftable_converted`.
//! - **Search.** A `zoekt-webserver -rpc` child on a free `127.0.0.1` port,
//!   queried through its JSON API (`POST /api/search`). Each file match is
//!   expanded across every branch it reports into `(repo, ref, path, line)`.
//!
//! Zoekt's semantics differ from ours in documented ways; see
//! [`KNOWN_DEVIATIONS`]. The harness reports those as failures like any
//! other, and the deviation list explains them.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use lanternfish_core::{
    Engine, Hit, IndexStats, Manifest, Query, SearchOpts, SearchResult, SearchStats,
    TruncationReason,
};
use serde::{Deserialize, Serialize};

use crate::http;

/// Zoekt's per-repo branch limit (its index format stores a 64-bit mask).
pub const MAX_BRANCHES: usize = 64;

/// The pinned upstream commit; must equal `ZOEKT_PIN` (checked in a test).
pub const ZOEKT_PIN: &str = "04fdd8c03837bb4bc5f4b725da751d6fa4d8cad0";

/// Default wall-time budget per query when `SearchOpts.budget` is unset.
const DEFAULT_WALL_TIME: Duration = Duration::from_secs(60);

/// Match limits for "everything" (exact-recall profile).
const UNLIMITED_MATCHES: u64 = 1 << 40;

/// Default cap on one `/api/search` response body
/// (`$LANTERNFISH_ZOEKT_MAX_RESPONSE_BYTES` overrides it). The body is parsed
/// as it streams in, so this bounds time and Zoekt's output, not our memory;
/// a bigger answer is an adapter error, never a set of false negatives.
pub const DEFAULT_MAX_RESPONSE_BYTES: u64 = 32 << 30;

fn max_response_bytes() -> u64 {
    std::env::var("LANTERNFISH_ZOEKT_MAX_RESPONSE_BYTES")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(DEFAULT_MAX_RESPONSE_BYTES)
}

/// Semantic mismatches between Zoekt and the lanternfish contract. Each one is
/// expected to show up in the fixture run; see `tests/zoekt_fixtures.rs`.
pub const KNOWN_DEVIATIONS: &[&str] = &[
    "case: Zoekt `case:no` uses Go RE2 Unicode simple case folding, so `k` also matches U+212A KELVIN SIGN \
     and `s` matches U+017F LONG S, and `CAFÉ` matches `café`; lanternfish is ASCII-only `(?i-u)` (D3). \
     Effect: extra hits (false positives), never missing ones.",
    "unicode: Go RE2 has no `(?-u)`; `.` and negated classes match a whole UTF-8 code point (or U+FFFD per \
     invalid byte) instead of one byte. The adapter sends `Query::regex_body()` without flags. \
     Effect: possible line differences on non-ASCII content.",
    "binary: Zoekt drops a file with a NUL byte anywhere (lanternfish: only within the first 8 KiB), so \
     `late_nul.txt` style files lose all content hits (false negatives).",
    "small files: Zoekt skips content of files shorter than 3 bytes (`SkipReasonTooSmall`); lanternfish indexes \
     them. Effect: false negatives on 1-2 byte files.",
    "trigram cap: Zoekt skips content of files with more than `-max_trigram_count` (default 20000) distinct \
     trigrams; lanternfish has no such cap. Effect: false negatives on large, varied text files.",
    "lfs / symlinks: Zoekt indexes LFS pointer files and symlink target strings as content; lanternfish makes \
     them path-only (D16). Effect: extra hits.",
    "branches: Zoekt indexes at most 64 branches per repo; refs beyond that (after the default branch) are \
     dropped and recorded in IndexStats.extra.zoekt_dropped_refs. Effect: false negatives on those refs.",
    "non-UTF-8 paths: Zoekt indexes them; lanternfish skips them (`non_utf8_path`). Effect: extra hits with \
     lossy paths.",
    "not-indexed placeholder: for every file it skips (over `-file_limit`, binary, too few or too many \
     trigrams) Zoekt indexes the one-line content `NOT-INDEXED: <reason>` instead, which content queries \
     match as line 1. The adapter drops a file whose only match is exactly that line 1 and counts it in \
     SearchStats.extra.zoekt_not_indexed_files; kept, it would be an extra hit and could hide a real line-1 \
     false negative on a file Zoekt skipped. Effect: none on hits (the skipped content's own hits are still \
     false negatives, per the rules above); a one-line, EOL-less file whose whole content is a placeholder \
     string would lose its hit (a false negative, fail-loud).",
];

/// Where the Zoekt binaries live.
pub fn zoekt_bin_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("LANTERNFISH_ZOEKT_BIN") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
    home.join("go").join("bin")
}

/// True when `zoekt-git-index` and `zoekt-webserver` are installed.
pub fn zoekt_available() -> bool {
    let dir = zoekt_bin_dir();
    dir.join("zoekt-git-index").is_file() && dir.join("zoekt-webserver").is_file()
}

/// What `index` persists for `open`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ZoektState {
    repos_indexed: u64,
    refs_indexed: u64,
    dropped_refs: Vec<String>,
    #[serde(default)]
    reftable_converted: Vec<String>,
    /// [`lanternfish_index::manifest_fingerprint`] of the manifest indexed;
    /// `open` refuses a different (or unrecorded) one.
    #[serde(default)]
    manifest_fingerprint: String,
    /// [`provenance`] of the adapter and Zoekt build that wrote the index;
    /// `open` refuses any other (or an unrecorded) one.
    #[serde(default)]
    provenance: String,
    /// Every (repo, ref, commit) handed to zoekt-git-index, with the commit
    /// the ref pointed at (peeled) when it was indexed; always the manifest's
    /// pinned commit ([`check_pins`]). `open` requires exactly the pinned
    /// refs of the manifest.
    #[serde(default)]
    indexed_refs: Vec<IndexedRef>,
}

/// One ref Zoekt indexed, at the commit it was indexed at.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct IndexedRef {
    repo: String,
    name: String,
    commit: String,
}

/// The refs Zoekt must index for `repo` ([`select_branches`]), each at the
/// manifest's pinned commit.
fn pinned_refs(repo: &lanternfish_core::RepoEntry) -> Vec<IndexedRef> {
    let (branches, _) = select_branches(repo);
    branches
        .into_iter()
        .filter_map(|name| {
            let rf = repo.refs.iter().find(|r| r.name == name)?;
            Some(IndexedRef {
                repo: repo.repo_id.clone(),
                name,
                commit: rf.commit.clone(),
            })
        })
        .collect()
}

/// Require every ref in `pins` to peel to its pinned commit in `git_dir`.
///
/// zoekt-git-index takes branch *names* and indexes whatever they point at
/// when it runs. Every other engine and oracle reads the manifest's pinned
/// trees, so a mirror refreshed in place (`lanternfish-corpus mirror
/// --refresh`) would judge Zoekt on a different corpus. Refuse instead.
fn check_pins(git_dir: &Path, pins: &[IndexedRef]) -> anyhow::Result<()> {
    let tips: BTreeMap<String, String> = lanternfish_core::GitRepo::open(git_dir)?
        .list_refs()?
        .into_iter()
        .map(|r| (r.name, r.commit))
        .collect();
    let drift: Vec<String> = pins
        .iter()
        .filter(|p| tips.get(&p.name) != Some(&p.commit))
        .map(|p| {
            format!(
                "{}@{}: pinned {}, mirror has {}",
                p.repo,
                p.name,
                p.commit,
                tips.get(&p.name).map_or("no such ref", String::as_str)
            )
        })
        .collect();
    if !drift.is_empty() {
        bail!(
            "{}: {} ref(s) no longer at the manifest's pinned commit, so Zoekt would index a \
             different corpus; re-pin the manifest or restore the mirror:\n  {}",
            git_dir.display(),
            drift.len(),
            drift.join("\n  ")
        );
    }
    Ok(())
}

/// Version of this adapter's indexing (flags, branch selection, reftable
/// handling). Bump it with any change that could change what is indexed.
const ZOEKT_ADAPTER_VERSION: &str = "zoekt-adapter-1";

/// What a Zoekt index must record to be reopened: the adapter version, the
/// Zoekt pin, and the fingerprint of the rules the `-file_limit` flag
/// derives from ([`crate::EVAL_RULES`]).
fn provenance() -> String {
    format!(
        "{ZOEKT_ADAPTER_VERSION}|zoekt={ZOEKT_PIN}|skip_rules={}",
        crate::EVAL_RULES.fingerprint()
    )
}

impl ZoektState {
    /// Refuse an index built for another manifest or by another adapter.
    fn check(&self, manifest: &Manifest, state_path: &Path) -> anyhow::Result<()> {
        let want = lanternfish_index::manifest_fingerprint(manifest);
        if self.manifest_fingerprint != want {
            bail!(
                "{} was built for manifest {:?}, not {want:?}; rebuild it (drop --reuse-index)",
                state_path.display(),
                self.manifest_fingerprint
            );
        }
        let want = provenance();
        if self.provenance != want {
            bail!(
                "{} was built by another adapter, Zoekt build or skip rules ({:?}, now \
                 {want:?}); rebuild it (drop --reuse-index)",
                state_path.display(),
                self.provenance
            );
        }
        let want: Vec<IndexedRef> = manifest.repos.iter().flat_map(pinned_refs).collect();
        if self.indexed_refs != want {
            bail!(
                "{} records {} indexed (ref, commit) pairs that differ from the manifest's {} \
                 pinned ones; rebuild it (drop --reuse-index)",
                state_path.display(),
                self.indexed_refs.len(),
                want.len()
            );
        }
        Ok(())
    }
}

/// `%(objectname) %(refname)` for every ref, sorted.
fn ref_listing(git_dir: &Path) -> anyhow::Result<String> {
    let out = lanternfish_core::git::git_cmd(git_dir)
        .args(["for-each-ref", "--format=%(objectname) %(refname)"])
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("listing refs of {}", git_dir.display()))?;
    if !out.status.success() {
        bail!(
            "git for-each-ref failed in {}: {}",
            git_dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut lines: Vec<&str> = std::str::from_utf8(&out.stdout)?.lines().collect();
    lines.sort_unstable();
    Ok(lines.join("\n"))
}

/// The repository's ref storage format (`files` or `reftable`).
fn ref_format(git_dir: &Path) -> anyhow::Result<String> {
    let out = lanternfish_core::git::git_cmd(git_dir)
        .args(["rev-parse", "--show-ref-format"])
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("reading the ref format of {}", git_dir.display()))?;
    if !out.status.success() {
        bail!(
            "git rev-parse --show-ref-format failed in {}: {}",
            git_dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Copy the repository at `src` to `dst`: files under `objects/` are
/// hard-linked when possible (they are immutable), everything else is
/// copied. Symlinks are refused (a mirror has none).
fn copy_repo(src: &Path, dst: &Path) -> anyhow::Result<()> {
    fn walk(src: &Path, dst: &Path, in_objects: bool) -> anyhow::Result<()> {
        fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
        for e in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
            let e = e?;
            let ty = e.file_type()?;
            let (from, to) = (e.path(), dst.join(e.file_name()));
            let objects = in_objects || e.file_name() == "objects";
            if ty.is_dir() {
                walk(&from, &to, objects)?;
            } else if ty.is_file() {
                if !(objects && fs::hard_link(&from, &to).is_ok()) {
                    fs::copy(&from, &to).with_context(|| {
                        format!("copying {} to {}", from.display(), to.display())
                    })?;
                }
            } else {
                bail!("unexpected non-file {} in a mirror", from.display());
            }
        }
        Ok(())
    }
    walk(src, dst, false)
}

/// A git dir zoekt-git-index can open for `mirror`: the mirror itself, or
/// for a reftable mirror, a private copy at `copy` converted to the files
/// backend (refs are then all in `packed-refs`, so refs that differ only
/// in case cannot collide even on a case-insensitive file system). Returns
/// the path and whether it is a converted copy.
fn zoekt_readable(mirror: &Path, copy: &Path) -> anyhow::Result<(PathBuf, bool)> {
    let format = ref_format(mirror)?;
    match format.as_str() {
        "files" => return Ok((mirror.to_path_buf(), false)),
        "reftable" => {}
        other => bail!("{}: unknown ref format {other:?}", mirror.display()),
    }
    if copy.exists() {
        fs::remove_dir_all(copy).with_context(|| format!("clearing {}", copy.display()))?;
    }
    copy_repo(mirror, copy)?;
    let out = lanternfish_core::git::git_cmd(copy)
        .args(["refs", "migrate", "--ref-format=files"])
        .stderr(Stdio::piped())
        .output()
        .context("running git refs migrate")?;
    if !out.status.success() {
        bail!(
            "git refs migrate --ref-format=files failed for a copy of {}: {}",
            mirror.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let (want, got) = (ref_listing(mirror)?, ref_listing(copy)?);
    if want != got {
        bail!(
            "converting {} to the files ref backend changed its refs; refusing to index it",
            mirror.display()
        );
    }
    Ok((copy.to_path_buf(), true))
}

const STATE_FILE: &str = "zoekt-state.json";

/// A running `zoekt-webserver`.
#[derive(Debug)]
struct Server {
    child: Child,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The Zoekt engine adapter (engine name `zoekt`).
#[derive(Debug)]
pub struct ZoektEngine {
    bin_dir: PathBuf,
    server: Mutex<Option<Server>>,
    addr: Option<SocketAddr>,
}

impl Default for ZoektEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ZoektEngine {
    /// An adapter using the binaries in [`zoekt_bin_dir`].
    pub fn new() -> Self {
        ZoektEngine {
            bin_dir: zoekt_bin_dir(),
            server: Mutex::new(None),
            addr: None,
        }
    }

    fn bin(&self, name: &str) -> anyhow::Result<PathBuf> {
        let p = self.bin_dir.join(name);
        if !p.is_file() {
            bail!(
                "{} not found; build Zoekt with crates/lanternfish-harness/scripts/build_zoekt.sh \
                 (or set LANTERNFISH_ZOEKT_BIN)",
                p.display()
            );
        }
        Ok(p)
    }

    fn shards_dir(index_dir: &Path) -> PathBuf {
        index_dir.join("shards")
    }

    /// Start the webserver over `index_dir/shards` and wait until it lists
    /// `expected_repos` repositories.
    fn start_server(&mut self, index_dir: &Path, expected_repos: u64) -> anyhow::Result<()> {
        self.stop_server();
        let exe = self.bin("zoekt-webserver")?;
        let port = free_port()?;
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
        let log_path = index_dir.join("zoekt-webserver.log");
        let log = fs::File::create(&log_path)
            .with_context(|| format!("creating {}", log_path.display()))?;
        let home = index_dir.join("home");
        fs::create_dir_all(&home).with_context(|| format!("creating {}", home.display()))?;
        let mut cmd = Command::new(&exe);
        lanternfish_core::git::scrub_env(&mut cmd);
        let child = cmd
            .env("HOME", &home)
            .arg("-index")
            .arg(Self::shards_dir(index_dir))
            .arg("-listen")
            .arg(addr.to_string())
            .args(["-rpc", "-html=false"])
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .with_context(|| format!("starting {}", exe.display()))?;
        let server = Server { child };
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(n) = list_repos(addr) {
                if n >= expected_repos {
                    break;
                }
            }
            if Instant::now() > deadline {
                bail!(
                    "zoekt-webserver did not load {expected_repos} repos within 60s; see {}",
                    log_path.display()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.addr = Some(addr);
        *self
            .server
            .lock()
            .map_err(|_| anyhow::anyhow!("server lock poisoned"))? = Some(server);
        Ok(())
    }

    fn stop_server(&mut self) {
        if let Ok(mut s) = self.server.lock() {
            *s = None;
        }
        self.addr = None;
    }
}

impl Engine for ZoektEngine {
    fn name(&self) -> &str {
        "zoekt"
    }

    fn index(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<IndexStats> {
        let started = Instant::now();
        let exe = self.bin("zoekt-git-index")?;
        self.stop_server();
        let shards = Self::shards_dir(index_dir);
        let meta_dir = index_dir.join("meta");
        let logs = index_dir.join("logs");
        let converted_dir = index_dir.join("files-backend");
        let home = index_dir.join("home");
        fs::create_dir_all(&home).with_context(|| format!("creating {}", home.display()))?;
        for d in [&shards, &meta_dir, &logs] {
            fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        let git_dir_parent = lanternfish_core::git::git_binary()
            .parent()
            .map(Path::to_path_buf);
        let path_env = match (git_dir_parent, std::env::var_os("PATH")) {
            (Some(g), Some(p)) => {
                let mut parts = vec![g];
                parts.extend(std::env::split_paths(&p));
                std::env::join_paths(parts)?
            }
            (Some(g), None) => g.into_os_string(),
            (None, Some(p)) => p,
            (None, None) => "/usr/bin:/bin".into(),
        };
        let parallelism = std::thread::available_parallelism().map_or(1, |n| n.get());
        let mut state = ZoektState {
            manifest_fingerprint: lanternfish_index::manifest_fingerprint(manifest),
            provenance: provenance(),
            ..ZoektState::default()
        };
        // TODO: index repos concurrently (each zoekt-git-index already uses
        // -parallelism internally, but small repos leave cores idle).
        for (i, repo) in manifest.repos.iter().enumerate() {
            let (branches, dropped) = select_branches(repo);
            if branches.is_empty() {
                continue;
            }
            state
                .dropped_refs
                .extend(dropped.into_iter().map(|r| format!("{}@{r}", repo.repo_id)));
            let meta = meta_dir.join(format!("{i:06}.json"));
            fs::write(
                &meta,
                serde_json::to_vec(&serde_json::json!({ "Name": repo.repo_id }))?,
            )
            .with_context(|| format!("writing {}", meta.display()))?;
            let (git_dir, converted) = zoekt_readable(
                &repo.mirror_path,
                &converted_dir.join(format!("{i:06}.git")),
            )
            .with_context(|| format!("preparing {} for zoekt", repo.repo_id))?;
            if converted {
                state.reftable_converted.push(repo.repo_id.clone());
            }
            let pins = pinned_refs(repo);
            check_pins(&git_dir, &pins)
                .with_context(|| format!("refusing to index {} with zoekt", repo.repo_id))?;
            let log_path = logs.join(format!("{i:06}.log"));
            let log = fs::File::create(&log_path)?;
            let mut cmd = Command::new(&exe);
            // zoekt-git-index runs `git cat-file` itself, so it gets the same
            // cleared environment as hardened git, the hardening config as
            // GIT_CONFIG_* variables, and a scratch HOME.
            lanternfish_core::git::scrub_env(&mut cmd);
            let status = cmd
                .arg("-index")
                .arg(&shards)
                .arg("-branches")
                .arg(branches.join(","))
                .arg("-file_limit")
                .arg(crate::EVAL_RULES.max_file_size.to_string())
                .args(["-disable_ctags", "-submodules=false", "-incremental=false"])
                .arg("-parallelism")
                .arg(parallelism.to_string())
                .arg("-meta")
                .arg(&meta)
                .arg(&git_dir)
                .env("PATH", &path_env)
                .env("HOME", &home)
                .envs(lanternfish_core::git::hardened_config_env())
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log)
                .status()
                .with_context(|| format!("running {}", exe.display()))?;
            if !status.success() {
                let tail = fs::read_to_string(&log_path).unwrap_or_default();
                let tail: Vec<&str> = tail.lines().rev().take(10).collect();
                bail!(
                    "zoekt-git-index failed for {} ({status}):\n{}",
                    repo.repo_id,
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                );
            }
            // A ref moved while zoekt-git-index ran (a concurrent refresh)
            // could have been indexed at either commit.
            check_pins(&git_dir, &pins)
                .with_context(|| format!("{} changed while zoekt indexed it", repo.repo_id))?;
            if converted {
                fs::remove_dir_all(&git_dir)
                    .with_context(|| format!("removing {}", git_dir.display()))?;
            }
            state.indexed_refs.extend(pins);
            state.repos_indexed += 1;
            state.refs_indexed += branches.len() as u64;
        }
        if converted_dir.exists() {
            fs::remove_dir_all(&converted_dir)
                .with_context(|| format!("removing {}", converted_dir.display()))?;
        }
        let state_path = index_dir.join(STATE_FILE);
        fs::write(&state_path, serde_json::to_vec_pretty(&state)?)
            .with_context(|| format!("writing {}", state_path.display()))?;
        let index_bytes = dir_size(&shards)?;
        self.start_server(index_dir, state.repos_indexed)?;
        check_served(
            self.addr.context("zoekt server address")?,
            &state.indexed_refs,
        )?;
        let mut extra = BTreeMap::new();
        extra.insert("zoekt_pin".into(), ZOEKT_PIN.into());
        extra.insert(
            "zoekt_dropped_refs".into(),
            serde_json::to_value(&state.dropped_refs)?,
        );
        extra.insert(
            "zoekt_reftable_converted".into(),
            serde_json::to_value(&state.reftable_converted)?,
        );
        extra.insert("index_bytes_include_content".into(), true.into());
        Ok(IndexStats {
            elapsed: started.elapsed(),
            repos: state.repos_indexed,
            refs: state.refs_indexed,
            index_bytes,
            extra,
            ..Default::default()
        })
    }

    fn open(&mut self, manifest: &Manifest, index_dir: &Path) -> anyhow::Result<()> {
        let state_path = index_dir.join(STATE_FILE);
        let state: ZoektState = serde_json::from_slice(
            &fs::read(&state_path).with_context(|| format!("reading {}", state_path.display()))?,
        )?;
        state.check(manifest, &state_path)?;
        self.start_server(index_dir, state.repos_indexed)?;
        check_served(
            self.addr.context("zoekt server address")?,
            &state.indexed_refs,
        )
    }

    fn search(&self, query: &Query, opts: &SearchOpts) -> anyhow::Result<SearchResult> {
        let started = Instant::now();
        let Some(addr) = self.addr else {
            bail!("zoekt: search before index/open");
        };
        let Some(q) = zoekt_query(query) else {
            return Ok(SearchResult::complete(
                Vec::new(),
                SearchStats {
                    elapsed: started.elapsed(),
                    ..Default::default()
                },
            ));
        };
        let k = opts.effective_k(query);
        let wall = opts.budget.unwrap_or(DEFAULT_WALL_TIME);
        let body = serde_json::to_vec(&search_request(&q, k, wall))?;
        let mut out = if opts.include_line_text {
            search_reply::<String>(addr, &body, wall, k)?
        } else {
            // Skip the base64 line bytes while parsing: an exhaustive C7
            // answer carries gigabytes of them. Only the placeholder check
            // looks at each one, without keeping it.
            search_reply::<SkippedLine>(addr, &body, wall, k)?
        };
        out.stats.elapsed = started.elapsed();
        Ok(out)
    }
}

/// POST one search and parse the reply as it streams in.
fn search_reply<L: LineText>(
    addr: SocketAddr,
    body: &[u8],
    wall: Duration,
    k: Option<usize>,
) -> anyhow::Result<SearchResult> {
    let mut resp = http::post_json_stream(
        addr,
        "/api/search",
        body,
        wall + Duration::from_secs(30),
        max_response_bytes(),
    )?;
    if resp.status != 200 {
        let raw = http::read_body(&mut (&mut resp.body).take(64 * 1024)).unwrap_or_default();
        let msg = serde_json::from_slice::<SearchReply<SkippedLine>>(&raw)
            .ok()
            .and_then(|r| r.error)
            .unwrap_or_else(|| String::from_utf8_lossy(&raw[..raw.len().min(500)]).into_owned());
        bail!("zoekt /api/search HTTP {}: {msg}", resp.status);
    }
    let reply: SearchReply<L> = serde_json::from_reader(&mut resp.body).with_context(|| {
        format!(
            "parsing zoekt /api/search reply (after {} bytes)",
            resp.body.bytes_read()
        )
    })?;
    if let Some(e) = reply.error.filter(|e| !e.is_empty()) {
        bail!("zoekt /api/search error: {e}");
    }
    let result = reply.result.context("zoekt reply without Result")?;
    convert(&result, k)
}

/// The content Zoekt substitutes for a file it skipped (too large, too few
/// or too many trigrams, binary), as the base64 Go's `encoding/json` writes
/// for its one line: `"NOT-INDEXED: " + SkipReason.explanation()`, with no
/// newline, from `index/shard_builder.go` (`notIndexedMarker`) and
/// `index/document.go` at [`ZOEKT_PIN`]. Re-check on every pin bump.
const NOT_INDEXED_LINES_B64: [&str; 5] = [
    // "NOT-INDEXED: exceeds the maximum size limit"
    "Tk9ULUlOREVYRUQ6IGV4Y2VlZHMgdGhlIG1heGltdW0gc2l6ZSBsaW1pdA==",
    // "NOT-INDEXED: contains too few trigrams"
    "Tk9ULUlOREVYRUQ6IGNvbnRhaW5zIHRvbyBmZXcgdHJpZ3JhbXM=",
    // "NOT-INDEXED: contains binary content"
    "Tk9ULUlOREVYRUQ6IGNvbnRhaW5zIGJpbmFyeSBjb250ZW50",
    // "NOT-INDEXED: contains too many trigrams"
    "Tk9ULUlOREVYRUQ6IGNvbnRhaW5zIHRvbyBtYW55IHRyaWdyYW1z",
    // "NOT-INDEXED: unknown skip reason"
    "Tk9ULUlOREVYRUQ6IHVua25vd24gc2tpcCByZWFzb24=",
];

fn is_not_indexed_b64(b64: &str) -> bool {
    NOT_INDEXED_LINES_B64.contains(&b64)
}

/// The `Line` field of a line match: its base64 text, or skipped.
trait LineText: for<'de> Deserialize<'de> + Default + std::fmt::Debug {
    /// The base64 text, if it was kept.
    fn base64(&self) -> Option<&str>;
    /// The line is exactly one of Zoekt's `NOT-INDEXED:` placeholders.
    fn is_not_indexed(&self) -> bool;
}

impl LineText for String {
    fn base64(&self) -> Option<&str> {
        Some(self)
    }
    fn is_not_indexed(&self) -> bool {
        is_not_indexed_b64(self)
    }
}

/// A `Line` whose text is dropped while parsing; only whether it is a
/// `NOT-INDEXED:` placeholder survives (compared against the borrowed
/// string, never allocated).
#[derive(Debug, Default)]
struct SkippedLine {
    not_indexed: bool,
}

impl<'de> Deserialize<'de> for SkippedLine {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = SkippedLine;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a base64 line")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<SkippedLine, E> {
                Ok(SkippedLine {
                    not_indexed: is_not_indexed_b64(v),
                })
            }
        }
        d.deserialize_str(V)
    }
}

impl LineText for SkippedLine {
    fn base64(&self) -> Option<&str> {
        None
    }
    fn is_not_indexed(&self) -> bool {
        self.not_indexed
    }
}

/// Default branch first, then the rest in manifest order; at most
/// [`MAX_BRANCHES`]. Returns (indexed, dropped).
fn select_branches(repo: &lanternfish_core::RepoEntry) -> (Vec<String>, Vec<String>) {
    let mut order: Vec<String> = Vec::with_capacity(repo.refs.len());
    if repo.refs.iter().any(|r| r.name == repo.default_branch) {
        order.push(repo.default_branch.clone());
    }
    order.extend(
        repo.refs
            .iter()
            .filter(|r| r.name != repo.default_branch)
            .map(|r| r.name.clone()),
    );
    let dropped = order.split_off(order.len().min(MAX_BRANCHES));
    (order, dropped)
}

/// Quote `s` as a Zoekt query string literal (`\` and `"` escaped).
fn zoekt_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Translate a [`Query`] into Zoekt's query language. `None` means the
/// filters exclude everything (`Some([])` repo filter).
///
/// Go RE2 has no `u` flag, so the body goes without the `(?-u)` prefix and
/// case is set with `case:yes` / `case:no` (see [`KNOWN_DEVIATIONS`]).
/// Literal bodies are `regex_syntax::escape`d by core; RE2 accepts a
/// backslash before any ASCII punctuation, so the escapes carry over.
pub fn zoekt_query(q: &Query) -> Option<String> {
    let mut s = String::new();
    s.push_str(if q.case_sensitive {
        "case:yes "
    } else {
        "case:no "
    });
    if let Some(repos) = &q.filters.repo {
        if repos.is_empty() {
            return None;
        }
        let alts: Vec<String> = repos
            .iter()
            .map(|r| {
                format!(
                    "repo:{}",
                    zoekt_quote(&format!("^{}$", regex_syntax::escape(r)))
                )
            })
            .collect();
        s.push('(');
        s.push_str(&alts.join(" or "));
        s.push_str(") ");
    }
    s.push_str("content:");
    s.push_str(&zoekt_quote(&q.regex_body()));
    Some(s)
}

/// The JSON body for `POST /api/search`.
fn search_request(q: &str, k: Option<usize>, wall: Duration) -> serde_json::Value {
    let wall_ns = u64::try_from(wall.as_nanos()).unwrap_or(u64::MAX);
    serde_json::json!({
        "Q": q,
        "Opts": {
            // Exact-recall profile: no early cutoff. Setting the match
            // counts also stops CalculateDefaultSearchLimits from lowering them.
            // TODO(P0.5): add the default-ish and tuned profiles as options.
            "ShardMaxMatchCount": UNLIMITED_MATCHES,
            "TotalMaxMatchCount": UNLIMITED_MATCHES,
            "MaxDocDisplayCount": k.unwrap_or(0),
            "MaxMatchDisplayCount": 0,
            "NumContextLines": 0,
            "ChunkMatches": false,
            "MaxWallTime": wall_ns,
        }
    })
}

#[derive(Debug, Deserialize)]
#[serde(bound = "L: LineText")]
struct SearchReply<L> {
    #[serde(rename = "Result", default)]
    result: Option<ZResult<L>>,
    #[serde(rename = "Error", default)]
    error: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default, bound = "L: LineText")]
struct ZResult<L> {
    files: Option<Vec<ZFile<L>>>,
    file_count: u64,
    files_considered: u64,
    files_skipped: u64,
    files_skipped_due_to_cancellation: u64,
    shards_skipped: u64,
    content_bytes_loaded: u64,
    match_count: u64,
    match_tree_construction: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default, bound = "L: LineText")]
struct ZFile<L> {
    file_name: String,
    repository: String,
    branches: Option<Vec<String>>,
    line_matches: Option<Vec<ZLine<L>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default, bound = "L: LineText")]
struct ZLine<L> {
    /// Base64 (Go `[]byte`), including the trailing newline, or skipped.
    line: Option<L>,
    line_number: u64,
    /// A match on the file name, not on content: never a content hit.
    file_name: bool,
}

/// Convert a Zoekt result into our hits, expanding branches and applying k.
/// Line text is decoded when the reply kept it.
///
/// A file whose only content match is line 1 and is exactly a `NOT-INDEXED:`
/// placeholder ([`NOT_INDEXED_LINES_B64`]) is a file Zoekt skipped, not a
/// hit: it is dropped (it forms no group) and counted in
/// `stats.extra.zoekt_not_indexed_files`. Keeping it would not only add an
/// extra hit: under key-only judging it would stand in for a real line-1
/// hit of a file Zoekt never indexed and hide that false negative.
fn convert<L: LineText>(r: &ZResult<L>, k: Option<usize>) -> anyhow::Result<SearchResult> {
    let mut hits = Vec::new();
    let mut not_indexed_files = 0u64;
    // (repo, ref, path) groups seen so far. A set, not a Vec: C7 answers
    // carry hundreds of thousands of groups, and a linear `contains` made
    // this quadratic (100K groups took 7 s).
    let mut groups: HashSet<(&str, &str, &str)> = HashSet::new();
    let mut more_groups = false;
    let files = r.files.as_deref().unwrap_or_default();
    'files: for f in files {
        let lines: Vec<&ZLine<L>> = f
            .line_matches
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|l| !l.file_name && l.line_number > 0)
            .collect();
        if lines.is_empty() {
            continue;
        }
        let only_placeholder = match lines[..] {
            [only] => {
                only.line_number == 1 && only.line.as_ref().is_some_and(LineText::is_not_indexed)
            }
            _ => false,
        };
        if only_placeholder {
            not_indexed_files += 1;
            continue;
        }
        for branch in f.branches.as_deref().unwrap_or_default() {
            let g = (f.repository.as_str(), branch.as_str(), f.file_name.as_str());
            if !groups.contains(&g) {
                if k.is_some_and(|k| groups.len() >= k) {
                    more_groups = true;
                    break 'files;
                }
                groups.insert(g);
            }
            for l in &lines {
                let line_text = l
                    .line
                    .as_ref()
                    .and_then(LineText::base64)
                    .map(decode_line)
                    .transpose()?;
                hits.push(Hit {
                    repo: f.repository.clone(),
                    ref_name: branch.clone(),
                    path: f.file_name.clone(),
                    line_number: l.line_number,
                    line_text,
                });
            }
        }
    }
    let stats = SearchStats {
        candidates: Some(r.files_considered),
        matched_docs: Some(r.file_count),
        bytes_scanned: Some(r.content_bytes_loaded),
        planning: Some(Duration::from_nanos(r.match_tree_construction)),
        extra: BTreeMap::from([
            ("zoekt_match_count".to_string(), r.match_count.into()),
            (
                "zoekt_not_indexed_files".to_string(),
                not_indexed_files.into(),
            ),
        ]),
        ..Default::default()
    };
    let skipped = r.files_skipped + r.shards_skipped;
    if r.files_skipped_due_to_cancellation > 0 {
        return Ok(SearchResult::truncated(
            hits,
            TruncationReason::Budget,
            stats,
        ));
    }
    if k.is_some() && (more_groups || r.file_count > files.len() as u64) {
        return Ok(SearchResult::truncated(
            hits,
            TruncationReason::KLimit,
            stats,
        ));
    }
    if skipped > 0 {
        return Ok(SearchResult::truncated(
            hits,
            TruncationReason::Other(format!(
                "zoekt skipped {} files and {} shards",
                r.files_skipped, r.shards_skipped
            )),
            stats,
        ));
    }
    Ok(SearchResult::complete(hits, stats))
}

/// Decode a base64 line and drop its line terminator (`\n` only; a `\r`
/// stays, per contract §3).
fn decode_line(b64: &str) -> anyhow::Result<String> {
    let mut bytes = base64_decode(b64)?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Standard (RFC 4648, padded) base64, as Go's `encoding/json` writes `[]byte`.
fn base64_decode(s: &str) -> anyhow::Result<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    }
    let bytes = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            let v = val(c).with_context(|| format!("bad base64 byte {c:#x}"))?;
            acc |= v << (18 - 6 * i);
        }
        match chunk.len() {
            4 => out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]),
            3 => out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8]),
            2 => out.push((acc >> 16) as u8),
            _ => bail!("truncated base64"),
        }
    }
    Ok(out)
}

/// Ask the webserver how many repos it has loaded.
fn list_repos(addr: SocketAddr) -> anyhow::Result<u64> {
    #[derive(Deserialize)]
    struct Reply {
        #[serde(rename = "List")]
        list: Option<List>,
    }
    #[derive(Deserialize)]
    struct List {
        #[serde(rename = "Repos")]
        repos: Option<Vec<serde_json::Value>>,
    }
    let resp = http::post_json(
        addr,
        "/api/list",
        br#"{"Q":"repo:."}"#,
        Duration::from_secs(2),
    )?;
    if resp.status != 200 {
        bail!("zoekt /api/list HTTP {}", resp.status);
    }
    let reply: Reply = serde_json::from_slice(&resp.body)?;
    Ok(reply
        .list
        .and_then(|l| l.repos)
        .map_or(0, |r| r.len() as u64))
}

/// Every (repo, branch, commit) the running server has indexed, sorted:
/// `Repository.Branches[].Version` of `/api/list`, which Zoekt sets to the
/// commit the branch peeled to when it was indexed.
fn indexed_versions(addr: SocketAddr) -> anyhow::Result<Vec<IndexedRef>> {
    #[derive(Deserialize)]
    struct Reply {
        #[serde(rename = "List")]
        list: Option<List>,
    }
    #[derive(Deserialize)]
    struct List {
        #[serde(rename = "Repos", default)]
        repos: Option<Vec<Entry>>,
    }
    #[derive(Deserialize)]
    struct Entry {
        #[serde(rename = "Repository")]
        repository: Repo,
    }
    #[derive(Deserialize)]
    struct Repo {
        #[serde(rename = "Name")]
        name: String,
        #[serde(rename = "Branches", default)]
        branches: Option<Vec<Branch>>,
    }
    #[derive(Deserialize)]
    struct Branch {
        #[serde(rename = "Name")]
        name: String,
        #[serde(rename = "Version")]
        version: String,
    }
    let resp = http::post_json(
        addr,
        "/api/list",
        br#"{"Q":"repo:."}"#,
        Duration::from_secs(30),
    )?;
    if resp.status != 200 {
        bail!("zoekt /api/list HTTP {}", resp.status);
    }
    let reply: Reply = serde_json::from_slice(&resp.body).context("parsing zoekt /api/list")?;
    let mut out: Vec<IndexedRef> = reply
        .list
        .and_then(|l| l.repos)
        .unwrap_or_default()
        .into_iter()
        .flat_map(|e| {
            let repo = e.repository.name;
            e.repository
                .branches
                .unwrap_or_default()
                .into_iter()
                .map(move |b| IndexedRef {
                    repo: repo.clone(),
                    name: b.name,
                    commit: b.version,
                })
        })
        .collect();
    out.sort();
    Ok(out)
}

/// Require the running server to serve exactly `want` (any order).
fn check_served(addr: SocketAddr, want: &[IndexedRef]) -> anyhow::Result<()> {
    let got = indexed_versions(addr)?;
    let mut want = want.to_vec();
    want.sort();
    if got != want {
        let diff: Vec<String> = got
            .iter()
            .filter(|g| !want.contains(g))
            .map(|g| format!("served {}@{} at {}", g.repo, g.name, g.commit))
            .chain(
                want.iter()
                    .filter(|w| !got.contains(w))
                    .map(|w| format!("pinned {}@{} at {} not served", w.repo, w.name, w.commit)),
            )
            .take(10)
            .collect();
        bail!(
            "zoekt serves (ref, commit) pairs that differ from the manifest's pins:\n  {}",
            diff.join("\n  ")
        );
    }
    Ok(())
}

/// A currently free TCP port on 127.0.0.1.
fn free_port() -> anyhow::Result<u16> {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("binding a free port")?;
    Ok(l.local_addr()?.port())
}

/// Total size of the regular files directly under `dir`.
fn dir_size(dir: &Path) -> anyhow::Result<u64> {
    let mut total = 0;
    for e in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let m = e?.metadata()?;
        if m.is_file() {
            total += m.len();
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_core::{Filters, GroupKey, QueryClass};

    fn q(pattern: &str, is_regex: bool, case_sensitive: bool, repo: Option<Vec<&str>>) -> Query {
        Query {
            id: "t".into(),
            class: QueryClass::C1,
            pattern: pattern.into(),
            is_regex,
            case_sensitive,
            filters: Filters {
                repo: repo.map(|v| v.into_iter().map(String::from).collect()),
            },
            k: None,
        }
    }

    /// Point `name` in `repo`'s mirror at a commit of another of its refs.
    fn move_ref(repo: &lanternfish_core::RepoEntry, name: &str) -> String {
        let pinned = &repo.refs.iter().find(|r| r.name == name).unwrap().commit;
        let other = repo
            .refs
            .iter()
            .map(|r| r.commit.clone())
            .find(|c| c != pinned)
            .expect("a ref at another commit");
        let st = lanternfish_core::git::git_cmd(&repo.mirror_path)
            .args(["update-ref", name, &other])
            .status()
            .unwrap();
        assert!(st.success());
        other
    }

    #[test]
    fn refs_moved_off_their_pins_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let m = lanternfish_core::fixtures::build(&tmp.path().join("fx")).unwrap();
        let repo = m
            .repos
            .iter()
            .find(|r| {
                r.refs
                    .iter()
                    .map(|f| &f.commit)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    > 1
            })
            .unwrap();
        let pins = pinned_refs(repo);
        assert_eq!(pins.len(), repo.refs.len().min(MAX_BRANCHES));
        assert_eq!(pins[0].name, repo.default_branch);
        check_pins(&repo.mirror_path, &pins).unwrap();

        let moved = move_ref(repo, &repo.default_branch);
        let err = format!("{:#}", check_pins(&repo.mirror_path, &pins).unwrap_err());
        assert!(
            err.contains("pinned") && err.contains(&moved) && err.contains(&repo.default_branch),
            "{err}"
        );
        // A deleted ref is drift too.
        let st = lanternfish_core::git::git_cmd(&repo.mirror_path)
            .args(["update-ref", "-d", &repo.default_branch])
            .status()
            .unwrap();
        assert!(st.success());
        let err = format!("{:#}", check_pins(&repo.mirror_path, &pins).unwrap_err());
        assert!(err.contains("no such ref"), "{err}");
    }

    #[test]
    fn zoekt_index_refuses_a_refreshed_mirror() {
        if !zoekt_available() {
            eprintln!("skipping: zoekt binaries not installed (check_pins is tested above)");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let m = lanternfish_core::fixtures::build(&tmp.path().join("fx")).unwrap();
        let dir = tmp.path().join("idx");
        let mut z = ZoektEngine::new();
        z.index(&m, &dir).unwrap();
        let state: ZoektState =
            serde_json::from_slice(&fs::read(dir.join(STATE_FILE)).unwrap()).unwrap();
        let want: Vec<IndexedRef> = m.repos.iter().flat_map(pinned_refs).collect();
        assert_eq!(state.indexed_refs, want);
        // Reopen: the state and the server's branch versions match the pins.
        ZoektEngine::new().open(&m, &dir).unwrap();

        let repo = m
            .repos
            .iter()
            .find(|r| {
                r.refs
                    .iter()
                    .map(|f| &f.commit)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    > 1
            })
            .unwrap();
        move_ref(repo, &repo.default_branch);
        let err = format!(
            "{:#}",
            ZoektEngine::new()
                .index(&m, &tmp.path().join("idx2"))
                .unwrap_err()
        );
        assert!(err.contains("pinned commit"), "{err}");
    }

    #[test]
    fn state_requires_the_same_manifest_and_provenance() {
        let tmp = tempfile::tempdir().unwrap();
        let m = lanternfish_core::fixtures::build(&tmp.path().join("fx")).unwrap();
        let p = Path::new("zoekt-state.json");
        let good = ZoektState {
            manifest_fingerprint: lanternfish_index::manifest_fingerprint(&m),
            provenance: provenance(),
            indexed_refs: m.repos.iter().flat_map(pinned_refs).collect(),
            ..ZoektState::default()
        };
        good.check(&m, p).unwrap();
        // Indexed (ref, commit) pairs other than the pins: refused.
        let mut drifted = ZoektState {
            indexed_refs: good.indexed_refs.clone(),
            manifest_fingerprint: good.manifest_fingerprint.clone(),
            provenance: provenance(),
            ..ZoektState::default()
        };
        drifted.indexed_refs[0].commit = "0".repeat(40);
        let err = format!("{:#}", drifted.check(&m, p).unwrap_err());
        assert!(err.contains("pinned"), "{err}");
        drifted.indexed_refs.clear();
        assert!(drifted.check(&m, p).is_err());
        assert!(provenance().contains(ZOEKT_PIN));
        let mut other = m.clone();
        other.repos.pop();
        assert!(good.check(&other, p).is_err());
        // Another adapter, Zoekt pin or skip rules, or a state file from
        // before the field existed (decoded as empty): refused.
        for stale in ["zoekt-adapter-0|zoekt=old|skip_rules=old", ""] {
            let s = ZoektState {
                provenance: stale.into(),
                ..ZoektState {
                    manifest_fingerprint: good.manifest_fingerprint.clone(),
                    ..ZoektState::default()
                }
            };
            let err = format!("{:#}", s.check(&m, p).unwrap_err());
            assert!(err.contains("skip rules"), "{err}");
        }
        let old: ZoektState = serde_json::from_str(
            r#"{"repos_indexed":1,"refs_indexed":1,"dropped_refs":[],"manifest_fingerprint":"x"}"#,
        )
        .unwrap();
        assert_eq!(old.provenance, "");
    }

    #[test]
    fn builds_query_strings() {
        assert_eq!(
            zoekt_query(&q("if err != nil {", false, true, None)).unwrap(),
            r#"case:yes content:"if err != nil \\{""#
        );
        assert_eq!(
            zoekt_query(&q(r#"a"b\d"#, true, false, None)).unwrap(),
            r#"case:no content:"a\"b\\d""#
        );
        assert_eq!(
            zoekt_query(&q("x", false, true, Some(vec!["fixtures/a.b", "c"]))).unwrap(),
            r#"case:yes (repo:"^fixtures/a\\.b$" or repo:"^c$") content:"x""#
        );
        assert_eq!(zoekt_query(&q("x", false, true, Some(vec![]))), None);
    }

    #[test]
    fn decodes_base64_lines() {
        assert_eq!(
            decode_line("CWlmIGVyciAhPSBuaWwgewo=").unwrap(),
            "\tif err != nil {"
        );
        assert_eq!(base64_decode("YQ==").unwrap(), b"a");
        assert_eq!(base64_decode("YWI=").unwrap(), b"ab");
        assert_eq!(decode_line("eA0K").unwrap(), "x\r");
        assert!(base64_decode("@@@@").is_err());
    }

    #[test]
    fn converts_and_expands_branches() {
        let json = r#"{"FileCount":2,"FilesConsidered":2,"Files":[
          {"FileName":"a.go","Repository":"r","Branches":["refs/heads/main","refs/tags/v1"],
           "LineMatches":[{"Line":"eAo=","LineNumber":3,"FileName":false},
                          {"Line":"","LineNumber":0,"FileName":true}]},
          {"FileName":"b.go","Repository":"r","Branches":["refs/heads/main"],
           "LineMatches":[{"Line":"eAo=","LineNumber":1,"FileName":false}]}]}"#;
        let r: ZResult<String> = serde_json::from_str(json).unwrap();
        let all = convert(&r, None).unwrap();
        assert!(all.complete);
        assert_eq!(all.hits.len(), 3);
        assert_eq!(all.hits[0].line_text.as_deref(), Some("x"));
        let r: ZResult<SkippedLine> = serde_json::from_str(json).unwrap();
        let top = convert(&r, Some(1)).unwrap();
        assert!(!top.complete);
        assert_eq!(top.truncation_reason, Some(TruncationReason::KLimit));
        assert_eq!(top.hits.len(), 1);
        assert_eq!(top.hits[0].line_text, None);
        let top3 = convert(&r, Some(3)).unwrap();
        assert!(top3.complete);
        let all = convert(&r, None).unwrap();
        assert_eq!(all.hits.len(), 3);
    }

    /// The pre-HashSet `convert` (a linear `Vec::contains` over groups),
    /// kept as the reference the fast one must reproduce exactly. It has no
    /// `NOT-INDEXED:` rule, so it is only compared on replies without
    /// placeholders.
    fn convert_reference<L: LineText>(r: &ZResult<L>, k: Option<usize>) -> SearchResult {
        let mut hits = Vec::new();
        let mut groups: Vec<GroupKey> = Vec::new();
        let mut more_groups = false;
        let files = r.files.as_deref().unwrap_or_default();
        'files: for f in files {
            let lines: Vec<&ZLine<L>> = f
                .line_matches
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|l| !l.file_name && l.line_number > 0)
                .collect();
            if lines.is_empty() {
                continue;
            }
            for branch in f.branches.as_deref().unwrap_or_default() {
                let g = GroupKey {
                    repo: f.repository.clone(),
                    ref_name: branch.clone(),
                    path: f.file_name.clone(),
                };
                if !groups.contains(&g) {
                    if k.is_some_and(|k| groups.len() >= k) {
                        more_groups = true;
                        break 'files;
                    }
                    groups.push(g);
                }
                for l in &lines {
                    let line_text = l
                        .line
                        .as_ref()
                        .and_then(LineText::base64)
                        .map(|b| decode_line(b).unwrap());
                    hits.push(Hit {
                        repo: f.repository.clone(),
                        ref_name: branch.clone(),
                        path: f.file_name.clone(),
                        line_number: l.line_number,
                        line_text,
                    });
                }
            }
        }
        let stats = SearchStats::default();
        if r.files_skipped_due_to_cancellation > 0 {
            return SearchResult::truncated(hits, TruncationReason::Budget, stats);
        }
        if k.is_some() && (more_groups || r.file_count > files.len() as u64) {
            return SearchResult::truncated(hits, TruncationReason::KLimit, stats);
        }
        if r.files_skipped + r.shards_skipped > 0 {
            return SearchResult::truncated(
                hits,
                TruncationReason::Other(format!(
                    "zoekt skipped {} files and {} shards",
                    r.files_skipped, r.shards_skipped
                )),
                stats,
            );
        }
        SearchResult::complete(hits, stats)
    }

    /// A reply with `n` file entries over few repos, branches and paths, so
    /// the same (repo, ref, path) group recurs across entries (the case the
    /// group check guards), plus file-name-only and line-0 matches.
    fn synthetic_reply(n: usize, seed: u64) -> ZResult<String> {
        let mut x = seed;
        let mut next = |m: u64| {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (x >> 33) % m
        };
        let files = (0..n)
            .map(|_| {
                let branches = (0..1 + next(3))
                    .map(|_| format!("refs/heads/b{}", next(3)))
                    .collect();
                let line_matches = (0..next(4))
                    .map(|_| ZLine {
                        line: Some("eAo=".to_string()),
                        line_number: next(5),
                        file_name: next(6) == 0,
                    })
                    .collect();
                ZFile {
                    file_name: format!("p{}.go", next(8)),
                    repository: format!("r{}", next(2)),
                    branches: Some(branches),
                    line_matches: Some(line_matches),
                }
            })
            .collect();
        ZResult {
            files: Some(files),
            file_count: n as u64 + next(2),
            ..ZResult::default()
        }
    }

    #[test]
    fn convert_matches_the_linear_reference() {
        for seed in 0..40 {
            let r = synthetic_reply(60, seed);
            for k in [
                None,
                Some(0),
                Some(1),
                Some(5),
                Some(17),
                Some(48),
                Some(1000),
            ] {
                let fast = convert(&r, k).unwrap();
                let slow = convert_reference(&r, k);
                assert_eq!(fast.hits, slow.hits, "seed {seed} k {k:?}");
                assert_eq!(fast.complete, slow.complete, "seed {seed} k {k:?}");
                assert_eq!(
                    fast.truncation_reason, slow.truncation_reason,
                    "seed {seed} k {k:?}"
                );
            }
        }
        // k equal to the exact number of distinct groups.
        let r = synthetic_reply(60, 7);
        let groups: std::collections::BTreeSet<_> = convert(&r, None)
            .unwrap()
            .hits
            .iter()
            .map(|h| (h.repo.clone(), h.ref_name.clone(), h.path.clone()))
            .collect();
        let k = Some(groups.len());
        let fast = convert(&r, k).unwrap();
        let slow = convert_reference(&r, k);
        assert_eq!(fast.hits, slow.hits);
        assert_eq!(fast.truncation_reason, slow.truncation_reason);
    }

    #[test]
    fn not_indexed_placeholders_match_the_pinned_strings() {
        for (b64, reason) in NOT_INDEXED_LINES_B64.iter().zip([
            "exceeds the maximum size limit",
            "contains too few trigrams",
            "contains binary content",
            "contains too many trigrams",
            "unknown skip reason",
        ]) {
            assert_eq!(
                base64_decode(b64).unwrap(),
                format!("NOT-INDEXED: {reason}").as_bytes()
            );
        }
    }

    #[test]
    fn not_indexed_placeholder_files_are_dropped_and_counted() {
        let ph = NOT_INDEXED_LINES_B64[0];
        // With a newline ("...limit\n"): a real line, not the placeholder.
        let ph_nl = "Tk9ULUlOREVYRUQ6IGV4Y2VlZHMgdGhlIG1heGltdW0gc2l6ZSBsaW1pdAo=";
        let json = format!(
            r#"{{"FileCount":5,"Files":[
          {{"FileName":"big.bin","Repository":"r","Branches":["refs/heads/main","refs/tags/v1"],
           "LineMatches":[{{"Line":"{ph}","LineNumber":1,"FileName":false}},
                          {{"Line":"","LineNumber":0,"FileName":true}}]}},
          {{"FileName":"two.txt","Repository":"r","Branches":["refs/heads/main"],
           "LineMatches":[{{"Line":"{ph}","LineNumber":1,"FileName":false}},
                          {{"Line":"eAo=","LineNumber":2,"FileName":false}}]}},
          {{"FileName":"eol.txt","Repository":"r","Branches":["refs/heads/main"],
           "LineMatches":[{{"Line":"{ph_nl}","LineNumber":1,"FileName":false}}]}},
          {{"FileName":"l2.txt","Repository":"r","Branches":["refs/heads/main"],
           "LineMatches":[{{"Line":"{ph}","LineNumber":2,"FileName":false}}]}},
          {{"FileName":"a.go","Repository":"r","Branches":["refs/heads/main"],
           "LineMatches":[{{"Line":"eAo=","LineNumber":3,"FileName":false}}]}}]}}"#
        );
        let check = |res: SearchResult| {
            let paths: Vec<_> = res.hits.iter().map(|h| h.path.as_str()).collect();
            // big.bin is the placeholder; the others are real lines: a
            // placeholder string with more lines, with an EOL, or not line 1.
            assert_eq!(
                paths,
                ["two.txt", "two.txt", "eol.txt", "l2.txt", "a.go"],
                "{paths:?}"
            );
            assert_eq!(res.stats.extra["zoekt_not_indexed_files"], 1);
        };
        let with_text: ZResult<String> = serde_json::from_str(&json).unwrap();
        check(convert(&with_text, None).unwrap());
        let skipped: ZResult<SkippedLine> = serde_json::from_str(&json).unwrap();
        check(convert(&skipped, None).unwrap());
        // The placeholder forms no group, so it does not use up k.
        let top = convert(&skipped, Some(4)).unwrap();
        assert_eq!(top.hits.len(), 5);
        assert!(top.complete, "{:?}", top.truncation_reason);
        let top = convert(&skipped, Some(3)).unwrap();
        assert_eq!(top.truncation_reason, Some(TruncationReason::KLimit));
        // A null Line still parses (Go writes a nil []byte as null).
        let null: ZResult<SkippedLine> = serde_json::from_str(
            r#"{"Files":[{"FileName":"n","Repository":"r","Branches":["b"],
               "LineMatches":[{"Line":null,"LineNumber":1}]}]}"#,
        )
        .unwrap();
        assert_eq!(convert(&null, None).unwrap().hits.len(), 1);
    }

    #[test]
    fn not_indexed_deviation_is_listed() {
        let devs = crate::runner::known_deviations("zoekt");
        assert!(
            devs.iter()
                .any(|d| d.starts_with("not-indexed placeholder:") && d.contains("NOT-INDEXED")),
            "{devs:?}"
        );
    }

    #[test]
    fn selects_default_branch_first_and_caps() {
        let refs: Vec<lanternfish_core::RefEntry> = (0..70)
            .map(|i| lanternfish_core::RefEntry {
                name: format!("refs/heads/b{i:02}"),
                commit: "0".repeat(40),
                root_tree: "0".repeat(40),
            })
            .collect();
        let repo = lanternfish_core::RepoEntry {
            repo_id: "r".into(),
            host: "h".into(),
            clone_url: "https://h/r.git".into(),
            mirror_path: "/x".into(),
            hash_algo: Default::default(),
            default_branch: "refs/heads/b69".into(),
            refs,
        };
        let (kept, dropped) = select_branches(&repo);
        assert_eq!(kept.len(), MAX_BRANCHES);
        assert_eq!(kept[0], "refs/heads/b69");
        assert_eq!(dropped.len(), 6);
    }

    #[test]
    fn pin_file_matches_constant() {
        let pin = include_str!("../ZOEKT_PIN").trim();
        assert_eq!(pin, ZOEKT_PIN);
    }
}

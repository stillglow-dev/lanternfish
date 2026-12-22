//! The Zoekt backend (design alt-backends §5): a running
//! `zoekt-webserver -rpc` on a loopback address answers `search_code`.
//! By default at **equal recall** (unlimited match counts, the whole match
//! set sorted and cut locally); under `--zoekt-limits topk-shard:<n>`
//! ([`ZoektLimits`]) as deployed, with honest disclosure of the caps (see
//! **Capped profile** below).
//!
//! - **Pins.** At startup every catalog ref Zoekt lists must carry the
//!   catalog's pinned commit (`Branches[].Version`), or the backend refuses
//!   to start. Catalog refs Zoekt does not hold (its 64-branch cap) answer
//!   `ref_not_indexed`. The check repeats lazily, at most every
//!   [`RECHECK`], before a request; on drift every later search answers
//!   `internal` and nothing is served from a different corpus.
//! - **Query.** One Zoekt query per program: `case:yes`, the content
//!   formula with every atom printed as RE2 from its HIR
//!   ([`super::re2`]: per-line anchors, flat classes without `\n`, so no
//!   match spans a line; inline `(?i)` on positive case-insensitive atoms,
//!   which holds under `case:yes` at [`ZOEKT_PIN`]), and superset `repo:`
//!   and `file:` pushdowns (exact repo ids; the literal prefix of a
//!   `scope.path` glob; a `lang:` as its extensions and file names).
//!   Filters are always applied again locally and exactly
//!   (`Program::occ_passes`). `branch:` is a substring match at the pin and
//!   is not pushed down; results on refs outside the scope are dropped.
//! - **Byte versus UTF-8.** An atom whose Go reading can lose a line
//!   lanternfish matches (a positive atom that is not a superset, a negated
//!   one that is not exact, [`super::re2`]) makes the answer a
//!   `backend_error` over the scope: complete:false, never silently short.
//! - **Completeness** (probed at the pin): a `MaxWallTime` expiry comes
//!   back as HTTP 500 `context deadline exceeded`, and a client timeout or
//!   the reply cap are the same: `budget` over the whole scope.
//!   `FilesSkippedDueToCancellation` is `budget` too. `FilesSkipped`
//!   (moved by match caps, which this backend never sends),
//!   `ShardsSkipped` and `Crashes` are `backend_error`. HTTP 400 is the
//!   query parser: `invalid_query`. Anything else is `internal`.
//! - **Capped profile** (thesis-test §17.3). A call with a k sends the
//!   p1-prep `TopkShardCap(n)` options: `ShardMaxMatchCount` n,
//!   `TotalMaxMatchCount` 10n, `MaxDocDisplayCount` k; exhaustive calls
//!   (`k: null`, `repo_counts`) and the startup calls stay unlimited. Zoekt
//!   then picks at most k documents by its own ranking, and local filtering
//!   and branch expansion can turn them into fewer or more groups. So a
//!   capped reply is a `budget` shortfall over the whole scope
//!   (complete:false, exact_topk:false) when **any** of: Zoekt returned k
//!   documents; `FileCount` differs from the documents returned;
//!   `FilesSkipped`, `ShardsSkipped` or `FilesSkippedDueToCancellation` is
//!   non-zero; `MatchCount` reached `TotalMaxMatchCount`. Otherwise Zoekt
//!   returned its whole match set and the answer is the uncapped one.
//!   Probed at the pin (black box, `tests/alt_zoekt_re2.rs`): the shard
//!   cap stops at a file boundary and moves `FilesSkipped`; the total cap
//!   skips whole shards, non-deterministically, and moves `ShardsSkipped`;
//!   `FileCount` counts past `MaxDocDisplayCount`; a returned file
//!   carries every matching line. Zoekt collects lines only from atoms
//!   it reaches through true nodes, so a true atom under a false `And`
//!   inside an `Or` would give none; [`translate`] conjoins the
//!   disjunction of the positive atoms for such a formula.
//! - **Index-time skips.** Zoekt indexes the one-line placeholder
//!   `NOT-INDEXED: <reason>` for every file it skipped. A startup scan
//!   collects them; per request, every placeholder path on a scope ref that
//!   passes the filters, that the catalog calls **searchable** (a late
//!   NUL, a 1–2 byte file, the trigram cap) and that could hold a match is
//!   one `not_indexed` shortfall. A file shorter than the shortest match of
//!   every positive atom cannot ([`placeholder_may_match`]), so a 1–2 byte
//!   file is no shortfall for a pattern of 3 or more bytes. Placeholders
//!   the catalog also calls path-only (binary, too large) are no shortfall.
//!
//! The deviations from the lanternfish contract that remain are listed in
//! [`DEVIATIONS`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Read};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::alt::re2;
use crate::alt::{BackendPlan, Found, SearchBackend, Shortfall, ShortfallKind};
use crate::core::{Ctx, Group, RunOpts, Scope};
use crate::error::ToolError;
use crate::lang::Lang;
use crate::program::{CNode, Filter, Program};
use crate::snapshot::IndexSnapshot;
use crate::trees::ItemVerdict;
use crate::visibility::RefHandle;
use regex_syntax::hir::{HirKind, Look};

/// The Zoekt build this backend was probed against. Copied from the
/// harness (`lanternfish_harness::zoekt::ZOEKT_PIN`, checked equal in
/// `tests/alt_zoekt.rs`).
pub const ZOEKT_PIN: &str = "04fdd8c03837bb4bc5f4b725da751d6fa4d8cad0";

/// How often the pin check repeats **[T]**.
pub const RECHECK: Duration = Duration::from_secs(30);

/// Default cap on one `/api/search` reply **[T]**
/// (`LANTERNFISH_ALT_ZOEKT_MAX_REPLY_BYTES` overrides it). Past it the
/// call is a `budget` shortfall over the whole scope.
pub const DEFAULT_MAX_REPLY_BYTES: u64 = 1 << 30;

/// Repos pushed down as `repo:` alternatives at most; a larger scope is
/// sent without a repo pushdown (a superset, filtered locally).
const MAX_REPO_PUSHDOWN: usize = 256;

/// Match limits for "everything" (exact recall).
const UNLIMITED_MATCHES: u64 = 1 << 40;

/// Match limits of top-k calls (`--zoekt-limits`, thesis-test §17.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZoektLimits {
    /// Every call asks for unlimited match counts (equal recall).
    #[default]
    Unlimited,
    /// Top-k calls send `ShardMaxMatchCount` n, `TotalMaxMatchCount` 10n
    /// and `MaxDocDisplayCount` k (p1-prep `MatchLimits::TopkShardCap`).
    TopkShard(u64),
}

impl std::str::FromStr for ZoektLimits {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> anyhow::Result<Self> {
        if s == "unlimited" {
            return Ok(ZoektLimits::Unlimited);
        }
        match s.strip_prefix("topk-shard:").map(str::parse::<u64>) {
            Some(Ok(n)) if n > 0 && n < UNLIMITED_MATCHES / 10 => Ok(ZoektLimits::TopkShard(n)),
            _ => bail!("unknown --zoekt-limits {s:?} (unlimited, topk-shard:<n> with n > 0)"),
        }
    }
}

impl std::fmt::Display for ZoektLimits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ZoektLimits::Unlimited => f.write_str("unlimited"),
            ZoektLimits::TopkShard(n) => write!(f, "topk-shard:{n}"),
        }
    }
}

/// The caps one `/api/search` is sent with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Caps {
    shard: u64,
    total: u64,
    /// `MaxDocDisplayCount`.
    docs: usize,
}

impl ZoektLimits {
    /// The caps of a call with this k, or `None` for an uncapped call.
    fn caps(self, k: Option<usize>) -> Option<Caps> {
        match (self, k) {
            (ZoektLimits::TopkShard(n), Some(k)) => Some(Caps {
                shard: n,
                total: n.saturating_mul(10),
                docs: k,
            }),
            _ => None,
        }
    }
}

/// The JSON body of one `/api/search` (`caps: None` is unlimited).
fn search_body(q: &str, caps: Option<Caps>, wall_ns: u64) -> serde_json::Value {
    let (shard, total, docs) = match caps {
        Some(c) => (c.shard, c.total, c.docs),
        None => (UNLIMITED_MATCHES, UNLIMITED_MATCHES, 0),
    };
    serde_json::json!({
        "Q": q,
        "Opts": {
            "ShardMaxMatchCount": shard,
            "TotalMaxMatchCount": total,
            "MaxDocDisplayCount": docs,
            "MaxMatchDisplayCount": 0,
            "NumContextLines": 0,
            "ChunkMatches": false,
            "MaxWallTime": wall_ns,
        }
    })
}

/// Slack on the client timeout past the deadline sent as `MaxWallTime`.
const CLIENT_SLACK: Duration = Duration::from_secs(30);

/// What remains different from the lanternfish contract on this backend
/// (design §9). Agent-visible effects are stated per item.
pub const DEVIATIONS: &[&str] = &[
    "case: Go RE2 Unicode simple case folding under (?i) on positive atoms: `k` also matches \
     U+212A, `s` also matches U+017F, `É` matches `é`. Extra rows only; negated atoms are sent \
     ASCII-folded, which is exact.",
    "unicode: Go RE2 has no (?-u): a class that can match a byte >= 0x80 matches a whole code \
     point. Extra rows only where the Go reading is a superset; where it could lose rows (two \
     bytes of one code point, an invalid UTF-8 byte literal, `\\B` next to such a class, or any \
     such class under a NOT outside `C*`/`C+`) the answer is backend_error, complete:false.",
    "index-time skips (late NUL, files under 3 bytes, the trigram cap): disclosed per request as \
     `not_indexed`, complete:false.",
    "branch cap (64 per repo): `ref_not_indexed`, complete:false.",
    "`.sourcegraph/ignore`: zoekt-git-index drops the paths it lists, with no placeholder; a ref \
     holding the file is disclosed as `not_indexed` for every searchable file the query could \
     match, complete:false (R123).",
    "lfs pointers and symlinks are content in Zoekt: extra rows (read_file then answers not_text).",
    "non-UTF-8 paths come back lossy: extra rows with paths read_file cannot open.",
];

/// Zoekt's `NOT-INDEXED:` placeholder lines, as the base64 Go's
/// `encoding/json` writes them (no newline). Copied from the harness
/// (`lanternfish_harness::zoekt`, pinned at [`ZOEKT_PIN`]); making that
/// constant public is a merge-list item.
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

fn max_reply_bytes() -> u64 {
    std::env::var("LANTERNFISH_ALT_ZOEKT_MAX_REPLY_BYTES")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(DEFAULT_MAX_REPLY_BYTES)
}

/// `(repo id, full ref name)`.
type RefKey = (String, String);

/// The Zoekt backend. See the module docs.
#[derive(Debug)]
pub struct ZoektBackend {
    origin: String,
    agent: ureq::Agent,
    max_reply: u64,
    /// Catalog pins: `(repo, ref) -> commit`.
    pins: BTreeMap<RefKey, String>,
    /// Catalog refs Zoekt does not hold.
    missing: BTreeSet<RefKey>,
    /// `(repo, branch, version)` of every catalog ref `/api/list` served
    /// at connect (the engine's own pins, for `/v1/identity`).
    served: Vec<(String, String, String)>,
    /// Placeholder paths per `(repo, ref)`.
    placeholders: BTreeMap<RefKey, BTreeSet<String>>,
    catalog_repos: usize,
    recheck: Duration,
    last_check: Mutex<Instant>,
    drifted: AtomicBool,
    limits: ZoektLimits,
    /// The operator-declared webserver build (`go` or `re2`), reported by
    /// identity; the server cannot observe it over HTTP.
    build: Option<String>,
    /// The operator-declared `ZOEKT_RE2_THRESHOLD_BYTES` of a `re2`
    /// webserver, reported by identity (null otherwise).
    re2_threshold: Option<u64>,
    /// Per `(repo, commit)`, whether its tree holds [`SG_IGNORE`] (R123),
    /// filled on first use. Keyed by the commit, not the ref name (review
    /// LOW-2): a ref that moves never reuses another commit's answer.
    sg_ignore: Mutex<BTreeMap<(String, String), bool>>,
}

/// zoekt-git-index leaves out, with no placeholder, every path a branch's
/// own `.sourcegraph/ignore` lists (R123, alt audit F1). Repository
/// content decides it, so a ref holding the file is disclosed as a whole:
/// every searchable file the query could match counts as `not_indexed`
/// (the count may be high, never low).
const SG_IGNORE: &str = ".sourcegraph/ignore";

/// The origin of a loopback `http://` URL, or an error.
fn loopback_origin(url: &str) -> anyhow::Result<String> {
    let rest = url
        .strip_prefix("http://")
        .context("--zoekt-url must be http://127.0.0.1:PORT (loopback only)")?;
    let hostport = rest.trim_end_matches('/');
    if hostport.contains('/') || hostport.contains('@') || hostport.contains('?') {
        bail!("--zoekt-url must be an origin without a path or userinfo");
    }
    let addr: std::net::SocketAddr = match hostport.strip_prefix("localhost:") {
        Some(port) => format!("127.0.0.1:{port}").parse(),
        None => hostport.parse(),
    }
    .with_context(|| format!("--zoekt-url {url:?}: expected http://127.0.0.1:PORT"))?;
    if !addr.ip().is_loopback() {
        bail!("--zoekt-url {url:?} is not a loopback address; refusing to send queries off-host");
    }
    Ok(format!("http://{addr}"))
}

/// A `Read` that fails once more than `left` bytes come through, and
/// remembers that it did.
struct Capped<R> {
    inner: R,
    left: u64,
    over: bool,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = buf
            .len()
            .min(usize::try_from(self.left.saturating_add(1)).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        if n as u64 > self.left {
            self.over = true;
            return Err(io::Error::other("zoekt reply over the cap"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// How a call to Zoekt ended, before conversion.
enum Reply<L> {
    Ok(ZResult<L>),
    /// The deadline or the reply cap: `budget` over the scope.
    Budget,
}

impl ZoektBackend {
    /// Connect to the webserver at `url` (loopback only), check its pins
    /// against the catalog `snap` and scan its index-time placeholders.
    pub fn connect(url: &str, snap: &dyn IndexSnapshot) -> anyhow::Result<Self> {
        super::refuse_content_globs(snap.content_rules())?;
        let origin = loopback_origin(url)?;
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .build()
            .new_agent();
        let mut pins = BTreeMap::new();
        for r in snap.refs() {
            let repo = &snap.repos()[r.repo as usize].id;
            pins.insert((repo.clone(), r.name.clone()), r.commit.clone());
        }
        let mut b = ZoektBackend {
            origin,
            agent,
            max_reply: max_reply_bytes(),
            pins,
            missing: BTreeSet::new(),
            served: Vec::new(),
            placeholders: BTreeMap::new(),
            catalog_repos: snap.repos().len(),
            recheck: RECHECK,
            last_check: Mutex::new(Instant::now()),
            drifted: AtomicBool::new(false),
            limits: ZoektLimits::Unlimited,
            build: None,
            re2_threshold: None,
            sg_ignore: Mutex::new(BTreeMap::new()),
        };
        let served = b.list().context("asking zoekt for its repos (/api/list)")?;
        b.missing = b.check_pins(&served)?;
        b.served = served
            .into_iter()
            .filter(|(r, n, _)| b.pins.contains_key(&(r.clone(), n.clone())))
            .collect();
        b.placeholders = b.scan_placeholders()?;
        Ok(b)
    }

    /// Override the reply cap (tests; the server reads
    /// `LANTERNFISH_ALT_ZOEKT_MAX_REPLY_BYTES`).
    pub fn set_max_reply_bytes(&mut self, n: u64) {
        self.max_reply = n;
    }

    /// Match limits of top-k calls (`--zoekt-limits`). Startup calls
    /// (`/api/list`, the placeholder scan) are always unlimited.
    pub fn set_limits(&mut self, limits: ZoektLimits) {
        self.limits = limits;
    }

    /// The operator-declared webserver build (`--zoekt-build go|re2`).
    pub fn set_build(&mut self, build: &str) -> anyhow::Result<()> {
        match build {
            "go" | "re2" => {
                self.build = Some(build.to_string());
                Ok(())
            }
            other => bail!("unknown --zoekt-build {other:?} (go, re2)"),
        }
    }

    /// The operator-declared RE2 threshold of a `re2` webserver
    /// (`--zoekt-re2-threshold`). Refused unless the declared build is
    /// `re2`: the Go build has no such threshold.
    pub fn set_re2_threshold(&mut self, bytes: u64) -> anyhow::Result<()> {
        if self.build.as_deref() != Some("re2") {
            bail!("--zoekt-re2-threshold needs --zoekt-build re2");
        }
        self.re2_threshold = Some(bytes);
        Ok(())
    }

    /// Override the pin-recheck interval (tests).
    pub fn set_recheck(&mut self, d: Duration) {
        self.recheck = d;
    }

    /// Catalog refs Zoekt does not hold (reported as `ref_not_indexed`).
    pub fn missing_refs(&self) -> &BTreeSet<RefKey> {
        &self.missing
    }

    /// Index-time placeholder paths per `(repo, ref)`.
    pub fn placeholders(&self) -> &BTreeMap<RefKey, BTreeSet<String>> {
        &self.placeholders
    }

    /// Refuse drift; return the catalog refs Zoekt lacks.
    fn check_pins(&self, served: &[(String, String, String)]) -> anyhow::Result<BTreeSet<RefKey>> {
        let mut drift = Vec::new();
        let mut seen = BTreeSet::new();
        for (repo, name, version) in served {
            let key = (repo.clone(), name.clone());
            if let Some(pin) = self.pins.get(&key) {
                if pin != version {
                    drift.push(format!("{repo}@{name}: catalog {pin}, zoekt {version}"));
                }
                seen.insert(key);
            }
        }
        if !drift.is_empty() {
            drift.sort();
            bail!(
                "zoekt serves {} ref(s) at commits other than the catalog's pins; rebuild the \
                 zoekt index for this manifest:\n  {}",
                drift.len(),
                drift.join("\n  ")
            );
        }
        Ok(self
            .pins
            .keys()
            .filter(|k| !seen.contains(*k))
            .cloned()
            .collect())
    }

    fn post(&self, path: &str, body: &serde_json::Value, timeout: Duration) -> CallResult {
        let url = format!("{}{path}", self.origin);
        let req = self
            .agent
            .post(&url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("content-type", "application/json");
        match req.send(serde_json::to_vec(body).unwrap_or_default()) {
            Ok(r) => CallResult::Resp(r),
            Err(ureq::Error::Timeout(_)) => CallResult::Timeout,
            Err(e) => CallResult::Err(e.to_string()),
        }
    }

    /// `(repo, branch, version)` of every branch Zoekt serves.
    fn list(&self) -> anyhow::Result<Vec<(String, String, String)>> {
        #[derive(Deserialize)]
        struct R {
            #[serde(rename = "List")]
            list: Option<L>,
        }
        #[derive(Deserialize)]
        struct L {
            #[serde(rename = "Repos", default)]
            repos: Option<Vec<E>>,
        }
        #[derive(Deserialize)]
        struct E {
            #[serde(rename = "Repository")]
            repository: Repo,
        }
        #[derive(Deserialize)]
        struct Repo {
            #[serde(rename = "Name")]
            name: String,
            #[serde(rename = "Branches", default)]
            branches: Option<Vec<B>>,
        }
        #[derive(Deserialize)]
        struct B {
            #[serde(rename = "Name")]
            name: String,
            #[serde(rename = "Version")]
            version: String,
        }
        let mut resp = match self.post(
            "/api/list",
            &serde_json::json!({"Q": "repo:."}),
            Duration::from_secs(60),
        ) {
            CallResult::Resp(r) => r,
            CallResult::Timeout => bail!("zoekt /api/list timed out"),
            CallResult::Err(e) => bail!("zoekt /api/list: {e}"),
        };
        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .with_config()
            .limit(self.max_reply)
            .read_to_vec()
            .context("reading zoekt /api/list")?;
        if status != 200 {
            bail!(
                "zoekt /api/list HTTP {status}: {}",
                String::from_utf8_lossy(&body[..body.len().min(500)])
            );
        }
        let r: R = serde_json::from_slice(&body).context("parsing zoekt /api/list")?;
        Ok(r.list
            .and_then(|l| l.repos)
            .unwrap_or_default()
            .into_iter()
            .flat_map(|e| {
                let repo = e.repository.name;
                e.repository
                    .branches
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |b| (repo.clone(), b.name, b.version))
            })
            .collect())
    }

    /// Every placeholder `(repo, branch) -> paths` of the index.
    fn scan_placeholders(&self) -> anyhow::Result<BTreeMap<RefKey, BTreeSet<String>>> {
        let q = format!("case:yes content:{}", zoekt_quote("NOT-INDEXED: "));
        let r = match self.search::<SkipLine>(&q, None, Duration::from_secs(300))? {
            Ok(Reply::Ok(r)) => r,
            Ok(Reply::Budget) => bail!("zoekt placeholder scan hit the deadline or reply cap"),
            Err(e) => bail!(
                "zoekt placeholder scan failed: {}",
                e.detail.unwrap_or_default()
            ),
        };
        if r.files_skipped_due_to_cancellation + r.files_skipped + r.shards_skipped + r.crashes > 0
        {
            bail!("zoekt placeholder scan was incomplete (skipped files, shards or crashes)");
        }
        let mut out: BTreeMap<RefKey, BTreeSet<String>> = BTreeMap::new();
        for f in r.files.unwrap_or_default() {
            if !only_placeholder(&f) {
                continue;
            }
            for b in f.branches.as_deref().unwrap_or_default() {
                out.entry((f.repository.clone(), b.clone()))
                    .or_default()
                    .insert(f.file_name.clone());
            }
        }
        Ok(out)
    }

    /// One `/api/search`. The outer error is a transport failure
    /// (`anyhow`), the inner one a tool error to return as is.
    fn search<L: LineText>(
        &self,
        q: &str,
        caps: Option<Caps>,
        deadline: Duration,
    ) -> anyhow::Result<Result<Reply<L>, ToolError>> {
        let started = Instant::now();
        let wall_ns = u64::try_from(deadline.as_nanos())
            .unwrap_or(u64::MAX)
            .max(1);
        let body = search_body(q, caps, wall_ns);
        let mut resp = match self.post("/api/search", &body, deadline + CLIENT_SLACK) {
            CallResult::Resp(r) => r,
            CallResult::Timeout => return Ok(Ok(Reply::Budget)),
            CallResult::Err(e) => bail!("zoekt /api/search: {e}"),
        };
        let status = resp.status().as_u16();
        let reader = resp.body_mut().with_config().limit(u64::MAX).reader();
        let mut capped = Capped {
            inner: reader,
            left: self.max_reply,
            over: false,
        };
        if status != 200 {
            let mut raw = Vec::new();
            let _ = (&mut capped).take(64 * 1024).read_to_end(&mut raw);
            let msg = serde_json::from_slice::<SearchReply<SkipLine>>(&raw)
                .ok()
                .and_then(|r| r.error)
                .unwrap_or_else(|| {
                    String::from_utf8_lossy(&raw[..raw.len().min(500)]).into_owned()
                });
            return self.error_reply(status, &msg, started.elapsed() >= deadline);
        }
        let reply: SearchReply<L> = match serde_json::from_reader(&mut capped) {
            Ok(r) => r,
            Err(_) if capped.over => return Ok(Ok(Reply::Budget)),
            Err(e) if e.is_io() && started.elapsed() >= deadline => return Ok(Ok(Reply::Budget)),
            Err(e) => bail!("parsing zoekt /api/search reply: {e}"),
        };
        if let Some(e) = reply.error.filter(|e| !e.is_empty()) {
            return self.error_reply(500, &e, started.elapsed() >= deadline);
        }
        // R123 (alt audit F3): a reply without `Result` (a version drift or
        // a wrong endpoint) is not an empty answer: fail closed.
        let Some(result) = reply.result else {
            bail!("zoekt /api/search reply has no Result");
        };
        Ok(Ok(Reply::Ok(result)))
    }

    fn error_reply<L>(
        &self,
        status: u16,
        msg: &str,
        past_deadline: bool,
    ) -> anyhow::Result<Result<Reply<L>, ToolError>> {
        if past_deadline || msg.contains("context deadline exceeded") {
            return Ok(Ok(Reply::Budget));
        }
        if status == 400 {
            eprintln!("zoekt backend: query refused (HTTP 400): {msg}");
            return Ok(Err(super::pattern_refused()));
        }
        bail!("zoekt /api/search HTTP {status}: {msg}")
    }

    /// Re-run the pin check when it is due; `Err` once drift was seen.
    fn recheck(&self) -> Result<(), ToolError> {
        if self.drifted.load(Ordering::Relaxed) {
            // The drift was logged when it was seen; identity's `drifted`
            // flag stops a batch. Nothing in the answer names the engine.
            return Err(ToolError::internal());
        }
        let mut last = self.last_check.lock().unwrap_or_else(|e| e.into_inner());
        if last.elapsed() < self.recheck {
            return Ok(());
        }
        let ok = self
            .list()
            .and_then(|served| self.check_pins(&served))
            .map(|missing| missing == self.missing);
        match ok {
            Ok(true) => {
                *last = Instant::now();
                Ok(())
            }
            Ok(false) => {
                eprintln!("zoekt backend: the set of indexed refs changed; refusing to serve");
                self.drifted.store(true, Ordering::Relaxed);
                Err(ToolError::internal())
            }
            Err(e) if format!("{e:#}").contains("other than the catalog's pins") => {
                eprintln!("zoekt backend: {e:#}");
                self.drifted.store(true, Ordering::Relaxed);
                Err(ToolError::internal())
            }
            Err(e) => {
                eprintln!("zoekt backend: pin recheck failed: {e:#}");
                Err(ToolError::internal())
            }
        }
    }

    fn convert<L: LineText>(
        &self,
        ctx: &Ctx,
        prog: &Program,
        scope: &Scope,
        r: ZResult<L>,
        caps: Option<Caps>,
        found: &mut Found,
    ) -> Result<(), ToolError> {
        if let Some(c) = caps {
            // Counted on the raw reply, before any local filtering.
            let docs = r.files.as_deref().map_or(0, <[_]>::len);
            if capped_short(c, docs, &r) {
                found.shortfall.push(Shortfall {
                    kind: ShortfallKind::Budget,
                    rf: None,
                    count: None,
                });
            }
        }
        let mut by_name: HashMap<(&str, &str), RefHandle> = HashMap::new();
        for h in scope.refs() {
            by_name.insert(ctx.ref_name(h), *h);
        }
        for f in r.files.as_deref().unwrap_or_default() {
            let mut lines: Vec<&ZLine<L>> = f
                .line_matches
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|l| !l.file_name && l.line_number > 0)
                .collect();
            if lines.is_empty() {
                continue;
            }
            lines.sort_by_key(|l| l.line_number);
            lines.dedup_by_key(|l| l.line_number);
            let placeholder = only_placeholder(f);
            for b in f.branches.as_deref().unwrap_or_default() {
                let Some(&rf) = by_name.get(&(f.repository.as_str(), b.as_str())) else {
                    continue;
                };
                if placeholder
                    && self
                        .placeholders
                        .get(&(f.repository.clone(), b.clone()))
                        .is_some_and(|s| s.contains(&f.file_name))
                {
                    continue;
                }
                if !prog.occ_passes(&f.repository, &f.file_name) {
                    continue;
                }
                let mut text = Vec::new();
                let mut raw_lines = Vec::new();
                for l in &lines {
                    match l.line.as_ref().map(LineText::bytes) {
                        Some(Some(bytes)) => {
                            let n = l.line_number;
                            text.push((n, line_text(n, bytes, &mut raw_lines)));
                        }
                        // Missing or malformed base64: not a well-formed
                        // reply; never a row with a silently missing line.
                        Some(None) | None if L::KEEPS => {
                            eprintln!("zoekt backend: malformed line in reply");
                            return Err(ToolError::internal());
                        }
                        _ => {}
                    }
                }
                found.groups.push(Group {
                    rf,
                    path: f.file_name.clone(),
                    lines: text,
                    raw_lines,
                    match_count: lines.len() as u64,
                    score: 0,
                    // An alt backend reports no match spans (`search_code`
                    // refuses `spans` there).
                    spans: None,
                });
            }
        }
        if r.files_skipped_due_to_cancellation > 0 {
            found.shortfall.push(Shortfall {
                kind: ShortfallKind::Budget,
                rf: None,
                count: None,
            });
        }
        // Under caps, skipped files and shards are the caps at work: the
        // `budget` above. Uncapped, they are an engine fault.
        let skips = if caps.is_some() {
            r.crashes
        } else {
            r.files_skipped + r.shards_skipped + r.crashes
        };
        if skips > 0 {
            eprintln!(
                "zoekt backend: FilesSkipped {} ShardsSkipped {} Crashes {}",
                r.files_skipped, r.shards_skipped, r.crashes
            );
            found.shortfall.push(Shortfall {
                kind: ShortfallKind::BackendError,
                rf: None,
                count: None,
            });
        }
        Ok(())
    }

    /// Whether the tree of the scope ref `h` holds [`SG_IGNORE`].
    fn has_sg_ignore(&self, ctx: &Ctx, h: &RefHandle) -> Result<bool, ToolError> {
        let key = (
            ctx.ref_name(h).0.to_string(),
            ctx.indexed_commit(h).to_string(),
        );
        if let Some(b) = self
            .sg_ignore
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok(*b);
        }
        let tree = ctx.tree(h)?;
        let has = tree
            .items
            .binary_search_by(|it| it.path.as_str().cmp(SG_IGNORE))
            .is_ok_and(|i| tree.items[i].kind != crate::trees::ItemKind::Dir);
        self.sg_ignore
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, has);
        Ok(has)
    }

    /// `ref_not_indexed` and `not_indexed` shortfalls of `scope`.
    fn disclose(
        &self,
        ctx: &Ctx,
        prog: &Program,
        scope: &Scope,
        found: &mut Found,
    ) -> Result<(), ToolError> {
        let min_len = min_positive_len(prog);
        for h in scope.refs() {
            let (repo, name) = ctx.ref_name(h);
            let key = (repo.to_string(), name.to_string());
            if self.missing.contains(&key) {
                found.shortfall.push(Shortfall {
                    kind: ShortfallKind::RefNotIndexed,
                    rf: Some(*h),
                    count: None,
                });
                continue;
            }
            if self.has_sg_ignore(ctx, h)? {
                let tree = ctx.tree(h)?;
                let n = tree
                    .items
                    .iter()
                    .filter(|it| {
                        it.verdict == ItemVerdict::Searchable
                            && prog.occ_passes(repo, &it.path)
                            && placeholder_may_match(it.size, min_len)
                    })
                    .count() as u64;
                if n > 0 {
                    found.shortfall.push(Shortfall {
                        kind: ShortfallKind::NotIndexed,
                        rf: Some(*h),
                        count: Some(n),
                    });
                }
                continue;
            }
            let Some(paths) = self.placeholders.get(&key) else {
                continue;
            };
            let passing: Vec<&String> = paths.iter().filter(|p| prog.occ_passes(repo, p)).collect();
            if passing.is_empty() {
                continue;
            }
            let tree = ctx.tree(h)?;
            let n = passing
                .iter()
                .filter(|p| {
                    tree.items
                        .binary_search_by(|it| it.path.as_str().cmp(p.as_str()))
                        .is_ok_and(|i| {
                            let it = &tree.items[i];
                            it.verdict == ItemVerdict::Searchable
                                && placeholder_may_match(it.size, min_len)
                        })
                })
                .count() as u64;
            if n > 0 {
                found.shortfall.push(Shortfall {
                    kind: ShortfallKind::NotIndexed,
                    rf: Some(*h),
                    count: Some(n),
                });
            }
        }
        Ok(())
    }

    /// The Zoekt query for `prog` over `scope`.
    pub fn query(&self, ctx: &Ctx, prog: &Program, scope: &Scope) -> Result<Translated, ToolError> {
        let repos: BTreeSet<&str> = scope.refs().iter().map(|h| ctx.ref_name(h).0).collect();
        let push = (repos.len() < self.catalog_repos && repos.len() <= MAX_REPO_PUSHDOWN)
            .then(|| repos.into_iter().collect::<Vec<_>>());
        translate(prog, push.as_deref())
    }
}

enum CallResult {
    Resp(ureq::http::Response<ureq::Body>),
    Timeout,
    Err(String),
}

impl SearchBackend for ZoektBackend {
    fn name(&self) -> &'static str {
        "zoekt"
    }

    fn served_refs(&self) -> Vec<(String, String, String)> {
        self.served.clone()
    }

    fn identity_config(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut m = serde_json::Map::new();
        m.insert("zoekt_pin".into(), ZOEKT_PIN.into());
        m.insert("zoekt_limits".into(), self.limits.to_string().into());
        m.insert(
            "zoekt_build".into(),
            self.build.as_deref().unwrap_or("undeclared").into(),
        );
        m.insert(
            "zoekt_re2_threshold".into(),
            self.re2_threshold
                .map_or(serde_json::Value::Null, Into::into),
        );
        m.insert("zoekt_url".into(), self.origin.clone().into());
        m.insert(
            "drifted".into(),
            self.drifted.load(Ordering::Relaxed).into(),
        );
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
        self.recheck()?;
        let Translated { query: q, lossy } = self.query(ctx, prog, scope)?;
        let mut found = Found::default();
        if lossy {
            found.shortfall.push(Shortfall {
                kind: ShortfallKind::BackendError,
                rf: None,
                count: None,
            });
        }
        let fail = |e: anyhow::Error| {
            eprintln!("zoekt backend: {e:#}");
            ToolError::internal()
        };
        let caps = self.limits.caps(opts.k);
        let reply = if opts.line_text {
            self.search::<KeepLine>(&q, caps, deadline)
                .map_err(fail)??
                .map(|r| self.convert(ctx, prog, scope, r, caps, &mut found))
        } else {
            self.search::<SkipLine>(&q, caps, deadline)
                .map_err(fail)??
                .map(|r| self.convert(ctx, prog, scope, r, caps, &mut found))
        };
        match reply {
            Some(r) => r?,
            None => found.shortfall.push(Shortfall {
                kind: ShortfallKind::Budget,
                rf: None,
                count: None,
            }),
        }
        self.disclose(ctx, prog, scope, &mut found)?;
        Ok(found)
    }

    fn explain(
        &self,
        ctx: &Ctx,
        prog: &Program,
        scope: &Scope,
        deadline: Duration,
    ) -> Result<BackendPlan, ToolError> {
        Ok(BackendPlan {
            name: "zoekt",
            query: Some(self.query(ctx, prog, scope)?.query),
            pin: Some(ZOEKT_PIN.to_string()),
            deadline_s: deadline.as_secs(),
            note: format!(
                "Zoekt, limits {}: uncapped calls fetch the whole match set and cut it locally \
                 in canonical order; capped top-k calls disclose a possible cut as budget \
                 (thesis-test §17.3); deviations: docs/design/alt-backends.md §9",
                self.limits
            ),
            ..Default::default()
        })
    }
}

/// Whether a capped reply may hold less than the match set (the rule in
/// the module docs): then the answer is a `budget` shortfall.
fn capped_short<L>(c: Caps, docs: usize, r: &ZResult<L>) -> bool {
    docs >= c.docs
        || r.file_count != docs as u64
        || r.files_skipped > 0
        || r.shards_skipped > 0
        || r.files_skipped_due_to_cancellation > 0
        || r.match_count >= c.total
}

impl<L> Reply<L> {
    /// `Some(f(result))`, or `None` for a budget stop.
    fn map<T>(self, f: impl FnOnce(ZResult<L>) -> T) -> Option<T> {
        match self {
            Reply::Ok(r) => Some(f(r)),
            Reply::Budget => None,
        }
    }
}

/// Quote `s` as a Zoekt string literal (`\` and `"` escaped).
pub fn zoekt_quote(s: &str) -> String {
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

/// A translated program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Translated {
    /// The Zoekt query.
    pub query: String,
    /// Some atom's Go reading can lose lines lanternfish matches
    /// ([`super::re2::Emitted`]): the answer is `backend_error`.
    pub lossy: bool,
}

/// The Zoekt query of a program: `case:yes`, an optional `repo:`
/// pushdown (exact ids), `file:` pushdowns of the positive path and
/// language filters (supersets), and the content formula with each atom
/// printed by [`super::re2::atom`]. Every filter is applied again locally.
///
/// Zoekt returns a file's lines from the atoms it reaches through nodes it
/// found true (`visitMatches` at the pin), so a true positive atom under a
/// false `And` inside an `Or` gives no lines: `(alpha beta) or gamma` on a
/// file without beta would give only the gamma lines. When the formula has
/// an `And` directly under an `Or` (outside every `Not`), the query gets
/// `(a1 or … or an)` over the positive atoms as one more conjunct. A file
/// that satisfies the formula has a true positive atom, so the file set is
/// unchanged, and Zoekt evaluates every child of an `Or`, so each true
/// atom's lines come back.
pub fn translate(prog: &Program, repos: Option<&[&str]>) -> Result<Translated, ToolError> {
    fn node(
        n: &CNode,
        neg: bool,
        prog: &Program,
        out: &mut String,
        lossy: &mut bool,
    ) -> Result<(), ToolError> {
        match n {
            CNode::Atom(i) => {
                let e = re2::atom(&prog.atoms()[*i], neg).map_err(|e| {
                    eprintln!("zoekt backend: printing atom {i}: {e}");
                    ToolError::internal()
                })?;
                if (neg && !e.exact) || (!neg && !e.superset) {
                    *lossy = true;
                }
                out.push_str("content:");
                out.push_str(&zoekt_quote(&e.text));
            }
            CNode::Not(x) => {
                out.push('-');
                if matches!(**x, CNode::Atom(_)) {
                    node(x, !neg, prog, out, lossy)?;
                } else {
                    out.push('(');
                    node(x, !neg, prog, out, lossy)?;
                    out.push(')');
                }
            }
            CNode::And(xs) | CNode::Or(xs) => {
                let sep = if matches!(n, CNode::And(_)) {
                    " "
                } else {
                    " or "
                };
                out.push('(');
                for (i, x) in xs.iter().enumerate() {
                    if i > 0 {
                        out.push_str(sep);
                    }
                    node(x, neg, prog, out, lossy)?;
                }
                out.push(')');
            }
        }
        Ok(())
    }
    let mut s = String::from("case:yes ");
    if let Some(repos) = repos {
        s.push('(');
        for (i, r) in repos.iter().enumerate() {
            if i > 0 {
                s.push_str(" or ");
            }
            s.push_str("repo:");
            s.push_str(&zoekt_quote(&format!("^{}$", regex_syntax::escape(r))));
        }
        if repos.is_empty() {
            // Unreachable (a scope is non-empty); match nothing rather than
            // everything.
            s.push_str("repo:\"^$\"");
        }
        s.push_str(") ");
    }
    for clause in file_pushdowns(prog) {
        s.push_str(&clause);
        s.push(' ');
    }
    let mut lossy = false;
    node(prog.content(), false, prog, &mut s, &mut lossy)?;
    if and_under_or(prog.content()) {
        let mut atoms: Vec<String> = Vec::new();
        for i in (0..prog.atoms().len()).filter(|&i| prog.is_positive(i)) {
            let mut a = String::new();
            node(&CNode::Atom(i), false, prog, &mut a, &mut lossy)?;
            if !atoms.contains(&a) {
                atoms.push(a);
            }
        }
        s.push(' ');
        if let [one] = atoms.as_slice() {
            s.push_str(one);
        } else {
            s.push('(');
            s.push_str(&atoms.join(" or "));
            s.push(')');
        }
    }
    Ok(Translated { query: s, lossy })
}

/// Does an `And` sit directly under an `Or`, outside every `Not`? Only
/// then can a true positive atom have a false ancestor below a true one
/// (a true `And` has only true children; a false `Or` has no true child).
fn and_under_or(n: &CNode) -> bool {
    match n {
        CNode::Atom(_) | CNode::Not(_) => false,
        CNode::And(xs) => xs.iter().any(and_under_or),
        CNode::Or(xs) => xs
            .iter()
            .any(|x| matches!(x, CNode::And(_)) || and_under_or(x)),
    }
}

/// `file:` clauses (RE2 accepts `regex_syntax::escape`'s escapes, all
/// ASCII punctuation), each a superset of one positive filter group made of
/// `scope.path` globs with a literal prefix and `lang:` filters. Negated
/// groups, `file:` regexes and globs without a literal prefix are not
/// pushed down.
pub fn file_pushdowns(prog: &Program) -> Vec<String> {
    let mut out = Vec::new();
    'groups: for g in prog.filters() {
        if g.negated {
            continue;
        }
        let mut alts = Vec::new();
        for f in &g.alts {
            let re = match f {
                Filter::Path(glob) => match glob_prefix(glob.regex()) {
                    Some(p) if !p.is_empty() => format!("^{}", regex_syntax::escape(&p)),
                    _ => continue 'groups,
                },
                Filter::Lang(l) => match lang_regex(l) {
                    Some(r) => r,
                    None => continue 'groups,
                },
                Filter::Repo(_) | Filter::File(_) => continue 'groups,
            };
            alts.push(format!("file:{}", zoekt_quote(&re)));
        }
        if alts.len() == 1 {
            out.push(alts.pop().unwrap_or_default());
        } else if !alts.is_empty() {
            out.push(format!("({})", alts.join(" or ")));
        }
    }
    out
}

/// The literal prefix of an anchored path regex (the glob's static part).
fn glob_prefix(regex: &str) -> Option<String> {
    let hir = regex_syntax::Parser::new().parse(regex).ok()?;
    let parts: Vec<&regex_syntax::hir::Hir> = match hir.kind() {
        HirKind::Concat(xs) => xs.iter().collect(),
        _ => vec![&hir],
    };
    let mut it = parts.into_iter();
    match it.next()?.kind() {
        HirKind::Look(Look::Start) => {}
        _ => return None,
    }
    let mut bytes = Vec::new();
    for p in it {
        match p.kind() {
            HirKind::Literal(l) => bytes.extend_from_slice(&l.0),
            _ => break,
        }
    }
    String::from_utf8(bytes).ok()
}

/// A superset regex of `lang:` (extensions case-insensitively, exact file
/// names), or `None` when the language has neither.
fn lang_regex(l: &Lang) -> Option<String> {
    let mut alts = Vec::new();
    if !l.extensions.is_empty() {
        let exts: Vec<String> = l
            .extensions
            .iter()
            .map(|e| regex_syntax::escape(e))
            .collect();
        alts.push(format!("\\.(?i:{})", exts.join("|")));
    }
    if !l.filenames.is_empty() {
        let names: Vec<String> = l
            .filenames
            .iter()
            .map(|n| regex_syntax::escape(n))
            .collect();
        alts.push(format!("(?:^|/)(?:{})", names.join("|")));
    }
    (!alts.is_empty()).then(|| format!("(?:{})$", alts.join("|")))
}

/// The shortest match, in bytes, of any positive atom: a line shorter than
/// this cannot be a row. 0 when unknown.
fn min_positive_len(prog: &Program) -> usize {
    prog.atoms()
        .iter()
        .enumerate()
        .filter(|(i, _)| prog.is_positive(*i))
        .map(|(_, q)| match q.hir() {
            Ok(h) => h.properties().minimum_len().unwrap_or(usize::MAX),
            Err(_) => 0,
        })
        .min()
        .unwrap_or(0)
}

/// Can a file of `size` bytes (`None`: unknown) hold a line of at least
/// `min_len` bytes? Every line of a file is at most its size.
pub fn placeholder_may_match(size: Option<u64>, min_len: usize) -> bool {
    size.is_none_or(|s| s >= min_len as u64)
}

/// A line's text: base64-decoded, the trailing `\n` dropped (`\r` kept,
/// contracts §3), lossy UTF-8 (`crate::core::line_text`).
fn line_text(n: u64, mut bytes: Vec<u8>, raw_lines: &mut crate::core::RawLines) -> String {
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    crate::core::line_text(n, &bytes, raw_lines)
}

/// Standard padded base64, as Go's `encoding/json` writes `[]byte`.
/// `None` on malformed input.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(u32::from(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    }
    let bytes = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= val(c)? << (18 - 6 * i);
        }
        match chunk.len() {
            4 => out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]),
            3 => out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8]),
            2 => out.push((acc >> 16) as u8),
            _ => return None,
        }
    }
    Some(out)
}

fn only_placeholder<L: LineText>(f: &ZFile<L>) -> bool {
    let lines: Vec<&ZLine<L>> = f
        .line_matches
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|l| !l.file_name && l.line_number > 0)
        .collect();
    matches!(lines[..], [only] if only.line_number == 1
        && only.line.as_ref().is_some_and(LineText::is_not_indexed))
}

/// The `Line` field of a line match: kept (base64 text) or skipped while
/// parsing (only the placeholder bit survives).
trait LineText: for<'de> Deserialize<'de> + Default + std::fmt::Debug {
    /// Whether the text is kept (so `bytes` is `None` only when malformed).
    const KEEPS: bool;
    /// The decoded bytes, if kept.
    fn bytes(&self) -> Option<Vec<u8>>;
    /// Exactly one of the placeholder lines.
    fn is_not_indexed(&self) -> bool;
}

#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
struct KeepLine(String);

impl LineText for KeepLine {
    const KEEPS: bool = true;
    fn bytes(&self) -> Option<Vec<u8>> {
        base64_decode(&self.0)
    }
    fn is_not_indexed(&self) -> bool {
        NOT_INDEXED_LINES_B64.contains(&self.0.as_str())
    }
}

#[derive(Debug, Default)]
struct SkipLine {
    not_indexed: bool,
}

impl<'de> Deserialize<'de> for SkipLine {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = SkipLine;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a base64 line")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<SkipLine, E> {
                Ok(SkipLine {
                    not_indexed: NOT_INDEXED_LINES_B64.contains(&v),
                })
            }
        }
        d.deserialize_str(V)
    }
}

impl LineText for SkipLine {
    const KEEPS: bool = false;
    fn bytes(&self) -> Option<Vec<u8>> {
        None
    }
    fn is_not_indexed(&self) -> bool {
        self.not_indexed
    }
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
    match_count: u64,
    files_skipped: u64,
    files_skipped_due_to_cancellation: u64,
    shards_skipped: u64,
    crashes: u64,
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
    line: Option<L>,
    line_number: u64,
    file_name: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::FilterGroup;
    use lanternfish_core::{Query, QueryClass};

    fn q(p: &str, regex: bool, cs: bool) -> Query {
        Query {
            id: "t".into(),
            class: QueryClass::C1,
            pattern: p.into(),
            is_regex: regex,
            case_sensitive: cs,
            filters: Default::default(),
            k: None,
        }
    }

    #[test]
    fn translation() {
        use CNode::*;
        let t = |p: &Program, r: Option<&[&str]>| translate(p, r).unwrap().query;
        let p = Program::single(q("a.b", false, true)).unwrap();
        assert_eq!(t(&p, None), r#"case:yes content:"a\\.b""#);
        let p = Program::single(q("Foo\"x", false, false)).unwrap();
        assert_eq!(
            t(&p, Some(&["fixtures/alpha-fork"])),
            r#"case:yes (repo:"^fixtures/alpha\\-fork$") content:"(?i)Foo\\\"x""#
        );
        let p = Program::new(
            vec![
                q("a", false, true),
                q("b", true, false),
                q("c", false, true),
            ],
            And(vec![
                Or(vec![Atom(0), Atom(1)]),
                Not(Box::new(Atom(2))),
                Not(Box::new(And(vec![Atom(0), Atom(2)]))),
            ]),
            vec![],
        )
        .unwrap();
        assert_eq!(
            t(&p, Some(&["r1", "r2"])),
            r#"case:yes (repo:"^r1$" or repo:"^r2$") ((content:"a" or content:"(?i)b") -content:"c" -((content:"a" content:"c")))"#
        );
        assert!(!translate(&p, None).unwrap().lossy);
        // An And under an Or: the positive atoms are conjoined once each
        // (c is positive too; the negated d is left out).
        let p = Program::new(
            vec![
                q("alpha", false, true),
                q("beta", false, true),
                q("gamma", false, true),
                q("d", false, true),
            ],
            Or(vec![
                And(vec![Atom(0), Atom(1), Not(Box::new(Atom(3)))]),
                Atom(2),
                Atom(0),
            ]),
            vec![],
        )
        .unwrap();
        assert_eq!(
            t(&p, None),
            r#"case:yes ((content:"alpha" content:"beta" -content:"d") or content:"gamma" or content:"alpha") (content:"alpha" or content:"beta" or content:"gamma")"#
        );
        // An And under an Or under a Not adds nothing (no positive atom
        // is below it), nor does an Or under an And.
        let p = Program::new(
            vec![
                q("a", false, true),
                q("b", false, true),
                q("c", false, true),
            ],
            And(vec![
                Or(vec![Atom(0), Atom(1)]),
                Not(Box::new(Or(vec![And(vec![Atom(0), Atom(2)]), Atom(2)]))),
            ]),
            vec![],
        )
        .unwrap();
        assert_eq!(
            t(&p, None),
            r#"case:yes ((content:"a" or content:"b") -(((content:"a" content:"c") or content:"c")))"#
        );
        // One positive atom: the conjunct is the atom itself.
        let p = Program::new(
            vec![q("a", false, true), q("b", false, true)],
            Or(vec![And(vec![Atom(0), Not(Box::new(Atom(1)))]), Atom(0)]),
            vec![],
        )
        .unwrap();
        assert_eq!(
            t(&p, None),
            r#"case:yes ((content:"a" -content:"b") or content:"a") content:"a""#
        );
    }

    #[test]
    fn findings_constructs() {
        use CNode::*;
        let re = |p: &str| q(p, true, true);
        // A NOT atom that could span a newline in Go is sent per line.
        let p = Program::new(
            vec![re("hello"), re(r"world\s+world")],
            And(vec![Atom(0), Not(Box::new(Atom(1)))]),
            vec![],
        )
        .unwrap();
        let tr = translate(&p, None).unwrap();
        assert_eq!(
            tr.query,
            r#"case:yes (content:"hello" -content:"world[\\x{9}\\x{b}-\\x{d}\\x{20}]+world")"#
        );
        assert!(!tr.lossy);
        // A lone `[^z]` under a NOT: Go reads a code point, so not exact.
        let p = Program::new(
            vec![re("hello"), re("world[^z]world")],
            And(vec![Atom(0), Not(Box::new(Atom(1)))]),
            vec![],
        )
        .unwrap();
        assert!(translate(&p, None).unwrap().lossy);
        // Rust-only class syntax and text anchors.
        let one = |p: &str| translate(&Program::single(re(p)).unwrap(), None).unwrap();
        assert_eq!(
            one("[[ab]c]at").query,
            r#"case:yes content:"[\\x{61}-\\x{63}]at""#
        );
        assert_eq!(one(r"\Afoo").query, r#"case:yes content:"(?m:^)foo""#);
        assert!(one("a..b").lossy);
        assert!(!one("foo.bar").lossy);
    }

    #[test]
    fn pushdowns_and_placeholders() {
        use crate::canon::path_glob;
        let p = Program::single(q("TODO", false, true))
            .unwrap()
            .and_filter(FilterGroup::one(Filter::Path(
                path_glob("src/pay-ments/**").unwrap(),
            )));
        assert_eq!(
            translate(&p, None).unwrap().query,
            r#"case:yes file:"^src/pay\\-ments/" content:"TODO""#
        );
        let p = Program::single(q("TODO", false, true))
            .unwrap()
            .and_filter(FilterGroup::one(Filter::Path(
                path_glob("**/*.rs").unwrap(),
            )));
        assert_eq!(
            translate(&p, None).unwrap().query,
            r#"case:yes content:"TODO""#
        );
        let mut neg = FilterGroup::one(Filter::Path(path_glob("src/**").unwrap()));
        neg.negated = true;
        let p = Program::single(q("TODO", false, true))
            .unwrap()
            .and_filter(neg);
        assert_eq!(
            translate(&p, None).unwrap().query,
            r#"case:yes content:"TODO""#
        );
        let go = crate::lang::LANGS.iter().find(|l| l.name == "go").unwrap();
        let p = Program::single(q("TODO", false, true))
            .unwrap()
            .and_filter(FilterGroup::one(Filter::Lang(go)));
        assert!(
            translate(&p, None)
                .unwrap()
                .query
                .contains(r#"file:"(?:\\.(?i:go"#)
        );

        assert_eq!(
            min_positive_len(&Program::single(q("parseConfig", false, true)).unwrap()),
            11
        );
        assert!(!placeholder_may_match(Some(1), 11));
        assert!(!placeholder_may_match(Some(2), 3));
        assert!(placeholder_may_match(Some(2), 2));
        assert!(placeholder_may_match(None, 11));
        assert!(placeholder_may_match(Some(1), 1));
    }

    #[test]
    fn loopback_only() {
        assert_eq!(
            loopback_origin("http://127.0.0.1:6070").unwrap(),
            "http://127.0.0.1:6070"
        );
        assert_eq!(
            loopback_origin("http://localhost:6070/").unwrap(),
            "http://127.0.0.1:6070"
        );
        assert_eq!(
            loopback_origin("http://[::1]:6070").unwrap(),
            "http://[::1]:6070"
        );
        for bad in [
            "https://127.0.0.1:6070",
            "http://10.0.0.1:6070",
            "http://example.test:6070",
            "http://127.0.0.1:6070/api",
            "http://u@127.0.0.1:6070",
            "127.0.0.1:6070",
        ] {
            assert!(loopback_origin(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn base64_and_lines() {
        assert_eq!(base64_decode("aGVsbG8K").unwrap(), b"hello\n");
        assert_eq!(base64_decode("YQ==").unwrap(), b"a");
        assert!(base64_decode("a$==").is_none());
        assert_eq!(line_text(1, b"x\r\n".to_vec(), &mut Vec::new()), "x\r");
        assert!(KeepLine(NOT_INDEXED_LINES_B64[2].into()).is_not_indexed());
    }

    #[test]
    fn capped_reader() {
        let mut c = Capped {
            inner: &b"0123456789"[..],
            left: 4,
            over: false,
        };
        let mut v = Vec::new();
        assert!(c.read_to_end(&mut v).is_err());
        assert!(c.over);
        let mut c = Capped {
            inner: &b"0123"[..],
            left: 4,
            over: false,
        };
        let mut v = Vec::new();
        c.read_to_end(&mut v).unwrap();
        assert_eq!(v, b"0123");
        assert!(!c.over);
    }
}

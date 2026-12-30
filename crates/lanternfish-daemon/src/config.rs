//! The daemon's TOML config (design `e2e.md` §6.1).
//!
//! Unknown keys are errors at every level. [`Config::load`] parses and
//! validates everything that can be checked without a host: ids, links,
//! grants, listeners, secret handles and their file modes. It never logs
//! or returns a secret's content.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::cred::SecretRef;
use lanternfish_scm::model::{HostId, UnixMillis};
use lanternfish_scm::policy::Glob;
use serde::Deserialize;

use lanternfish_server::admission::InFlightCaps;
use lanternfish_server::release_refs::NameRule;
use lanternfish_server::zoekt_api::ApiSearchPolicy;
pub use lanternfish_server::zoekt_api::PartialMode;

/// A role of the binary (design §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Sync,
    Index,
    Serve,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Sync => "sync",
            Role::Index => "index",
            Role::Serve => "serve",
        }
    }
}

fn default_roles() -> Vec<Role> {
    vec![Role::Sync, Role::Index, Role::Serve]
}

/// The whole config.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// `scm/state.sqlite`, `mirrors/`, `index/` live under it.
    pub data_dir: PathBuf,
    #[serde(default = "default_roles")]
    pub roles: Vec<Role>,
    #[serde(default)]
    pub log: LogConfig,
    pub serve: ServeConfig,
    #[serde(default)]
    pub ops: Option<OpsConfig>,
    #[serde(default)]
    pub receiver: Option<ReceiverConfig>,
    pub auth: AuthConfig,
    #[serde(default)]
    pub perms: PermsConfig,
    #[serde(default)]
    pub index: Option<IndexConfig>,
    #[serde(default)]
    pub sync: SyncConfig,
    #[serde(default, rename = "host")]
    pub hosts: Vec<HostConfig>,
    #[serde(default, rename = "principal")]
    pub principals: Vec<PrincipalConfig>,
    #[serde(default, rename = "grant")]
    pub grants: Vec<GrantConfig>,
    #[serde(default)]
    pub secrets: SecretsConfig,
    /// `[history]` (docs/design/history.md §11): the history tools. Off
    /// by default.
    #[serde(default)]
    pub history: HistoryConfig,
    /// `[deps]`: the dependency graph the daemon builds by itself. Off by
    /// default, and in this version always.
    #[serde(default)]
    pub deps: DepsConfig,
    /// `[scip]`: precise navigation data from an index store. Off when absent.
    #[serde(default)]
    pub scip: Option<ScipConfig>,
    /// `[quickstart]` (R175): written by the solo quick start's `init`
    /// only, when its scan skipped something.
    #[serde(default)]
    pub quickstart: Option<QuickstartConfig>,
}

/// `[quickstart]` (R175): the quick start's scan skipped `skipped`
/// directories that may hold repositories. Every answer to `principal`
/// (and to no one else) is incomplete with one `setup_skipped` entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuickstartConfig {
    pub skipped: u64,
    pub principal: String,
}

/// `[history]` (docs/design/history.md §11): the history tools
/// (`file_history`, `blame`, `line_history`, `list_commits`, `read_commit`)
/// and commit metadata search, on the default arm only. Accepted keys:
/// `enabled`, `content_search` (only `false`: `type:diff` and `message:`
/// are not built), `show_emails`, `blame_max_lines`, the cursor ages
/// (`cursor_max_age_idle_s`, `cursor_max_age_abs_s`) and the spill caps
/// (`spill_max_bytes`, `spill_max_chains`). The design's walk budgets and
/// `message_max_bytes` are constants in the server, not keys: they are
/// refused as unknown keys, never parsed and ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryConfig {
    /// Serve the history tools (default false).
    #[serde(default)]
    pub enabled: bool,
    /// `type:diff` and `message:` (S5): only `false` is accepted.
    #[serde(default)]
    pub content_search: bool,
    /// Serve commit emails (default true, LD-H1); `false` redacts them
    /// and email-shaped names and trailer values (H5).
    #[serde(default = "d_true")]
    pub show_emails: bool,
    /// Most lines one `blame` call serves (default 500).
    #[serde(default = "default_blame_max_lines")]
    pub blame_max_lines: u32,
    /// Maximum inactivity for a history page chain.
    #[serde(default = "default_history_idle")]
    pub cursor_max_age_idle_s: u32,
    /// Maximum total lifetime of one history page chain.
    #[serde(default = "default_history_absolute")]
    pub cursor_max_age_abs_s: u32,
    /// Total spill-file bytes across principals.
    #[serde(default = "default_spill_bytes")]
    pub spill_max_bytes: u64,
    /// Maximum simultaneous history chains with spill files.
    #[serde(default = "default_spill_chains")]
    pub spill_max_chains: u32,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        HistoryConfig {
            enabled: false,
            content_search: false,
            show_emails: true,
            blame_max_lines: lanternfish_server::history::DEFAULT_BLAME_MAX_LINES,
            cursor_max_age_idle_s: default_history_idle(),
            cursor_max_age_abs_s: default_history_absolute(),
            spill_max_bytes: default_spill_bytes(),
            spill_max_chains: default_spill_chains(),
        }
    }
}

impl HistoryConfig {
    /// The server's history configuration.
    pub fn core(&self) -> lanternfish_server::history::HistoryConfig {
        lanternfish_server::history::HistoryConfig {
            show_emails: self.show_emails,
            spill_max_bytes: self.spill_max_bytes,
            spill_max_chains: self.spill_max_chains,
            blame_max_lines: self.blame_max_lines,
            cursor_max_age_idle: std::time::Duration::from_secs(self.cursor_max_age_idle_s.into()),
            cursor_max_age_abs: std::time::Duration::from_secs(self.cursor_max_age_abs_s.into()),
            ..Default::default()
        }
    }
}

fn default_spill_bytes() -> u64 {
    lanternfish_server::history::DEFAULT_SPILL_MAX_BYTES
}

fn default_spill_chains() -> u32 {
    lanternfish_server::history::DEFAULT_SPILL_MAX_CHAINS
}

fn default_history_idle() -> u32 {
    lanternfish_server::history::DEFAULT_CURSOR_IDLE_S
}

fn default_history_absolute() -> u32 {
    lanternfish_server::history::DEFAULT_CURSOR_ABS_S
}

fn default_blame_max_lines() -> u32 {
    lanternfish_server::history::DEFAULT_BLAME_MAX_LINES
}

/// `[scip]`: the index role takes SCIP indexes that something else has made from
/// a store and keeps prepared data beside the index ([`crate::scip`]). Nothing
/// serves it yet. It needs `[index.nav]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScipConfig {
    /// The store's directory. Absent: off.
    #[serde(default)]
    pub store: Option<PathBuf>,
    /// The refs whose commits get precise data, as globs over the full ref name.
    /// Absent: each repository's default branch.
    #[serde(default)]
    pub refs: Option<Vec<String>>,
}

impl ScipConfig {
    /// Most patterns of `refs`.
    pub const MAX_REFS: usize = 256;

    /// The patterns of `refs`, none for the default branches.
    pub fn ref_globs(&self) -> Result<Option<Vec<Glob>>> {
        let Some(refs) = &self.refs else {
            return Ok(None);
        };
        ensure!(
            (1..=Self::MAX_REFS).contains(&refs.len()),
            "scip.refs must have 1 to {} patterns; leave it out for the default branches",
            Self::MAX_REFS
        );
        let parse = |p: &String| {
            ensure!(
                p.starts_with("refs/heads/") || p.starts_with("refs/tags/"),
                "scip.refs: pattern {p:?} must start with refs/heads/ or refs/tags/"
            );
            Glob::parse(p).map_err(|e| anyhow::anyhow!("scip.refs: {e}"))
        };
        refs.iter().map(parse).collect::<Result<_>>().map(Some)
    }

    fn validate(&self, has_nav: bool) -> Result<()> {
        ensure!(
            has_nav,
            "[scip] needs [index.nav] with enabled = true: precise data is part of navigation"
        );
        if let Some(store) = &self.store {
            ensure!(store.is_absolute(), "scip.store must be an absolute path");
        }
        self.ref_globs().map(|_| ())
    }
}

/// `[deps]`: the dependency graph of the indexed repositories. The index
/// role builds it in the background ([`crate::deps_build`]). This version
/// has no builder and serves nothing from it, so `enabled = true` is
/// refused ([`Config::check_startup_files`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepsConfig {
    /// Build the graph (index role), serve its tools and pages (serve role).
    #[serde(default)]
    pub enabled: bool,
    /// Above this many MiB a build ends itself (default 1024, at least 512).
    #[serde(default = "default_build_memory_mb")]
    pub build_memory_mb: u64,
    /// Dependency files read in release branches, per repository (default
    /// 1000, at least 1).
    #[serde(default = "default_release_files")]
    pub release_files: u64,
    /// Own patterns for release branches, instead of the built-in rule
    /// ([`lanternfish_server::release_refs`]); empty: default branches only.
    #[serde(default)]
    pub release_names: Option<Vec<String>>,
}

impl Default for DepsConfig {
    fn default() -> Self {
        DepsConfig {
            enabled: false,
            build_memory_mb: default_build_memory_mb(),
            release_files: default_release_files(),
            release_names: None,
        }
    }
}

impl DepsConfig {
    /// The rule for release branches (`release_names`).
    pub fn name_rule(&self) -> Result<NameRule> {
        NameRule::from_setting(self.release_names.as_deref())
            .map_err(|(n, e)| anyhow::anyhow!("deps.release_names: pattern {n:?}: {e}"))
    }
}

/// Test-only (`lanternfish-index`'s `test-seams` builds, which warn at
/// start): with the value `1`, `deps.enabled = true` is accepted.
pub const TEST_DEPS_ENV: &str = "LANTERNFISH_TEST_DEPS";

/// Whether this process accepts `deps.enabled = true`. A build without
/// test targets never does.
fn deps_available() -> bool {
    lanternfish_index::update::TEST_SEAMS && std::env::var(TEST_DEPS_ENV).is_ok_and(|v| v == "1")
}

fn default_build_memory_mb() -> u64 {
    1024
}

fn default_release_files() -> u64 {
    1000
}

/// `[secrets]`: how secret files are checked (TM-G6, `deploy.md` §5.2).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsConfig {
    /// Accept group-read (`0640`/`0440`) on a secret file whose gid is the
    /// daemon's effective gid: the Kubernetes `fsGroup` case. Group write
    /// and any other bit stay refused. Default `false` (owner-only).
    #[serde(default)]
    pub allow_group_read: bool,
}

/// Log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Json,
    Text,
}

/// Log level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    #[serde(default)]
    pub format: LogFormat,
    #[serde(default)]
    pub level: LogLevel,
    /// `run` writes its log here instead of the stderr it was started
    /// with, and reopens it on SIGHUP (R86). Absent: stderr.
    #[serde(default)]
    pub file: Option<PathBuf>,
    /// `run` writes its pid here (for newsyslog's signal), and removes it
    /// on a clean stop (R86). Absent: none.
    #[serde(default)]
    pub pid_file: Option<PathBuf>,
}

fn default_arm() -> String {
    "default".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServeConfig {
    pub listen: SocketAddr,
    /// Passed through to the server's toolset (`--arm`).
    #[serde(default = "default_arm")]
    pub arm: String,
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    /// Poll interval for a new `CURRENT` (seconds; `None` = 5).
    #[serde(default)]
    pub watch_current_s: Option<u64>,
    /// D37: how long a served ref may trail the commit lanternfish fetched
    /// for it before an answer over that ref is incomplete (`ref_stale`),
    /// in seconds from when the store's tip left the served commit;
    /// `None` = [`DEFAULT_INDEX_LAG_BOUND_S`]. Below it only
    /// `index_lag_s` moves. 0 to 86400.
    #[serde(default)]
    pub index_lag_bound_s: Option<u64>,
    #[serde(default)]
    pub allow_dev_tokens_on_network: bool,
    /// The browser UI (design `web-ui.md` §5.8); absent: off.
    #[serde(default)]
    pub ui: Option<UiConfig>,
    /// `Host` values every route of the query listener but `/healthz` and
    /// the RFC 9728 document accepts besides `localhost`, `127.0.0.1`,
    /// `::1` and the UI's public authority (DNS-rebinding defense, R128):
    /// the name agents use to reach this listener (`search.example.test`,
    /// or `host:port`).
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// How bearer tokens reach this listener (`deploy.md` §3).
    #[serde(default)]
    pub transport: Transport,
    /// With `transport = "tls_proxy"`: which proxy terminates TLS.
    #[serde(default)]
    pub trusted_proxy_note: Option<String>,
    /// With `transport = "published_loopback"`: who publishes this
    /// container's port, and on which host address (design `install.md`
    /// §3.2).
    #[serde(default)]
    pub published_loopback_note: Option<String>,
    /// In-process TLS (`transport = "tls"`; the ops listener reuses it).
    #[serde(default)]
    pub tls: Option<TlsConfig>,
    #[serde(default)]
    pub limits: LimitsConfig,
    /// `/api/search` partial results (`docs/design/api-search-partial.md`).
    #[serde(default)]
    pub api_search: ApiSearchConfig,
    /// The agent tools' `on_incomplete` default (R92,
    /// `docs/design/r92-on-incomplete.md`).
    #[serde(default)]
    pub tools: ToolsConfig,
    /// Per-principal in-flight caps (D46 item 1).
    #[serde(default)]
    pub in_flight: InFlightConfig,
    /// Ranked order (`docs/design/ranking.md` §4.7).
    #[serde(default)]
    pub rank: RankSection,
}

/// `[serve.in_flight]`: how many tool calls (and `/api/search` requests)
/// one principal may have running at once, per class (design
/// `p5-server.md` §8.1, D46 item 1). One over the cap is refused at once
/// with `overloaded` (429, retryable), never queued. Read at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InFlightConfig {
    /// `false` turns the caps off (`check-config` warns).
    #[serde(default = "d_true")]
    pub enabled: bool,
    /// Interactive calls per principal; 1 to [`MAX_IN_FLIGHT`].
    #[serde(default = "d_in_flight_interactive")]
    pub interactive: u32,
    /// Batch calls per principal; 1 to [`MAX_IN_FLIGHT`].
    #[serde(default = "d_in_flight_batch")]
    pub batch: u32,
}

/// The largest per-class in-flight cap accepted.
pub const MAX_IN_FLIGHT: u32 = 1024;

fn d_in_flight_interactive() -> u32 {
    InFlightCaps::DEFAULT.interactive.get()
}
fn d_in_flight_batch() -> u32 {
    InFlightCaps::DEFAULT.batch.get()
}

impl Default for InFlightConfig {
    fn default() -> Self {
        InFlightConfig {
            enabled: true,
            interactive: d_in_flight_interactive(),
            batch: d_in_flight_batch(),
        }
    }
}

/// `[serve.rank]`: ranked order of `search_code` (`docs/design/ranking.md`
/// §4.7). Read at start; a change needs a restart.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankSection {
    /// Whether `order: "rank"` is accepted (D53 item 5).
    #[serde(default = "d_true")]
    pub enabled: bool,
    /// The order of a request that names none (default arm only).
    #[serde(default)]
    pub default_order: lanternfish_server::rank::Order,
    /// `auto`, `strict` or `open` (the operator opt-in).
    #[serde(default)]
    pub profile: lanternfish_server::rank::ProfileSetting,
    /// Required with `profile = "open"`: who accepted its exposure.
    #[serde(default)]
    pub open_note: Option<String>,
    /// Accept `search_code`'s `rank_eval` (evaluation variants, ranking
    /// design §7.8): default `false`; the default arm only.
    #[serde(default)]
    pub eval_variants: bool,
}

impl Default for RankSection {
    fn default() -> Self {
        let d = lanternfish_server::rank::RankConfig::default();
        RankSection {
            enabled: d.enabled,
            default_order: d.default_order,
            profile: d.profile,
            open_note: d.open_note,
            eval_variants: d.eval_variants,
        }
    }
}

impl InFlightConfig {
    fn validate(&self) -> Result<()> {
        for (k, v) in [("interactive", self.interactive), ("batch", self.batch)] {
            ensure!(
                v != 0,
                "serve.in_flight.{k} = 0 would refuse every call of its class; to turn the caps \
                 off set serve.in_flight.enabled = false"
            );
            ensure!(
                v <= MAX_IN_FLIGHT,
                "serve.in_flight.{k} must be at most {MAX_IN_FLIGHT}"
            );
        }
        Ok(())
    }

    /// The caps the query server enforces (`None`: off).
    pub fn caps(&self) -> Option<InFlightCaps> {
        if !self.enabled {
            return None;
        }
        Some(InFlightCaps {
            interactive: NonZeroU32::new(self.interactive)?,
            batch: NonZeroU32::new(self.batch)?,
        })
    }
}

impl RankSection {
    /// The server core's settings.
    pub fn core(&self) -> lanternfish_server::rank::RankConfig {
        lanternfish_server::rank::RankConfig {
            enabled: self.enabled,
            default_order: self.default_order,
            profile: self.profile,
            open_note: self.open_note.clone(),
            eval_variants: self.eval_variants,
        }
    }
}

/// `[serve.api_search]`: how `/api/search` answers a shortfall. Read at
/// start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiSearchConfig {
    /// The mode when the request names none: `error` (422) or `disclose`
    /// (200 with `complete: false` and the skips named).
    #[serde(default)]
    pub on_incomplete: PartialMode,
    /// May a request ask for `disclose` when `on_incomplete = "error"`?
    #[serde(default = "d_true")]
    pub allow_partial_request: bool,
}

impl Default for ApiSearchConfig {
    fn default() -> Self {
        ApiSearchConfig {
            on_incomplete: PartialMode::Error,
            allow_partial_request: true,
        }
    }
}

impl ApiSearchConfig {
    /// The server's policy.
    pub fn policy(&self) -> ApiSearchPolicy {
        ApiSearchPolicy {
            on_incomplete: self.on_incomplete,
            allow_partial_request: self.allow_partial_request,
        }
    }
}

/// `[serve.tools]`: how the default arm's agent tools answer a shortfall
/// when the call names no `on_incomplete` (R92,
/// `docs/design/r92-on-incomplete.md` §4). `[serve.api_search]`'s two
/// keys, with the opposite default mode. Read at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolsConfig {
    /// The mode when the call names none: `disclose` (the answer with
    /// `complete: false` and `skipped[]`) or `error` (an `incomplete` tool
    /// error naming the skips).
    #[serde(default = "d_disclose")]
    pub on_incomplete: PartialMode,
    /// May a call ask for `disclose` when `on_incomplete = "error"`?
    #[serde(default = "d_true")]
    pub allow_partial_request: bool,
}

fn d_disclose() -> PartialMode {
    PartialMode::Disclose
}

impl Default for ToolsConfig {
    fn default() -> Self {
        ToolsConfig {
            on_incomplete: PartialMode::Disclose,
            allow_partial_request: true,
        }
    }
}

impl ToolsConfig {
    /// The server core's policy.
    pub fn policy(&self) -> lanternfish_server::on_incomplete::OnIncompletePolicy {
        lanternfish_server::on_incomplete::OnIncompletePolicy {
            on_incomplete: self.on_incomplete,
            allow_partial_request: self.allow_partial_request,
        }
    }
}

/// Default of `[serve] index_lag_bound_s` (D37) [T]: above the normal
/// push-to-searchable window (about 2 s on the stand, the indexer's
/// `max_delay` 10 s), below "something is wrong".
pub const DEFAULT_INDEX_LAG_BOUND_S: u64 = 30;

/// Largest `[serve] index_lag_bound_s`: a day. A larger bound would let a
/// stuck index pass as complete for longer than any schedule.
pub const MAX_INDEX_LAG_BOUND_S: u64 = 86_400;

/// How a listener that accepts bearer tokens is protected on the wire
/// (`deploy.md` §3, threat model G1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// Plaintext on a loopback `listen` only.
    #[default]
    Loopback,
    /// The daemon terminates TLS (`[serve.tls]`).
    Tls,
    /// A reverse proxy the operator names terminates TLS; `listen` is
    /// loopback or a private address.
    TlsProxy,
    /// Plaintext inside a container whose port is published to the host's
    /// loopback only (the quick start, design `install.md` §3.2). The
    /// daemon cannot see how its port is published; the operator's
    /// `published_loopback_note` says so. Static tokens, the query listener
    /// and a loopback `http://` UI only.
    PublishedLoopback,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Loopback => "loopback",
            Transport::Tls => "tls",
            Transport::TlsProxy => "tls_proxy",
            Transport::PublishedLoopback => "published_loopback",
        }
    }
}

/// In-process TLS material (`deploy.md` §3.1). Read at start only:
/// replacing a certificate needs a restart.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// PEM certificate chain, leaf first.
    pub cert_file: PathBuf,
    /// PEM private key (PKCS#8, PKCS#1 or SEC1); a secret file (0600).
    pub key_file: PathBuf,
    /// PEM CA certificates: when set, every client must present a
    /// certificate that chains to one of them (mTLS from a proxy).
    #[serde(default)]
    pub client_ca_file: Option<PathBuf>,
}

/// Connection hardening of one listener (`deploy.md` §3.2, threat model
/// G2). Unset keys take the listener's defaults ([`LimitsConfig::resolve`]).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    #[serde(default)]
    pub max_connections: Option<u32>,
    #[serde(default)]
    pub header_read_timeout_s: Option<u64>,
    #[serde(default)]
    pub request_timeout_s: Option<u64>,
    #[serde(default)]
    pub idle_timeout_s: Option<u64>,
    #[serde(default)]
    pub max_request_bytes: Option<u64>,
    #[serde(default)]
    pub max_connection_age_s: Option<u64>,
}

/// The largest `max_request_bytes` accepted.
pub const MAX_REQUEST_BYTES_LIMIT: u64 = 1 << 20;

/// Which listener a [`LimitsConfig`] belongs to (their defaults differ).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerKind {
    Query,
    Ops,
}

impl LimitsConfig {
    /// The effective limits **[T]**: query 1,024 connections, ops 64;
    /// header read 10 s; request 120 s (above the core's batch wall-time
    /// budget, `Budgets::wall_batch`, 100 s post-ACL, so a slow search
    /// normally ends in an honest `complete:false` before this 503); idle
    /// 60 s; bodies 64 KiB; connection age 60 s.
    pub fn resolve(&self, kind: ListenerKind) -> crate::listen::Limits {
        use std::time::Duration;
        crate::listen::Limits {
            max_connections: self.max_connections.unwrap_or(match kind {
                ListenerKind::Query => 1024,
                ListenerKind::Ops => 64,
            }) as usize,
            header_read_timeout: Duration::from_secs(self.header_read_timeout_s.unwrap_or(10)),
            request_timeout: Duration::from_secs(self.request_timeout_s.unwrap_or(120)),
            idle_timeout: Duration::from_secs(self.idle_timeout_s.unwrap_or(60)),
            max_request_bytes: self
                .max_request_bytes
                .unwrap_or(lanternfish_server::http::MAX_BODY_BYTES as u64)
                as usize,
            max_connection_age: Duration::from_secs(self.max_connection_age_s.unwrap_or(60)),
        }
    }

    fn validate(&self, what: &str, kind: ListenerKind) -> Result<()> {
        for (k, v) in [
            ("max_connections", self.max_connections.map(u64::from)),
            ("header_read_timeout_s", self.header_read_timeout_s),
            ("request_timeout_s", self.request_timeout_s),
            ("idle_timeout_s", self.idle_timeout_s),
            ("max_request_bytes", self.max_request_bytes),
            ("max_connection_age_s", self.max_connection_age_s),
        ] {
            ensure!(v != Some(0), "{what}.{k} must be > 0");
        }
        for (k, v) in [
            ("header_read_timeout_s", self.header_read_timeout_s),
            ("request_timeout_s", self.request_timeout_s),
            ("idle_timeout_s", self.idle_timeout_s),
            ("max_connection_age_s", self.max_connection_age_s),
        ] {
            ensure!(
                v.is_none_or(|v| v <= 86_400),
                "{what}.{k} must be at most 86400"
            );
        }
        if let Some(n) = self.max_connections {
            ensure!(n <= 65_536, "{what}.max_connections must be at most 65536");
        }
        if let Some(b) = self.max_request_bytes {
            ensure!(
                b <= MAX_REQUEST_BYTES_LIMIT,
                "{what}.max_request_bytes {b} is over the 1 MiB limit"
            );
        }
        let l = self.resolve(kind);
        ensure!(
            l.header_read_timeout <= l.request_timeout,
            "{what}.header_read_timeout_s must not exceed request_timeout_s"
        );
        Ok(())
    }
}

fn d_session_idle() -> u64 {
    28_800
}
fn d_session_max() -> u64 {
    86_400
}

/// `[serve.ui]`: the browser UI (design `web-ui.md` §5.8). Served on the
/// query listener when `enabled`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The browser-facing origin: `https://host[:port]`, or `http://` on a
    /// loopback host (static mode only). Required when enabled.
    #[serde(default)]
    pub public_url: Option<String>,
    /// Idle session lifetime **[T]**.
    #[serde(default = "d_session_idle")]
    pub session_idle_s: u64,
    /// Absolute session lifetime **[T]**.
    #[serde(default = "d_session_max")]
    pub session_max_s: u64,
    /// OIDC mode: the UI's OAuth client.
    #[serde(default)]
    pub oidc: Option<UiOidcConfig>,
}

/// How the UI's client authenticates at the token endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenEndpointAuth {
    ClientSecretBasic,
    ClientSecretPost,
    None,
}

/// `[serve.ui.oidc]`: the authorization-code flow with PKCE (design
/// `web-ui.md` §5.4).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiOidcConfig {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<SecretRef>,
    /// Default: `client_secret_basic` with a secret, else `none`.
    #[serde(default)]
    pub token_endpoint_auth: Option<TokenEndpointAuth>,
    /// Required and non-empty: the scope that yields the lanternfish
    /// audience.
    pub scopes: Vec<String>,
    #[serde(default)]
    pub authorization_endpoint: Option<String>,
    #[serde(default)]
    pub token_endpoint: Option<String>,
    #[serde(default)]
    pub endpoints_cross_origin: bool,
    #[serde(default)]
    pub pkce_s256_confirmed: bool,
    /// Code exchanges (token requests) running at once **[T]**: callbacks
    /// past it fail at once instead of holding a blocking thread while the
    /// provider is slow. 1 to [`MAX_CONCURRENT_EXCHANGES_LIMIT`].
    #[serde(default = "d_max_concurrent_exchanges")]
    pub max_concurrent_exchanges: usize,
}

fn d_max_concurrent_exchanges() -> usize {
    lanternfish_server::web::DEFAULT_MAX_CONCURRENT_EXCHANGES
}

/// The largest `serve.ui.oidc.max_concurrent_exchanges` accepted: half of
/// tokio's default blocking pool (512 threads), so sign-in callbacks can
/// never take the threads tool calls run on.
pub const MAX_CONCURRENT_EXCHANGES_LIMIT: usize = 256;

impl UiOidcConfig {
    /// The effective client authentication.
    pub fn auth_method(&self) -> TokenEndpointAuth {
        self.token_endpoint_auth
            .unwrap_or(match self.client_secret {
                Some(_) => TokenEndpointAuth::ClientSecretBasic,
                None => TokenEndpointAuth::None,
            })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpsConfig {
    pub listen: SocketAddr,
    /// Required when `listen` is not loopback.
    #[serde(default)]
    pub token: Option<SecretRef>,
    /// Same rules as `serve.transport`; `tls` reuses `[serve.tls]`.
    #[serde(default)]
    pub transport: Transport,
    #[serde(default)]
    pub trusted_proxy_note: Option<String>,
    #[serde(default)]
    pub limits: LimitsConfig,
}

/// Loopback or a private address (RFC 1918, or an IPv6 unique local
/// address): where a `tls_proxy` listener may bind. The unspecified
/// address, IPv4-mapped IPv6, link-local, shared (CGNAT) and public
/// addresses are none of these.
pub fn loopback_or_private(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v) => v.is_loopback() || v.is_private(),
        std::net::IpAddr::V6(v) => {
            v.is_loopback()
                || (v.to_ipv4_mapped().is_none() && (v.segments()[0] & 0xfe00) == 0xfc00)
        }
    }
}

/// The transport rules of one listener that accepts bearer tokens
/// (`deploy.md` §3; `published_loopback`: `install.md` §3.2 rules 3, 4, 7
/// and 8). `pl_note` is `serve.published_loopback_note` (`None` for ops).
fn check_transport(
    what: &str,
    listen: SocketAddr,
    t: Transport,
    note: Option<&str>,
    pl_note: Option<&str>,
    tls: Option<&TlsConfig>,
) -> Result<()> {
    // Rule 8: settings are never ignored (checked first, so the refusal
    // names the note whatever else is wrong).
    ensure!(
        pl_note.is_none() || t == Transport::PublishedLoopback,
        "{what}.published_loopback_note is only read with transport = \"published_loopback\""
    );
    match t {
        Transport::PublishedLoopback => {
            // Rule 7: the ops listener stays on loopback inside the
            // container, where the image's HEALTHCHECK reaches it.
            ensure!(
                what != "ops",
                "{what}.transport = \"published_loopback\" is for the query listener only; keep \
                 {what}.listen on loopback with transport = \"loopback\""
            );
            // Rule 3: loopback, or the unspecified address of a container
            // whose port is published; never a specific other address.
            ensure!(
                listen.ip().is_loopback() || listen.ip().is_unspecified(),
                "{what}.transport = \"published_loopback\" needs a loopback or unspecified \
                 {what}.listen (0.0.0.0 or [::] inside a container), not {listen}"
            );
            // Rule 4.
            ensure!(
                pl_note.is_some_and(|n| !n.trim().is_empty()),
                "{what}.transport = \"published_loopback\" needs \
                 {what}.published_loopback_note: say who publishes this container's port, and \
                 that it is published on the host's loopback only"
            );
        }
        Transport::Loopback => ensure!(
            listen.ip().is_loopback(),
            "{what}.listen {listen} is not loopback: bearer tokens must not cross a network in \
             clear; set {what}.transport = \"tls\" (with [serve.tls]) or \"tls_proxy\""
        ),
        Transport::Tls => ensure!(
            tls.is_some(),
            "{what}.transport = \"tls\" needs a [serve.tls] table (cert_file, key_file)"
        ),
        Transport::TlsProxy => {
            ensure!(
                loopback_or_private(listen.ip()),
                "{what}.transport = \"tls_proxy\" needs a loopback or private {what}.listen \
                 (not {listen}); use transport = \"tls\" on any other address"
            );
            ensure!(
                note.is_some_and(|n| !n.trim().is_empty()),
                "{what}.transport = \"tls_proxy\" needs {what}.trusted_proxy_note: name the \
                 proxy that terminates TLS in front of this listener"
            );
        }
    }
    if t != Transport::TlsProxy {
        ensure!(
            note.is_none(),
            "{what}.trusted_proxy_note is only read with transport = \"tls_proxy\""
        );
    }
    Ok(())
}

/// Read a trust-anchor or certificate file: a regular file owned by the
/// daemon's uid or root that nobody else can write (read is allowed), on a
/// path whose directories pass the same rule as a secret's
/// ([`lanternfish_scm::secfile`], TM-G6 and review finding L3).
pub fn read_public_file(what: &str, p: &Path) -> Result<Vec<u8>> {
    ensure!(p.is_absolute(), "{what} must be an absolute path");
    lanternfish_scm::secfile::read_checked(p, lanternfish_scm::secfile::FileClass::TrustAnchor)
        .with_context(|| what.to_string())
}

/// [`read_public_file`] without keeping the bytes.
pub fn check_public_file(what: &str, p: &Path) -> Result<()> {
    read_public_file(what, p).map(drop)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiverConfig {
    pub listen: SocketAddr,
    pub public_base_url: String,
}

/// How bearer tokens become principals (design §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    Static,
    Oidc,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    pub mode: AuthMode,
    /// `static`: the BLAKE3 token file (mode 0600 or stricter).
    #[serde(default)]
    pub static_tokens: Option<PathBuf>,
    /// `oidc`: the issuer, audience and claim rules (design `deploy.md`
    /// §2.5).
    #[serde(default)]
    pub oidc: Option<OidcConfig>,
    /// `static` only: the enrollment key file (`file:<absolute path>`, 32
    /// random bytes, outside `data_dir`) that turns on enrolled principals
    /// (R124, `docs/design/team-eval.md` §1.4).
    #[serde(default)]
    pub enrollment_key: Option<SecretRef>,
    /// The trial end (`YYYY-MM-DD`, UTC): mandatory with `enrollment_key`,
    /// at most 90 days ahead. Every enrolled token expires by it (§3.1).
    #[serde(default)]
    pub trial_ends: Option<String>,
}

fn d_algorithms() -> Vec<String> {
    vec!["RS256".into(), "ES256".into()]
}
fn d_sub() -> String {
    "sub".into()
}
fn d_leeway() -> u64 {
    60
}
fn d_refresh_max() -> u64 {
    3600
}
fn d_min_refresh() -> u64 {
    60
}
fn d_day() -> u64 {
    86_400
}
fn d_form() -> String {
    "id".into()
}

/// `[auth.oidc]` (design `deploy.md` §2.5). Every bound marked **[T]** in
/// the design is a default here, not a constant.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OidcConfig {
    /// The exact `iss` (https).
    pub issuer: String,
    /// Must be in `aud`: the lanternfish resource, not an OAuth client id.
    pub audience: String,
    /// The public `https://` URL MCP clients use (e.g. `…/mcp`): turns on
    /// the RFC 9728 metadata document and the challenge's
    /// `resource_metadata` (`crate::oidc::resource_metadata`). Absent: off.
    #[serde(default)]
    pub resource: Option<String>,
    /// Explicit key set URL (https); else discovery.
    #[serde(default)]
    pub jwks_uri: Option<String>,
    #[serde(default)]
    pub jwks_cross_origin: bool,
    /// A subset of `RS256`, `ES256`.
    #[serde(default = "d_algorithms")]
    pub algorithms: Vec<String>,
    #[serde(default = "d_sub")]
    pub principal_claim: String,
    /// The operator's statement that `principal_claim`'s values are never
    /// renamed or reused (D39): the claim's name again, which must equal
    /// `principal_claim`. It turns off the run-time refusal of values that
    /// look like logins; it never admits a claim `check-config` refuses.
    #[serde(default)]
    pub principal_claim_is_stable: Option<String>,
    /// Non-empty; prefixes every OIDC principal id (e.g. `oidc:`).
    pub principal_prefix: String,
    /// For logs only.
    #[serde(default)]
    pub display_claim: Option<String>,
    #[serde(default = "d_leeway")]
    pub leeway_s: u64,
    #[serde(default)]
    pub max_token_age_s: Option<u64>,
    #[serde(default)]
    pub require_at_jwt: bool,
    #[serde(default)]
    pub azp_allowlist: Vec<String>,
    #[serde(default)]
    pub require_claims: BTreeMap<String, RequiredClaimConfig>,
    /// PEM CA for the IdP (absolute path); else the default roots.
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    /// Upper clamp of the key set refresh interval **[T]**.
    #[serde(default = "d_refresh_max")]
    pub jwks_refresh_max_s: u64,
    /// Unknown-`kid` refetch rate limit **[T]**.
    #[serde(default = "d_min_refresh")]
    pub jwks_min_refresh_interval_s: u64,
    /// Past this age every token is refused **[T]**.
    #[serde(default = "d_day")]
    pub jwks_max_stale_s: u64,
    /// IdP link lifetime past the token's `exp` **[T]**.
    #[serde(default = "d_day")]
    pub idp_link_ttl_s: u64,
    /// `<host id> = { claim = "...", form = "id" }` (design §2.6).
    #[serde(default)]
    pub link_claims: BTreeMap<String, LinkClaimConfig>,
}

/// A `require_claims` value: `"value"` or `{ contains = "value" }`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum RequiredClaimConfig {
    Equals(String),
    Contains(ContainsClaim),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainsClaim {
    pub contains: String,
}

/// An IdP link claim for one host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkClaimConfig {
    pub claim: String,
    /// `"id"` only: the host's stable account id.
    #[serde(default = "d_form")]
    pub form: String,
}

/// Standard claims a user can edit at many IdPs (OIDC Core §5.1): never a
/// link claim (threat model T5).
pub const USER_EDITABLE_CLAIMS: &[&str] = &[
    "email",
    "email_verified",
    "preferred_username",
    "name",
    "given_name",
    "family_name",
    "middle_name",
    "nickname",
    "profile",
    "picture",
    "website",
    "locale",
    "zoneinfo",
    "phone_number",
    "address",
    "birthdate",
    "gender",
];

/// Claims refused as `auth.oidc.principal_claim` on top of
/// [`USER_EDITABLE_CLAIMS`]: identifiers an IdP lets be renamed or reassigned
/// to another user (Entra `upn` / v1 `unique_name`). The principal id keys
/// every operator link and explicit grant, so it must be immutable and never
/// reused (`sub`, or Entra `oid`).
pub const REASSIGNABLE_PRINCIPAL_CLAIMS: &[&str] = &["upn", "unique_name", "login"];

/// Okta's hosted domains: an issuer there with `principal_claim = "sub"`
/// gets a `check-config` warning (D39; a custom Okta domain is caught only
/// at run time, by the token's shape).
pub const OKTA_DOMAINS: &[&str] = &[".okta.com", ".oktapreview.com", ".okta-emea.com"];

/// The `check-config` warning for `principal_claim_is_stable` (D39).
pub const STABLE_CLAIM_WARNING: &str = "auth.oidc.principal_claim_is_stable is set: lanternfish \
     no longer refuses tokens whose principal claim looks like a login (contains @, equals the \
     token's email, preferred_username, upn, unique_name or login claim). An Okta access token's \
     sub with principal_claim = \"sub\" stays refused: its uid claim is the immutable id. Every [[principal]], [[grant]] and link is keyed by that value, so if your \
     provider ever renames a value or gives it to another person (a username or e-mail address \
     reused after someone leaves), the new holder inherits everything granted to the old one. \
     Keep this only if the provider documents the claim as immutable and never reassigned (an \
     opaque user id or a service account's fixed id), and remove it if you change \
     principal_claim.";

/// D39's `check-config` findings about the principal claim (it cannot see
/// tokens, so these are advisory; the run-time rule refuses).
fn principal_warnings(cfg: &Config, o: &OidcConfig) -> Vec<String> {
    let mut w = Vec::new();
    let overridden = o.principal_claim_is_stable.is_some();
    if overridden {
        w.push(STABLE_CLAIM_WARNING.to_string());
    }
    let host = o
        .issuer
        .strip_prefix("https://")
        .and_then(|r| r.split(['/', ':']).next())
        .unwrap_or("")
        .to_ascii_lowercase();
    if o.principal_claim == "sub" && OKTA_DOMAINS.iter().any(|d| host.ends_with(d)) {
        w.push(
            "auth.oidc.issuer is an Okta domain and principal_claim = \"sub\": an Okta custom \
             authorization server's access token carries the user's login (renamable and \
             reusable) in sub, and lanternfish refuses such tokens, even with \
             principal_claim_is_stable; use principal_claim = \"uid\" and [[principal]] ids \
             oidc:<Okta user id> (operator guide §4.6)"
                .to_string(),
        );
    }
    let logins: Vec<&str> = cfg
        .principals
        .iter()
        .filter_map(|p| p.id.strip_prefix(o.principal_prefix.as_str()))
        .filter(|v| v.contains('@'))
        .collect();
    if !overridden && !logins.is_empty() {
        w.push(format!(
            "{} [[principal]] id(s) look like logins (they contain @, e.g. {:?}): lanternfish \
             refuses tokens whose {} looks like a login, so these principals can never sign in. \
             Rename them to the provider's immutable user id (and their [[grant]] entries); the \
             old store rows go at the next reconcile",
            logins.len(),
            format!("{}{}", o.principal_prefix, logins[0]),
            o.principal_claim
        ));
    }
    w
}

/// The `host[:port]` of an `https://` or `http://` URL, lowercased, for
/// comparing the host of `auth.oidc.resource` with another configured URL.
/// A default port (`:443` for https, `:80` for http) is dropped.
fn url_authority(u: &str) -> Option<String> {
    let (scheme, rest) = u.split_once("://")?;
    let auth = rest.split(['/', '?', '#']).next()?.to_ascii_lowercase();
    let default = match scheme {
        "https" => ":443",
        "http" => ":80",
        _ => return None,
    };
    let auth = auth.strip_suffix(default).unwrap_or(&auth);
    (!auth.is_empty()).then(|| auth.to_string())
}

/// R153 (R142 audit B, L1): a secret named `env:NAME` lives in the
/// process environment, which `docker inspect`, `docker compose config` and
/// orchestrator UIs show to every user who can reach the container runtime.
/// One line per handle, naming the key and never the value.
fn env_secret_warnings(cfg: &Config) -> Vec<String> {
    let mut keys: Vec<(String, &SecretRef)> = Vec::new();
    if let Some(s) = cfg.ops.as_ref().and_then(|o| o.token.as_ref()) {
        keys.push(("ops.token".into(), s));
    }
    if let Some(s) = cfg
        .serve
        .ui
        .as_ref()
        .and_then(|u| u.oidc.as_ref())
        .and_then(|o| o.client_secret.as_ref())
    {
        keys.push(("serve.ui.oidc.client_secret".into(), s));
    }
    for h in &cfg.hosts {
        if let Some(i) = &h.sync_identity {
            keys.push((format!("host {}: sync_identity.secret", h.id), &i.secret));
        }
        if let Some(b) = &h.bbc {
            if let Some(i) = &b.inventory_identity {
                keys.push((
                    format!("host {}: bbc.inventory_identity.secret", h.id),
                    &i.secret,
                ));
            }
            if let Some(i) = &b.hooks_identity {
                keys.push((
                    format!("host {}: bbc.hooks_identity.secret", h.id),
                    &i.secret,
                ));
            }
            for u in &b.user_tokens {
                keys.push((
                    format!("host {}: bbc.user_token {} secret", h.id, u.account),
                    &u.secret,
                ));
            }
        }
        if let Some(g) = &h.github {
            if let Some(i) = &g.hooks_identity {
                keys.push((
                    format!("host {}: github.hooks_identity.secret", h.id),
                    &i.secret,
                ));
            }
            for u in &g.user_tokens {
                keys.push((
                    format!("host {}: github.user_token {} secret", h.id, u.account),
                    &u.secret,
                ));
            }
        }
    }
    keys.into_iter()
        .filter(|(_, s)| matches!(s, SecretRef::Env(_)))
        .map(|(k, _)| {
            format!(
                "{k} uses an env: handle: the value is part of the container's environment, \
                 visible in `docker inspect`, `docker compose config` and orchestrator UIs to \
                 anyone who can reach the container runtime; use file:/run/secrets/<name> \
                 (operator guide §2.3)"
            )
        })
        .collect()
}

/// R153 (R142 audit B, L2): with no `azp_allowlist`, a bearer token is
/// accepted on its audience alone. An audience that other relying parties
/// share (Keycloak puts `account` in every realm access token, Okta's
/// default authorization server `api://default` in every one it mints) or that is
/// the web UI's own client id (ID tokens would pass) lets a token minted for
/// another application be replayed here.
fn shared_audience_warnings(cfg: &Config, o: &OidcConfig) -> Vec<String> {
    if !o.azp_allowlist.is_empty() {
        return Vec::new();
    }
    let ui_client = cfg
        .serve
        .ui
        .as_ref()
        .and_then(|u| u.oidc.as_ref())
        .map(|u| u.client_id.as_str());
    let why = if o.audience.eq_ignore_ascii_case("account") {
        "\"account\" is in every access token of a Keycloak realm"
    } else if o.audience.eq_ignore_ascii_case("api://default") {
        // R142 final B, LOW-1.
        "\"api://default\" is in every access token of Okta's default authorization server"
    } else if ui_client == Some(o.audience.as_str()) {
        "it equals serve.ui.oidc.client_id, so ID tokens are accepted on the bearer path"
    } else {
        return Vec::new();
    };
    vec![format!(
        "auth.oidc.audience ({}) is broad or shared and auth.oidc.azp_allowlist is empty: {why}, \
         so a token issued to another application can be replayed here. Use an audience unique \
         to lanternfish (the MCP URL) or set azp_allowlist (operator guide §4.3)",
        o.audience
    )]
}

/// R74 Track A F9: a Bitbucket Cloud host whose `max_staleness_s` (its
/// own, else `[perms]`) is at or below the revocation bound's fixed floor
/// (`repo_sweep_interval_s` + the 600 s round wait + the 900 s inventory
/// interval, [`crate::bbc::bound_floor_s`]) is over the bound at every
/// pass, whatever the workspace's size. A warning, not a refusal: the
/// daemon stays fail closed (repositories are refused between reads), and
/// a short bound is how a stand watches evidence age out.
pub(crate) fn bbc_floor_warnings(cfg: &Config) -> Vec<String> {
    let interval_s = cfg.perms.repo_sweep_interval_s.max(1);
    let floor_s = crate::bbc::bound_floor_s(interval_s);
    cfg.hosts
        .iter()
        .filter(|h| h.host_kind() == Some(HostKind::Bbc))
        .filter_map(|h| {
            let max_s = cfg.max_staleness_s(&h.id);
            (max_s <= floor_s).then(|| {
                format!(
                    "host {}: max_staleness_s = {max_s} is at or below the Bitbucket Cloud \
                     revocation bound's fixed floor of {floor_s} s (repo_sweep_interval_s \
                     {interval_s} + the {w} s round wait + the {l} s inventory interval): no \
                     workspace size fits, so every pass logs bbc_sweep_pass_over_staleness, \
                     lf_bbc_sweep_over_budget reads 1 and repositories are refused between \
                     reads (fail closed); raise max_staleness_s above {floor_s} s, or shorten \
                     repo_sweep_interval_s (operator guide §2.2.3)",
                    h.id,
                    w = crate::bbc::BOUND_W_S,
                    l = crate::bbc::BOUND_L_S,
                )
            })
        })
        .collect()
}

/// R128 (review M2): every route of the query listener but `/healthz` and
/// the RFC 9728 document refuses a `Host` outside the allowlist, so a
/// `tls` or `tls_proxy` listener with an empty `serve.allowed_hosts` and
/// the UI off (with it on, its public authority is allowed) starts, passes
/// its health check, and answers `403 forbidden_host` to clients that use
/// its name. A warning, not a refusal: a proxy that rewrites `Host` to
/// `127.0.0.1`, or a loopback TLS listener reached as `127.0.0.1`, needs
/// no list. `run` logs it at start too (`allowed_hosts_empty`), so an
/// upgrade that skips `check-config` still leaves a line. It prints the line to add, from `serve.ui.public_url`, else
/// the OIDC resource URL, else an example.
pub(crate) fn allowed_hosts_warning(cfg: &Config) -> Option<String> {
    let mode = match cfg.serve.transport {
        Transport::Tls => "tls",
        Transport::TlsProxy => "tls_proxy",
        _ => return None,
    };
    if !cfg.serve.allowed_hosts.is_empty() || cfg.serve.ui.as_ref().is_some_and(|u| u.enabled) {
        return None;
    }
    let named = cfg
        .serve
        .ui
        .as_ref()
        .and_then(|u| u.public_url.as_deref())
        .and_then(url_authority)
        .or_else(|| {
            cfg.auth
                .oidc
                .as_ref()
                .and_then(|o| o.resource.as_deref())
                .and_then(url_authority)
        });
    let line = format!(
        "allowed_hosts = [\"{}\"]",
        named.as_deref().unwrap_or("search.example.com")
    );
    let add = if named.is_some() {
        format!("add to [serve]: {line}")
    } else {
        format!("add the name clients use to [serve], for example: {line}")
    };
    Some(format!(
        "serve.transport = \"{mode}\" with an empty serve.allowed_hosts and the web UI off: \
         every route but /healthz answers 403 forbidden_host to a Host other than localhost, \
         127.0.0.1 and ::1, so clients that reach this listener by its name get 403 while \
         its health check stays green; {add} (operator guide §4.3)"
    ))
}

/// Findings about `auth.oidc.resource` (D54 item 5). Advisory: the key
/// stays optional and a disagreement is a legitimate deployment in some
/// layouts (a separate MCP host name, an audience that is not a URL).
///
/// The configuration holds two values to compare `resource` with:
/// `audience`, and the host of `serve.ui.public_url` (only when the web UI
/// is enabled; it is the one configured public URL of the query listener).
/// `receiver.public_base_url` belongs to the webhook receiver and is not
/// compared.
fn resource_warnings(cfg: &Config, o: &OidcConfig) -> Vec<String> {
    let mut w = Vec::new();
    let Some(resource) = o.resource.as_deref() else {
        w.push(
            "auth.mode = \"oidc\" without auth.oidc.resource: the RFC 9728 protected resource \
             metadata document is not served and the 401 challenge carries no resource_metadata, \
             so MCP clients cannot discover the authorization server on their own. Set it to the \
             public URL of the MCP endpoint (operator guide §4.3)"
                .to_string(),
        );
        return w;
    };
    if resource != o.audience {
        w.push(format!(
            "auth.oidc.resource ({resource}) differs from auth.oidc.audience ({}): MCP clients \
             request tokens for the resource (RFC 8707), but lanternfish accepts only tokens whose \
             aud contains the audience. Unless the provider maps the resource to this audience, \
             clients that follow the metadata get tokens that are refused",
            o.audience
        ));
    }
    if let Some(ui) = cfg.serve.ui.as_ref().filter(|u| u.enabled)
        && let Some(public) = ui.public_url.as_deref().and_then(url_authority)
        && url_authority(resource).is_some_and(|r| r != public)
    {
        w.push(format!(
            "auth.oidc.resource ({resource}) is on a different host than serve.ui.public_url \
             ({}): fine for a separate MCP host name, but if both reach this listener the \
             metadata document names a URL clients may not be able to use",
            ui.public_url.as_deref().unwrap_or_default()
        ));
    }
    w
}

/// The canonical stable account id of a host kind, as operator links
/// require it. Kinds without a canonical form here accept no IdP link.
pub fn canonical_account_id(kind: HostKind, id: &str) -> bool {
    match kind {
        HostKind::Gitea | HostKind::Forgejo | HostKind::Gerrit => id
            .parse::<i64>()
            .is_ok_and(|n| n > 0 && n.to_string() == id),
        HostKind::Bbc => canonical_bbc_uuid(id),
        HostKind::AdoServices | HostKind::AdoServer => crate::ado::valid_link(id),
        HostKind::GitHub => crate::github::valid_link(id),
        HostKind::GitLab => crate::gitlab::valid_link(id),
        _ => false,
    }
}

fn d_staleness() -> u64 {
    86_400
}
fn d_active() -> u64 {
    604_800
}
fn d_true() -> bool {
    true
}
fn d_sweep() -> u64 {
    900
}
fn d_ttl() -> u64 {
    30
}

/// Permission settings (design §4, D4).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermsConfig {
    /// Past this age of their evidence, units are denied (D4), public
    /// ones included (F1, perm-freshness) **[T]**.
    #[serde(default = "d_staleness")]
    pub max_staleness_s: u64,
    #[serde(default = "d_active")]
    pub active_window_s: u64,
    /// `Anonymous` (public) grants apply to every authenticated principal,
    /// not only to principals linked on that host.
    #[serde(default = "d_true")]
    pub public_visible_to_all: bool,
    #[serde(default = "d_sweep")]
    pub repo_sweep_interval_s: u64,
    #[serde(default = "d_sweep")]
    pub user_sync_interval_s: u64,
    /// Age bound of a cached view, a backstop to the epoch key **[T]**.
    #[serde(default = "d_ttl")]
    pub view_cache_ttl_s: u64,
}

impl Default for PermsConfig {
    fn default() -> Self {
        PermsConfig {
            max_staleness_s: d_staleness(),
            active_window_s: d_active(),
            public_visible_to_all: true,
            repo_sweep_interval_s: d_sweep(),
            user_sync_interval_s: d_sweep(),
            view_cache_ttl_s: d_ttl(),
        }
    }
}

/// Sync-role settings (design §2.3, `SCM§7`) **[T]**.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncConfig {
    /// Scheduler floor between polls of one repo (seconds).
    #[serde(default = "d_min_interval")]
    pub min_interval_s: f64,
    /// Scheduler ceiling between polls of one repo (seconds).
    #[serde(default = "d_max_interval")]
    pub max_interval_s: f64,
    /// Longest sleep of a host's sync loop between ticks (milliseconds).
    #[serde(default = "d_tick_ms")]
    pub tick_ms: u64,
    /// Git lock files older than this are treated as left by a killed
    /// writer and removed (seconds).
    #[serde(default = "d_stale_lock")]
    pub stale_lock_age_s: u64,
    /// git checks every received object before a ref moves
    /// (`transfer.fsckObjects`, TM-G8). A refused fetch keeps the previous
    /// content serving and is disclosed as `sync_error`. Default `true`.
    #[serde(default = "d_true")]
    pub fsck_objects: bool,
    /// R83: how long a complete repo listing confirms each repo's git URL
    /// (Bitbucket Cloud), so a quiet poll skips the location read before
    /// its advertisement. Seconds; at most 3,600. 0: never.
    #[serde(default = "d_location_max_age")]
    pub location_max_age_s: u64,
    /// R83: past this lag behind a listing confirmation, a poll checks the
    /// location anyway, so a repo's confirmed time never trails its last
    /// poll by more. Seconds; at most 14,400.
    #[serde(default = "d_confirm_lag_max")]
    pub confirm_lag_max_s: u64,
}

/// `location_max_age_s` ceiling (R83 §3.1).
pub const LOCATION_MAX_AGE_CEILING_S: u64 = 3600;
/// `confirm_lag_max_s` ceiling (R83 §3.5).
pub const CONFIRM_LAG_MAX_CEILING_S: u64 = 14_400;

fn d_location_max_age() -> u64 {
    crate::confirm::MAX_AGE_DEFAULT.as_secs()
}
fn d_confirm_lag_max() -> u64 {
    3600
}

fn d_min_interval() -> f64 {
    45.0
}
fn d_max_interval() -> f64 {
    8.0 * 3600.0
}
fn d_tick_ms() -> u64 {
    1000
}
fn d_stale_lock() -> u64 {
    120
}

impl Default for SyncConfig {
    fn default() -> Self {
        SyncConfig {
            min_interval_s: d_min_interval(),
            max_interval_s: d_max_interval(),
            tick_ms: d_tick_ms(),
            stale_lock_age_s: d_stale_lock(),
            fsck_objects: true,
            location_max_age_s: d_location_max_age(),
            confirm_lag_max_s: d_confirm_lag_max(),
        }
    }
}

/// Indexer settings (design §3.4).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexConfig {
    #[serde(default)]
    pub debounce_ms: Option<u64>,
    #[serde(default)]
    pub max_delay_s: Option<u64>,
    #[serde(default)]
    pub resync_s: Option<u64>,
    #[serde(default)]
    pub disk_floor_gb: Option<u64>,
    #[serde(default)]
    pub compact: Option<CompactConfig>,
    /// What the daemon does with an index of another format (an upgrade;
    /// `deploy.md` §7.3, TM-G14). Default `rebuild`.
    #[serde(default)]
    pub on_format_mismatch: Option<FormatMismatch>,
    /// Syntactic navigation (`docs/design/nav.md` §7.6, §10). Off by
    /// default (nav O4).
    #[serde(default)]
    pub nav: Option<NavConfig>,
    /// `[index.scrub]`: the serve role's background re-check of every
    /// served document (index-robust D1). Default on.
    #[serde(default)]
    pub scrub: Option<ScrubConfig>,
    /// Per-document checksum checks on the serve role's reads (D40).
    /// Default `first-read`; `off` never hashes and disables the scrub.
    #[serde(default)]
    pub content_verify: Option<ContentVerifyMode>,
    /// Files larger than this many bytes are searchable by path only
    /// (D42; default 2 MiB, at most 16 MiB, `HARD_MAX_CONTENT_BYTES`). Changing it rebuilds the
    /// index once, while the old index keeps serving.
    #[serde(default)]
    pub max_content_bytes: Option<u64>,
    /// Path globs whose files have their content indexed up to the
    /// always-ceiling even when over `max_content_bytes` (D42.3; at most
    /// 256). Never lifts the binary, LFS, symlink or submodule rules.
    #[serde(default)]
    pub always_index_content: Vec<String>,
    /// Path globs whose files are searchable by path only, reason
    /// `excluded_by_config` (D42.3; at most 256). Beats
    /// `always_index_content`. Not an access control.
    #[serde(default)]
    pub never_index_content: Vec<String>,
}

/// `index.content_verify`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContentVerifyMode {
    /// Check each document at its first read after the index files are
    /// opened, and scrub.
    #[default]
    FirstRead,
    /// Never check: a corrupt content byte can give a wrong answer marked
    /// complete.
    Off,
}

impl ContentVerifyMode {
    /// The engine's mode.
    pub fn engine(self) -> lanternfish_index::reader::ContentVerify {
        match self {
            ContentVerifyMode::FirstRead => lanternfish_index::reader::ContentVerify::FirstRead,
            ContentVerifyMode::Off => lanternfish_index::reader::ContentVerify::Off,
        }
    }
}

impl Config {
    /// The content rules of `[index]` (D42; docs/design/content-rules.md
    /// §2): what the index role builds under. The serve role serves each
    /// snapshot under the rules it records, whatever this says.
    pub fn content_rules(&self) -> Result<lanternfish_core::SkipRules> {
        let ix = self.index.as_ref();
        let cap = ix
            .and_then(|i| i.max_content_bytes)
            .unwrap_or(lanternfish_core::DEFAULT_MAX_CONTENT_BYTES);
        let (always, never) = ix.map_or((Vec::new(), Vec::new()), |i| {
            (
                i.always_index_content.clone(),
                i.never_index_content.clone(),
            )
        });
        lanternfish_core::SkipRules::with_max_content_bytes(cap)
            .map_err(|e| anyhow::anyhow!("index.{e}"))?
            .with_globs(always, never)
            .map_err(|e| anyhow::anyhow!("index.{e}"))
    }

    /// `index.content_verify`, defaulted.
    pub fn content_verify(&self) -> ContentVerifyMode {
        self.index
            .as_ref()
            .and_then(|i| i.content_verify)
            .unwrap_or_default()
    }
}

/// `[index.scrub]`. A full pass every `interval_hours` (default 24) at
/// most `max_mib_per_s` MiB hashed per second (default 32); 0 in either
/// disables the scrub. Bounds how long a byte that went bad on disk after
/// its document was first read can still be served: one interval plus
/// one pass, or two passes when a pass outlasts the interval.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScrubConfig {
    #[serde(default)]
    pub interval_hours: Option<f64>,
    #[serde(default)]
    pub max_mib_per_s: Option<u64>,
}

/// `[index.nav]`: nav sidecars and the `lf_nav_*` tools. `enabled` drives
/// both the builder and the toolset. The limits are part of the nav
/// scheme: changing one makes the current generation nav-unavailable
/// until a compaction rebuilds it, which the index role schedules itself
/// (`CompactReason::NavUnavailable`, nav §6.5).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NavConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Parse worker processes (default: half the cores, 1 to 4).
    #[serde(default)]
    pub workers: Option<usize>,
    /// Wall-clock backstop per file parse, milliseconds (default 10000).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// `RLIMIT_AS` of a worker, MiB (default 1024; enforced on Linux).
    #[serde(default)]
    pub worker_memory_mb: Option<u64>,
    /// Larger files are not parsed (default 1 MiB).
    #[serde(default)]
    pub max_file_bytes: Option<u32>,
    /// A file with a longer line is not parsed (default 64 KiB).
    #[serde(default)]
    pub max_line_bytes: Option<u32>,
    /// Deeper nesting is not parsed (default 1024).
    #[serde(default)]
    pub max_nesting: Option<u32>,
}

/// `index.on_format_mismatch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatMismatch {
    /// Move the old index aside, build a fresh one from the store and the
    /// mirrors, and answer `not_ready` until it is published.
    #[default]
    Rebuild,
    /// End the process with the index's "rebuild the index" error.
    Fail,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactConfig {
    #[serde(default)]
    pub overlay_doc_ratio: Option<f64>,
    #[serde(default)]
    pub overlay_byte_ratio: Option<f64>,
    #[serde(default)]
    pub min_interval_s: Option<u64>,
    /// Compact when the last update took longer than this fraction of the
    /// last full build.
    #[serde(default)]
    pub update_cost_ratio: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncIdentity {
    pub cred_kind: String,
    pub secret: SecretRef,
    /// Gerrit: the account name for HTTP Basic.
    #[serde(default)]
    pub username: Option<String>,
    /// Gitea: the token's declared scopes (`all` = full scope, which
    /// user-centric sync needs for `Sudo`).
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Bitbucket Cloud only: the token's expiry as set when it was created
    /// (`YYYY-MM-DD`, read as 00:00 UTC that day, or an RFC 3339 time).
    /// Bitbucket does not report an API or access token's expiry over
    /// REST, so the daemon only knows what is declared here (R78, S1).
    #[serde(default)]
    pub expires_at: Option<String>,
}

impl SyncIdentity {
    /// [`Self::expires_at`] in milliseconds since the epoch. `Err`: not a
    /// date or time. `Ok(None)`: not declared.
    pub fn expires_at_ms(&self) -> Result<Option<UnixMillis>> {
        let Some(s) = self.expires_at.as_deref() else {
            return Ok(None);
        };
        let ms = if s.len() == 10 {
            lanternfish_scm::hosts::gitlab::wire::parse_date(s).map(|d| d * 86_400_000)
        } else {
            lanternfish_scm::hosts::gitea::wire::parse_rfc3339(s)
        };
        ms.map(|m| Some(UnixMillis(m)))
            .with_context(|| format!("expires_at {s:?} is not YYYY-MM-DD or an RFC 3339 time"))
    }
}

/// One code host.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    pub id: String,
    pub kind: String,
    /// The `repo_id` prefix agents see.
    #[serde(default)]
    pub display: Option<String>,
    pub base_url: String,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    #[serde(default)]
    pub sync_identity: Option<SyncIdentity>,
    #[serde(default)]
    pub policy_file: Option<PathBuf>,
    #[serde(default)]
    pub webhooks: bool,
    /// Per-host D4 override.
    #[serde(default)]
    pub max_staleness_s: Option<u64>,
    /// Gitea: public repos may be read without signing in
    /// (`REQUIRE_SIGNIN_VIEW = false` on the instance). Unset, public
    /// repos are treated as sign-in only (fail closed for `Anonymous`).
    /// Also GitHub Enterprise Server (`deployment = "server"`): the
    /// instance is not in private mode.
    #[serde(default)]
    pub anonymous_public: Option<bool>,
    /// Azure DevOps (`ado_services`, `ado_server`) settings.
    #[serde(default)]
    pub ado: Option<crate::ado::AdoHostConfig>,
    /// Plain git only: the configured inventory (plain git has no listing
    /// API).
    #[serde(default, rename = "repo")]
    pub repos: Vec<PlainRepoConfig>,
    /// Bitbucket Cloud only (`kind = "bbc"`): workspaces and the role
    /// identities beyond `sync_identity` (SCM design §21.2).
    #[serde(default)]
    pub bbc: Option<BbcHostConfig>,
    /// GitHub only (`kind = "github"`): deployment, organisations and
    /// delegated tokens (design `scm-github.md` §12.1).
    #[serde(default)]
    pub github: Option<crate::github::GitHubHostConfig>,
    /// GitLab only (`kind = "gitlab"`): limits and deny evidence (GitLab
    /// design GL§12.1). Optional; every key has a default.
    #[serde(default)]
    pub gitlab: Option<crate::gitlab::GitLabHostConfig>,
    /// Plain git only: allow plaintext, unauthenticated `git://` repo URLs
    /// (TM-G11). Default `false`: `check-config` refuses them and every git
    /// command of the host runs with `protocol.git.allow=never`.
    #[serde(default)]
    pub allow_insecure_git_protocol: bool,
    /// Fetch-time object checks downgraded to warnings for matching repos
    /// (TM-G8): a closed list of tree-format ids; checkout and path safety
    /// ids are refused.
    #[serde(default)]
    pub fsck_skip: Vec<FsckSkipConfig>,
}

/// One `[[host]] fsck_skip` entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FsckSkipConfig {
    /// A repo path glob (the repo id without its `<host>/` prefix).
    pub repo: String,
    /// git fsck msg-ids to downgrade.
    pub ids: Vec<String>,
}

impl HostConfig {
    /// The host's fetch-time object-check policy.
    pub fn fsck_policy(&self, sync: &SyncConfig) -> Result<lanternfish_scm::fsck::FsckPolicy> {
        let skip = self
            .fsck_skip
            .iter()
            .map(|e| {
                lanternfish_scm::fsck::FsckSkip::new(&e.repo, &e.ids)
                    .map_err(|m| anyhow::anyhow!("host {}: fsck_skip: {m}", self.id))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(lanternfish_scm::fsck::FsckPolicy {
            enabled: sync.fsck_objects,
            skip,
        })
    }
}

/// `[host.bbc]` (SCM design §21). `base_url` is the REST origin
/// (`https://api.bitbucket.org`); `sync_identity` is the **perms** role: an
/// API token (`cred_kind = "api_token"`) of a dedicated workspace-admin
/// account. Inventory defaults to it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BbcHostConfig {
    /// Workspace slugs to index; never discovered (§21.1).
    pub workspaces: Vec<String>,
    /// The operator's workspace pins, slug → uuid (`{…}`, from
    /// `GET /2.0/workspaces/<slug>`). A pinned slug is never resolved: the
    /// workspace is read by this uuid. Without one, the first resolution
    /// is pinned in the store (R61 follow-up); one that differs from the
    /// stored pin confirms a change.
    #[serde(default)]
    pub workspace_uuids: BTreeMap<String, String>,
    /// The git origin clone URLs are built on (`https://bitbucket.org`).
    #[serde(default)]
    pub git_base: Option<String>,
    /// A separate inventory identity: a workspace access token
    /// (`access_token`, Premium) or another `api_token` (§21.2, §21.7).
    #[serde(default)]
    pub inventory_identity: Option<SyncIdentity>,
    /// The webhook identity (an owner's `api_token`, §21.6).
    #[serde(default)]
    pub hooks_identity: Option<SyncIdentity>,
    /// Scaled REST limit of an access-token inventory identity
    /// (1000..=10000 per hour [BC9]).
    #[serde(default)]
    pub scaled_rest_per_hour: Option<f64>,
    /// The REST limit per hour metered for the perms identity (1..=10000,
    /// default 1000, an inference: R78).
    #[serde(default)]
    pub perms_rest_per_hour: Option<f64>,
    /// Whether a complete user listing that omits a repo is deny evidence
    /// (§21.5; stand question B3). Default on (fail closed).
    #[serde(default = "d_true")]
    pub user_listing_denies: bool,
    /// The adapter's own cap on each user's hourly REST allowance
    /// (default 50, §21.5).
    #[serde(default)]
    pub user_calls_per_hour: Option<u32>,
    /// Rows per REST page (1..=100, default 100 [BCX1]).
    #[serde(default)]
    pub page_len: Option<u32>,
    /// Delegated user tokens (`[[host.bbc.user_token]]`), one per linked
    /// account: the user's own authorization-code OAuth access token.
    #[serde(default, rename = "user_token")]
    pub user_tokens: Vec<BbcUserToken>,
}

/// One delegated user token. The secret is read again on every use, so an
/// external refresher can rotate the file in place.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BbcUserToken {
    /// The Bitbucket account uuid (`{…}`, lowercase) the token belongs to;
    /// it must also be a principal's link on this host.
    pub account: String,
    pub secret: SecretRef,
    /// The token's declared OAuth scopes (`repository` is required).
    #[serde(default = "d_bbc_user_scopes")]
    pub scopes: Vec<String>,
}

fn d_bbc_user_scopes() -> Vec<String> {
    vec!["repository".into()]
}

/// The canonical Bitbucket Cloud uuid form: lowercase, in braces.
pub fn canonical_bbc_uuid(s: &str) -> bool {
    lanternfish_scm::hosts::bbcloud::wire::norm_uuid(s).as_deref() == Some(s)
}

/// Who may read a plain-git repo without a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoVisibilityConfig {
    #[default]
    Private,
    Public,
}

/// One plain-git repo (`[[host.repo]]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlainRepoConfig {
    /// The repo's path under the host's display prefix: agents see
    /// `<display>/<path>`.
    pub path: String,
    /// The remote URL (https or git only); also the repo's stable id.
    pub url: String,
    /// Full `refs/heads/` name; absent lets the remote's `HEAD` decide.
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub visibility: RepoVisibilityConfig,
}

/// A link target: a username (resolved once to the host's stable account
/// id through the sync identity) or the stable id itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum LinkTarget {
    Username(String),
    Id {
        /// The host's stable account id (Gitea user id, Gerrit
        /// `_account_id`).
        id: String,
    },
}

/// What kind of caller a principal is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrincipalKindConfig {
    #[default]
    User,
    Service,
}

/// A configured principal and its operator links (design §5.2).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrincipalConfig {
    pub id: String,
    #[serde(default)]
    pub display: Option<String>,
    #[serde(default)]
    pub kind: PrincipalKindConfig,
    #[serde(default)]
    pub links: BTreeMap<String, LinkTarget>,
}

/// A plain-git explicit grant (design §4.6).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantConfig {
    pub host: String,
    /// The repo's **stable** host repo id (for plain git, its configured
    /// remote URL), never its display name.
    pub repo: String,
    pub principals: Vec<String>,
}

impl HostConfig {
    /// The parsed kind (validated by [`Config::validate`]).
    pub fn host_kind(&self) -> Option<HostKind> {
        HostKind::parse(&self.kind)
    }

    /// The `repo_id` prefix agents see.
    pub fn display_prefix(&self) -> &str {
        self.display.as_deref().unwrap_or(&self.id)
    }

    /// The host's branch policy (`policy_file`, TOML), or the built-in
    /// default (every branch and tag).
    pub fn policy(&self) -> Result<lanternfish_scm::policy::PolicySet> {
        let doc = match &self.policy_file {
            Some(p) => {
                let text = std::fs::read_to_string(p)
                    .with_context(|| format!("host {}: policy_file {}", self.id, p.display()))?;
                parse_toml::<lanternfish_scm::policy::PolicyDoc>(&text)
                    .map_err(|e| anyhow::anyhow!("host {}: policy_file: {e:#}", self.id))?
            }
            None => lanternfish_scm::policy::PolicyDoc::default(),
        };
        // An unknown kind cannot say whether ref caps apply: refused, not
        // skipped (`Config::validate` refuses it first; D78 review).
        let kind = self
            .host_kind()
            .with_context(|| format!("host {}: unknown kind", self.id))?;
        refuse_ref_caps(&self.id, kind, &doc)?;
        lanternfish_scm::policy::PolicySet::compile(&doc)
            .map_err(|e| anyhow::anyhow!("host {}: policy: {e}", self.id))
    }
}

/// D78 (O21, ending A): on a host whose kind can let a reader see some refs
/// of a repo and not others (`!policy::ref_caps_apply(kind)`, today only
/// Gerrit), a policy that sets `refs.max_refs` or `refs.max_tags` is
/// refused, so `check-config` fails and the daemon does not start. The
/// evaluation guard (R47) stays as a backstop a loaded config never reaches.
/// Policies are checked in file order, `max_refs` before `max_tags`, the
/// default last.
pub fn refuse_ref_caps(
    host: &str,
    kind: HostKind,
    doc: &lanternfish_scm::policy::PolicyDoc,
) -> Result<()> {
    if lanternfish_scm::policy::ref_caps_apply(kind) {
        return Ok(());
    }
    let named = doc
        .policy
        .iter()
        .map(|p| (p.name.as_str(), &p.refs))
        .chain(doc.default.as_ref().map(|d| ("default", &d.refs)));
    for (name, refs) in named {
        for (field, set) in [
            ("max_refs", refs.max_refs.is_some()),
            ("max_tags", refs.max_tags.is_some()),
        ] {
            ensure!(
                !set,
                "host {host}: policy {name:?}: refs.{field} is not allowed on a {} host: such a \
                 host can let a reader see some refs of a repo and not others, and a cap counts \
                 every ref, so refs a reader cannot see would decide which of the reader's refs \
                 are indexed (threat model P24). Remove it; to bound the index, narrow \
                 refs.include or refs.exclude, or use refs.active_within",
                kind.as_str()
            );
        }
    }
    Ok(())
}

/// Read a secret file with every check of [`lanternfish_scm::secfile`]:
/// owner (the daemon's uid or root), mode (0600 or stricter; 0640/0440
/// with `[secrets] allow_group_read` and the daemon's gid), the directories
/// of the configured and resolved path, and a swap between check and read
/// (TM-G6). `allow_group_read` is the process-wide setting
/// ([`Config::load`] sets it from `[secrets]`).
pub fn read_secret_file(p: &Path) -> Result<Vec<u8>> {
    lanternfish_scm::secfile::read_checked(
        p,
        lanternfish_scm::secfile::FileClass::Secret {
            allow_group_read: lanternfish_scm::secfile::allow_group_read(),
        },
    )
    .with_context(|| format!("secret file {}", p.display()))
}

/// The static token file (`auth.static_tokens`): read through the checked
/// secret reader (owner, mode, symlinks, swap, size; TM-G6) and parsed by
/// the server's one token-file parser. `run` builds its authenticator
/// with this, and [`Config::check_startup_files`] (`run` and
/// `check-config`) calls it, so the two give the same verdict. Errors
/// never quote the file (R46): a parse error is a category with a line
/// and column, an unusable entry is named by its index.
pub fn load_static_tokens(p: &Path) -> Result<lanternfish_server::principal::StaticTokens> {
    let bytes = read_secret_file(p)?;
    let t = lanternfish_server::principal::StaticTokens::from_json_bytes(&bytes)?;
    // The enrolled principals' prefix is reserved (R124): a file entry
    // under it could collide with an enrolled id. Named by index only.
    if let Some(i) = t
        .principal_ids()
        .position(lanternfish_scm::store::has_enrolled_prefix)
    {
        bail!(
            "token file: entry {i}: principal ids starting with {:?} are reserved for enrolled \
             principals",
            lanternfish_scm::store::ENROLLED_PREFIX
        );
    }
    Ok(t)
}

/// `auth.trial_ends` may be at most this many days ahead (**[T]**, R124).
pub const MAX_TRIAL_DAYS: i64 = 90;

/// Whether `p` is `dir` or below it, lexically and, where both resolve,
/// after resolving symlinks.
fn inside(p: &Path, dir: &Path) -> bool {
    if p.starts_with(dir) {
        return true;
    }
    let pc = p
        .parent()
        .and_then(|d| std::fs::canonicalize(d).ok())
        .zip(p.file_name())
        .map(|(d, n)| d.join(n));
    match (pc, std::fs::canonicalize(dir).ok()) {
        (Some(pc), Some(dc)) => pc.starts_with(dc),
        _ => false,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant's
/// `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A `YYYY-MM-DD` date as unix ms of its first millisecond (UTC).
pub fn date_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = &s[r];
        t.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| t.parse().ok())?
    };
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) || d < 1 {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let dim = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if d > dim[(m - 1) as usize] {
        return None;
    }
    Some(days_from_civil(y, m, d) * 86_400_000)
}

/// The end of a `YYYY-MM-DD` day: the first millisecond after it (UTC).
/// A credential expiring at this instant is valid through that date.
pub fn trial_end_ms(s: &str) -> Option<i64> {
    date_ms(s).map(|t| t + 86_400_000)
}

/// A unix ms instant as `YYYY-MM-DD` (UTC).
pub fn ms_date(ms: i64) -> String {
    let z = ms.div_euclid(86_400_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

thread_local! {
    /// Set by [`Config::validate_without_secrets`] for its validation only.
    static SKIP_SECRETS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`read_secret_file`] without keeping the bytes. Reads nothing while
/// [`Config::validate_without_secrets`] runs.
pub fn check_secret_file(p: &Path) -> Result<()> {
    if SKIP_SECRETS.with(std::cell::Cell::get) {
        return Ok(());
    }
    read_secret_file(p).map(drop)
}

/// Check that a secret handle resolves, without keeping the secret. Reads
/// nothing (no file, no environment variable) while
/// [`Config::validate_without_secrets`] runs.
pub(crate) fn check_secret(what: &str, s: &SecretRef) -> Result<()> {
    if SKIP_SECRETS.with(std::cell::Cell::get) {
        return Ok(());
    }
    if let SecretRef::File(p) = s {
        check_secret_file(p).with_context(|| what.to_string())?;
    }
    let v = s.resolve().with_context(|| what.to_string())?;
    drop(v);
    Ok(())
}

/// R142 final B, NIT-1: the shortest `ops.token` accepted, in bytes after
/// the trailing newline is trimmed. The guide's generator gives 44 and
/// the quick start's 43.
pub const OPS_TOKEN_MIN_BYTES: usize = 32;

/// [`check_secret`] for `ops.token`, which also refuses a token shorter
/// than [`OPS_TOKEN_MIN_BYTES`]. The message gives the length, never the
/// value.
fn check_ops_token(s: &SecretRef) -> Result<()> {
    check_secret("ops.token", s)?;
    if SKIP_SECRETS.with(std::cell::Cell::get) {
        return Ok(());
    }
    let n = s.resolve().context("ops.token")?.expose().len();
    ensure!(
        n >= OPS_TOKEN_MIN_BYTES,
        "ops.token is {n} bytes: at least {OPS_TOKEN_MIN_BYTES} are required. Generate one with \
         `head -c 32 /dev/urandom | base64` (operator guide §2.1)"
    );
    Ok(())
}

pub(crate) fn valid_repo_path(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 512
        && !s.starts_with('/')
        && !s.ends_with('/')
        && !s
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn valid_principal_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The `cred_kind` strings of Bitbucket Cloud identities.
pub const BBC_API_TOKEN: &str = "api_token";
pub const BBC_ACCESS_TOKEN: &str = "access_token";

/// R154 (R142 audit LOW-1, threat model P32): two `kind = "bbc"` hosts
/// that share a workspace (by slug, or by a pinned uuid) are refused. A
/// principal linked to one account on each would read the union of both
/// accounts' grants, and per-host-id link checks cannot see that the two
/// hosts are one. The REST origin is not part of the key (R154 review
/// LOW-3): Bitbucket Cloud's workspaces are global, and one origin has
/// many spellings (a default port, a trailing dot), so comparing origins
/// would let the same workspace through twice.
fn validate_bbc_overlap(hosts: &[HostConfig]) -> Result<()> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for h in hosts {
        let (Some(HostKind::Bbc), Some(b)) = (h.host_kind(), &h.bbc) else {
            continue;
        };
        let mut mine = BTreeSet::new();
        for w in &b.workspaces {
            mine.insert(format!("slug:{}", w.to_ascii_lowercase()));
        }
        for u in b.workspace_uuids.values() {
            if let Some(n) = lanternfish_scm::hosts::bbcloud::wire::norm_uuid(u) {
                mine.insert(format!("uuid:{n}"));
            }
        }
        for w in mine {
            if let Some(other) = seen.insert(w.clone(), &h.id) {
                if other != h.id {
                    bail!(
                        "hosts {other} and {} are both kind = \"bbc\" with the same workspace \
                         ({}), whatever their base_url: one person could be linked to an account \
                         on each and read both accounts' grants; configure each workspace on one \
                         host only",
                        h.id,
                        w.split_once(':').map_or(w.as_str(), |(_, v)| v)
                    );
                }
            }
        }
    }
    Ok(())
}

/// `kind = "bbc"` checks (SCM design §21.2). Credentials are only required
/// when this process runs the sync role.
fn validate_bbc(h: &HostConfig, syncs: bool) -> Result<()> {
    let id = &h.id;
    let b = match (&h.bbc, syncs) {
        (Some(b), _) => b,
        (None, false) => return Ok(()),
        (None, true) => bail!("host {id}: [host.bbc] (workspaces) is required for kind bbc"),
    };
    ensure!(
        !b.workspaces.is_empty(),
        "host {id}: bbc.workspaces must not be empty"
    );
    let mut seen = BTreeSet::new();
    for w in &b.workspaces {
        ensure!(
            lanternfish_scm::hosts::bbcloud::wire::valid_slug(w)
                && seen.insert(w.to_ascii_lowercase()),
            "host {id}: bbc workspace {w:?} is invalid or repeated"
        );
    }
    let mut pinned = BTreeSet::new();
    let mut pinned_uuids = BTreeSet::new();
    for (w, u) in &b.workspace_uuids {
        ensure!(
            seen.contains(&w.to_ascii_lowercase()) && pinned.insert(w.to_ascii_lowercase()),
            "host {id}: bbc.workspace_uuids names {w:?}, which is not a configured workspace \
             (or names it twice)"
        );
        let n = lanternfish_scm::hosts::bbcloud::wire::norm_uuid(u);
        ensure!(
            n.is_some(),
            "host {id}: bbc.workspace_uuids.{w} must be a uuid"
        );
        // Two slugs on one workspace would read it twice under two names
        // (review g3).
        ensure!(
            pinned_uuids.insert(n),
            "host {id}: bbc.workspace_uuids pins two workspaces to one uuid"
        );
    }
    if let Some(g) = &b.git_base {
        ensure!(
            g.starts_with("https://")
                && lanternfish_scm::http::origin_of(g).as_deref() == Some(g.trim_end_matches('/')),
            "host {id}: bbc.git_base must be a bare https origin"
        );
    }
    if let Some(l) = b.perms_rest_per_hour {
        ensure!(
            l.is_finite() && (1.0..=10000.0).contains(&l),
            "host {id}: bbc.perms_rest_per_hour must be 1..=10000"
        );
    }
    if let Some(l) = b.scaled_rest_per_hour {
        ensure!(
            l.is_finite() && (1000.0..=10000.0).contains(&l),
            "host {id}: bbc.scaled_rest_per_hour must be 1000..=10000"
        );
    }
    ensure!(
        b.user_calls_per_hour != Some(0),
        "host {id}: bbc.user_calls_per_hour must be > 0"
    );
    ensure!(
        b.page_len.is_none_or(|n| (1..=100).contains(&n)),
        "host {id}: bbc.page_len must be 1..=100"
    );
    let removed = lanternfish_scm::hosts::bbcloud::APP_PASSWORD_REMOVED;
    let kind_ok = |what: &str, si: &SyncIdentity, allowed: &[&str]| -> Result<()> {
        ensure!(
            si.cred_kind != "app_password",
            "host {id}: {what}: {removed}"
        );
        ensure!(
            allowed.contains(&si.cred_kind.as_str()),
            "host {id}: {what}.cred_kind must be one of {allowed:?}"
        );
        Ok(())
    };
    if !syncs {
        return Ok(());
    }
    let si = h
        .sync_identity
        .as_ref()
        .with_context(|| format!("host {id}: sync_identity (the perms API token) is required"))?;
    kind_ok("sync_identity", si, &[BBC_API_TOKEN])?;
    for (what, i) in [
        ("sync_identity", Some(si)),
        ("bbc.inventory_identity", b.inventory_identity.as_ref()),
        ("bbc.hooks_identity", b.hooks_identity.as_ref()),
    ] {
        if let Some(i) = i {
            i.expires_at_ms()
                .with_context(|| format!("host {id}: {what}"))?;
        }
    }
    if let Some(i) = &b.inventory_identity {
        kind_ok(
            "bbc.inventory_identity",
            i,
            &[BBC_API_TOKEN, BBC_ACCESS_TOKEN],
        )?;
        check_secret(
            &format!("host {id}: bbc.inventory_identity.secret"),
            &i.secret,
        )?;
    }
    if let Some(i) = &b.hooks_identity {
        kind_ok("bbc.hooks_identity", i, &[BBC_API_TOKEN])?;
        check_secret(&format!("host {id}: bbc.hooks_identity.secret"), &i.secret)?;
    }
    let mut accounts = BTreeSet::new();
    for u in &b.user_tokens {
        ensure!(
            canonical_bbc_uuid(&u.account),
            "host {id}: bbc.user_token account {:?} is not a canonical uuid (lowercase, in braces)",
            u.account
        );
        ensure!(
            accounts.insert(u.account.clone()),
            "host {id}: two bbc.user_token entries for {}",
            u.account
        );
        check_secret(
            &format!("host {id}: bbc.user_token {} secret", u.account),
            &u.secret,
        )?;
        ensure!(
            u.scopes.iter().any(|s| s == "repository"),
            "host {id}: bbc.user_token {}: the token needs the `repository` scope",
            u.account
        );
    }
    Ok(())
}

/// `[serve.ui.oidc]` against `[auth.oidc]` (design `web-ui.md` §5.4, §5.8).
fn validate_ui_oidc(o: &UiOidcConfig, a: &OidcConfig) -> Result<()> {
    ensure!(
        !o.client_id.is_empty() && !o.client_id.chars().any(char::is_control),
        "serve.ui.oidc.client_id must not be empty"
    );
    ensure!(
        !o.scopes.is_empty(),
        "serve.ui.oidc.scopes must not be empty: request the scope that yields the lanternfish \
         audience (auth.oidc.audience) in access tokens"
    );
    for sc in &o.scopes {
        ensure!(
            !sc.is_empty() && !sc.chars().any(|c| c.is_whitespace() || c.is_control()),
            "serve.ui.oidc.scopes: {sc:?} is not a single scope"
        );
    }
    ensure!(
        (1..=MAX_CONCURRENT_EXCHANGES_LIMIT).contains(&o.max_concurrent_exchanges),
        "serve.ui.oidc.max_concurrent_exchanges must be 1 to {MAX_CONCURRENT_EXCHANGES_LIMIT}"
    );
    ensure!(
        a.azp_allowlist.is_empty() || a.azp_allowlist.contains(&o.client_id),
        "auth.oidc.azp_allowlist does not contain serve.ui.oidc.client_id: every UI sign-in \
         would be refused"
    );
    match (o.auth_method(), &o.client_secret) {
        (TokenEndpointAuth::None, Some(_)) => {
            bail!("serve.ui.oidc.client_secret is set but token_endpoint_auth is \"none\"")
        }
        (TokenEndpointAuth::None, None) => {}
        (_, None) => bail!("serve.ui.oidc.token_endpoint_auth needs serve.ui.oidc.client_secret"),
        (_, Some(sec)) => check_secret("serve.ui.oidc.client_secret", sec)?,
    }
    let explicit = (&o.authorization_endpoint, &o.token_endpoint);
    match explicit {
        (Some(_), Some(_)) => ensure!(
            o.pkce_s256_confirmed,
            "serve.ui.oidc: explicit endpoints need pkce_s256_confirmed = true (confirm that the \
             provider enforces PKCE S256; the UI relies on it)"
        ),
        (None, None) => ensure!(
            a.jwks_uri.is_none(),
            "auth.oidc.jwks_uri is set, so discovery does not run: set \
             serve.ui.oidc.authorization_endpoint and token_endpoint explicitly"
        ),
        _ => bail!("serve.ui.oidc: set both authorization_endpoint and token_endpoint, or neither"),
    }
    let iss = crate::oidc::jwks::split_url(&a.issuer).context("auth.oidc.issuer")?;
    for (k, v) in [
        ("authorization_endpoint", &o.authorization_endpoint),
        ("token_endpoint", &o.token_endpoint),
    ] {
        if let Some(v) = v {
            let (origin, _) = crate::oidc::jwks::split_url(v)
                .with_context(|| format!("serve.ui.oidc.{k} must be an https:// URL"))?;
            ensure!(
                origin == iss.0 || o.endpoints_cross_origin,
                "serve.ui.oidc.{k} is on another origin than the issuer: set \
                 endpoints_cross_origin = true if the IdP really serves it there"
            );
        }
    }
    Ok(())
}

/// Parse a TOML file the daemon reads (the config, a host's
/// `policy_file`) with errors that quote no value and no source excerpt,
/// only a fixed class, a key path and the line and column (R43).
pub fn parse_toml<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    let doc = toml::de::DeTable::parse(text).map_err(|e| parse_error(text, &e, true))?;
    T::deserialize(toml::de::Deserializer::from(doc)).map_err(|e| parse_error(text, &e, false))
}

/// A config parse error without the source text (R43).
///
/// `syntax`: the error is from the TOML grammar stage
/// ([`toml::de::DeTable::parse`]). Its message is built only from the
/// parser's fixed descriptions and expected-token literals (toml 1.2.1,
/// toml_parser 1.1.5), never from the input, so it is kept.
///
/// Otherwise it is from mapping the document onto [`Config`]. Those
/// messages can quote the value (serde's `invalid type: string "..."`,
/// `unknown variant `...``, and the `TryFrom` errors of secret handles
/// and host ids), so only a fixed class is kept: `unknown field`,
/// `missing field` and `duplicate field` with the key name (a key, never
/// a value), else `invalid type`, `unknown variant` or `invalid value`.
/// The first two and `unknown variant` keep serde's `expected` list of
/// schema names, and `invalid type` its `expected` text, each only when
/// it has the shape serde gives it ([`expected_names`],
/// [`expected_text`]); serde writes the value before it, never after.
/// The key path is recomputed from the error's span over the parsed
/// document, and the position is given as line and column.
fn parse_error(text: &str, e: &toml::de::Error, syntax: bool) -> anyhow::Error {
    let at = match e.span() {
        Some(s) => {
            let (line, col) = line_col(text, s.start);
            format!(" at line {line}, column {col}")
        }
        None => String::new(),
    };
    if syntax {
        return anyhow::anyhow!("TOML syntax error{at}: {}", e.message());
    }
    let m = e.message();
    let named = |prefix: &str| {
        let key = m.strip_prefix(prefix)?.split('`').next()?;
        let mut c = format!("{}`{key}`", prefix.trim_end_matches('`'));
        if let Some(x) = expected_names(m) {
            c.push_str(", expected ");
            c.push_str(x);
        }
        Some(c)
    };
    let class = named("unknown field `")
        .or_else(|| named("missing field `"))
        .or_else(|| named("duplicate field `"))
        .unwrap_or_else(|| {
            if m.starts_with("invalid type: ") {
                match expected_text(m) {
                    Some(x) => format!("invalid type, expected {x}"),
                    None => "invalid type".into(),
                }
            } else if m.starts_with("unknown variant `") {
                match expected_names(m) {
                    Some(x) => format!("unknown variant, expected {x}"),
                    None => "unknown variant".into(),
                }
            } else {
                "invalid value".into()
            }
        });
    let path = e
        .span()
        .and_then(|s| key_path(text, s.start))
        .map(|p| format!(" (key {p})"))
        .unwrap_or_default();
    anyhow::anyhow!("config error{at}{path}: {class}")
}

/// The tail of serde's `..., expected <exp>`: the text after the last
/// `, expected ` (serde puts the offending value before it, never after).
fn expected_tail(m: &str) -> Option<&str> {
    Some(&m[m.rfind(", expected ")? + ", expected ".len()..])
}

/// [`expected_tail`] when it is serde's list of schema names
/// (`` `a` ``, `` `a` or `b` ``, `` one of `a`, `b`, `c` ``), else `None`.
/// The shape check keeps a value out even where serde wrote no list
/// (`there are no variants`) and the value itself held `, expected `.
fn expected_names(m: &str) -> Option<&str> {
    let tail = expected_tail(m)?;
    let list = tail.strip_prefix("one of ").unwrap_or(tail);
    let name = |n: &str| {
        n.len() >= 2
            && n.starts_with('`')
            && n.ends_with('`')
            && n[1..n.len() - 1]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    };
    let ok = match list.split_once(" or ") {
        Some((a, b)) => name(a) && name(b),
        None => list.split(", ").all(name),
    };
    ok.then_some(tail)
}

/// [`expected_tail`] of an `invalid type` (a serde `expecting` text such
/// as `a sequence` or `u64`), kept only when it is plain words.
fn expected_text(m: &str) -> Option<&str> {
    let tail = expected_tail(m)?;
    (!tail.is_empty()
        && tail
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" _-.".contains(&b)))
    .then_some(tail)
}

/// 1-based line and column (in characters) of a byte offset.
fn line_col(text: &str, at: usize) -> (usize, usize) {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let before = &text[..at];
    let line = before.matches('\n').count() + 1;
    let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    (line, col)
}

/// The dotted key path (`host[1].token`) of the deepest key or value
/// whose span holds byte `at`. Keys only, never values. A table opened
/// by a header spans only its header, so every child is searched, not
/// only those of a container whose span holds `at`.
fn key_path(text: &str, at: usize) -> Option<String> {
    fn table(t: &toml::de::DeTable<'_>, at: usize) -> Option<Vec<String>> {
        t.iter().find_map(|(k, v)| {
            if k.span().contains(&at) {
                return Some(vec![k.get_ref().to_string()]);
            }
            let mut rest = value(v, at)?;
            rest.insert(0, k.get_ref().to_string());
            Some(rest)
        })
    }
    fn value(v: &toml::Spanned<toml::de::DeValue<'_>>, at: usize) -> Option<Vec<String>> {
        let inner = match v.get_ref() {
            toml::de::DeValue::Table(t) => table(t, at),
            toml::de::DeValue::Array(a) => a.iter().enumerate().find_map(|(i, e)| {
                let mut rest = value(e, at)?;
                rest.insert(0, format!("[{i}]"));
                Some(rest)
            }),
            _ => None,
        };
        inner.or_else(|| v.span().contains(&at).then(Vec::new))
    }
    let doc = toml::de::DeTable::parse(text).ok()?;
    let parts = table(doc.get_ref(), at)?;
    let mut out = String::new();
    for p in parts {
        if !out.is_empty() && !p.starts_with('[') {
            out.push('.');
        }
        out.push_str(&p);
    }
    Some(out)
}

/// The first line of the config a quick start of 0.1.0 generated for a
/// solo project (with `transport = "published_loopback"`).
pub const EARLIER_QUICKSTART_FIRST_LINE: &str =
    "# Generated by `lanternfish-daemon quickstart init`. Single-user evaluation";

/// Why `run` and `check-config` refuse such a config.
pub const EARLIER_QUICKSTART_CONFIG: &str = "this config was generated by the quick start of an \
     earlier version: run `up` with the quick start script (quickstart.sh) of this image's version";

/// `text` is the config a quick start of 0.1.0 generated for a solo
/// project: that first line, and `published_loopback`. A config written by
/// hand, or whose first line was changed, is not.
fn from_earlier_quickstart(text: &str, c: &Config) -> bool {
    c.serve.transport == Transport::PublishedLoopback
        && text.lines().next().map(str::trim_end) == Some(EARLIER_QUICKSTART_FIRST_LINE)
}

impl Config {
    /// [`Config::load`] for `run` and `check-config`, which also refuse
    /// the config a quick start of 0.1.0 generated for a solo project
    /// (before anything else is checked or started).
    pub fn load_to_serve(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let c = Config::parse(&text).with_context(|| format!("config {}", path.display()))?;
        ensure!(
            !from_earlier_quickstart(&text, &c),
            "{EARLIER_QUICKSTART_CONFIG}"
        );
        lanternfish_scm::secfile::set_allow_group_read(c.secrets.allow_group_read);
        c.validate()?;
        Ok(c)
    }

    /// [`Config::load`] for a command that must read no secret: `estimate`,
    /// and the commands run with the service stopped (`restore`,
    /// `reset-clock-mark`, `unquarantine`), whose secrets may be systemd
    /// credential paths that exist only while the service runs. Parse and
    /// [`Config::validate_without_secrets`].
    pub fn load_without_secrets(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let c = Config::parse(&text).with_context(|| format!("config {}", path.display()))?;
        c.validate_without_secrets()?;
        Ok(c)
    }

    /// [`Config::validate`] that neither checks nor reads a secret file
    /// (its owner, mode or content; the TLS key included) nor reads an
    /// `env:` secret's variable. The secrets need not exist. Skipped with
    /// them: `ops.token`'s length, whether the TLS key matches the leaf,
    /// and building the client verifier from `client_ca_file`, whose
    /// certificates are still read and parsed
    /// ([`crate::tls::check_without_key`]). Every other check runs.
    pub fn validate_without_secrets(&self) -> Result<()> {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                SKIP_SECRETS.with(|s| s.set(false));
            }
        }
        SKIP_SECRETS.with(|s| s.set(true));
        let _reset = Reset;
        self.validate()
    }

    /// Parse a config file and validate it. This is the entry point of
    /// every subcommand, so it also sets the process-wide
    /// `[secrets] allow_group_read` that every later secret read uses
    /// ([`lanternfish_scm::secfile::set_allow_group_read`]); `parse` alone
    /// leaves the strict default.
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let c = Config::parse(&text).with_context(|| format!("config {}", path.display()))?;
        lanternfish_scm::secfile::set_allow_group_read(c.secrets.allow_group_read);
        c.validate()?;
        Ok(c)
    }

    /// The files `run` parses at start beyond what [`Config::validate`]
    /// reads (R46): the static token file and the GitHub App private keys
    /// of a sync process, each through the function `run` uses. Only `run`
    /// and `check-config` call this, right after [`Config::load`], so they
    /// give the same verdict. `healthcheck` and `backup` only read these
    /// files' bytes in `validate` and do not depend on their content;
    /// `restore`, `reset-clock-mark` and `unquarantine` do not read them
    /// ([`Config::load_without_secrets`]). Errors never quote the files.
    ///
    /// Also refused here, so by both: `deps.enabled = true`, which this
    /// version cannot do.
    pub fn check_startup_files(&self) -> Result<()> {
        ensure!(
            !self.deps.enabled || deps_available(),
            "deps.enabled = true is not available in this version; leave it false"
        );
        let euid = lanternfish_scm::secfile::Ids::current().euid;
        if let Some(f) = &self.log.file {
            crate::log::check_file_path(f, euid).context("log.file")?;
        }
        if let Some(f) = &self.log.pid_file {
            crate::log::check_file_path_as(f, euid, crate::log::Kind::Pid)
                .context("log.pid_file")?;
        }
        if let (Some(l), Some(p)) = (&self.log.file, &self.log.pid_file) {
            // Another spelling of the same path, or the same file (R86
            // review L3): `run` would truncate its own log.
            use std::os::unix::fs::MetadataExt;
            let canon = |f: &Path| {
                f.parent()
                    .and_then(|d| std::fs::canonicalize(d).ok())
                    .zip(f.file_name())
                    .map(|(d, n)| d.join(n))
            };
            let same_path = canon(l).is_some() && canon(l) == canon(p);
            let same_file = match (std::fs::symlink_metadata(l), std::fs::symlink_metadata(p)) {
                (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
                _ => false,
            };
            ensure!(
                !same_path && !same_file,
                "log.pid_file names the same file as log.file"
            );
        }
        if let (AuthMode::Static, Some(p)) = (self.auth.mode, &self.auth.static_tokens) {
            load_static_tokens(p).context("auth.static_tokens")?;
        }
        // Set but missing, unreadable, too open or not 32 bytes: refused
        // (R124).
        self.enrollment_key()?;
        // An existing spill directory that is not private makes the server
        // refuse every history spill as busy, forever: say so at start.
        if self.history.enabled && self.roles.contains(&Role::Serve) {
            lanternfish_server::history::check_spill_dir(&self.history_spill_dir()).map_err(
                |_| {
                    anyhow::anyhow!(
                        "history: data_dir/history-spill must be a directory with no group or other permissions (mode 0700), or absent"
                    )
                },
            )?;
        }
        if self.roles.contains(&Role::Sync) {
            for h in &self.hosts {
                crate::github::check_app_key(h)?;
            }
        }
        Ok(())
    }

    /// Parse without validating. Pure: deserialization reads no file and
    /// no environment variable (secret handles, host ids and addresses
    /// are only checked for form here).
    ///
    /// An error never quotes the file (R43): the toml crate's own
    /// rendering prints the offending source line, which can hold a
    /// secret. See [`parse_error`] for what is reported instead.
    pub fn parse(text: &str) -> Result<Config> {
        parse_toml(text)
    }

    /// The host with this id.
    pub fn host(&self, id: &str) -> Option<&HostConfig> {
        self.hosts.iter().find(|h| h.id == id)
    }

    /// `max_staleness` of a host, in seconds.
    pub fn max_staleness_s(&self, host: &str) -> u64 {
        self.host(host)
            .and_then(|h| h.max_staleness_s)
            .unwrap_or(self.perms.max_staleness_s)
    }

    pub fn store_path(&self) -> PathBuf {
        lanternfish_scm::store::default_path(&self.data_dir)
    }
    /// The serve role's private history spill directory.
    pub fn history_spill_dir(&self) -> PathBuf {
        self.data_dir.join("history-spill")
    }
    /// Where the index role keeps the dependency graph.
    pub fn deps_dir(&self) -> PathBuf {
        self.data_dir.join("deps")
    }
    pub fn mirrors_root(&self) -> PathBuf {
        self.data_dir.join("mirrors")
    }
    pub fn index_dir(&self) -> PathBuf {
        self.data_dir.join("index")
    }

    /// The one validator of a principal's link (R124 `team-eval.md`
    /// §1.1 step 2): config links ([`Config::validate`]) and
    /// `principal add --link` both call it. Known host, not plain git, a
    /// non-empty target, and the canonical stable id where the host kind
    /// has one.
    pub fn check_link(&self, principal: &str, host: &str, target: &LinkTarget) -> Result<()> {
        let h = self
            .host(host)
            .with_context(|| format!("principal {}: link to unknown host {host:?}", principal))?;
        ensure!(
            h.host_kind() != Some(HostKind::PlainGit),
            "principal {}: plain-git host {host} has no accounts (use [[grant]])",
            principal
        );
        let (k, v) = match target {
            LinkTarget::Username(u) => ("username", u),
            LinkTarget::Id { id } => ("id", id),
        };
        ensure!(
            !v.is_empty(),
            "principal {}: empty {k} on host {host}",
            principal
        );
        // Gitea/Forgejo and Gerrit account ids are positive
        // integers, compared as strings: "08" or "+8" would link to
        // nothing (a silent empty view), so only the canonical form
        // is accepted.
        if let (
            LinkTarget::Id { id },
            Some(HostKind::Gitea | HostKind::Forgejo | HostKind::Gerrit),
        ) = (target, h.host_kind())
        {
            ensure!(
                id.parse::<i64>()
                    .is_ok_and(|n| n > 0 && n.to_string() == *id),
                "principal {}: id {id:?} on host {host} is not a canonical account id \
                 (a positive integer without sign or leading zeros)",
                principal
            );
        }
        // Azure DevOps links are storage keys (lowercase GUIDs):
        // usernames are not resolved in this build (design §20.7).
        if matches!(
            h.host_kind(),
            Some(HostKind::AdoServices | HostKind::AdoServer)
        ) {
            ensure!(
                matches!(target, LinkTarget::Id { id } if crate::ado::valid_link(id)),
                "principal {}: an Azure DevOps link is {{ id = \"<storage key GUID, lowercase>\" }}",
                principal
            );
        }
        // GitHub accounts are linked by the numeric user id only
        // (§7.8): logins are renamed and reused.
        if h.host_kind() == Some(HostKind::GitHub) {
            crate::github::check_link(principal, host, target)?;
        }
        // Bitbucket Cloud accounts are linked by their uuid only
        // (§21.10): a username is mutable, and a non-canonical uuid
        // would match nothing (a silent empty view).
        if h.host_kind() == Some(HostKind::Bbc) {
            match target {
                LinkTarget::Id { id } => ensure!(
                    canonical_bbc_uuid(id),
                    "principal {}: id {id:?} on host {host} is not a canonical Bitbucket \
                     account uuid (lowercase, in braces)",
                    principal
                ),
                LinkTarget::Username(_) => bail!(
                    "principal {}: link on bbc host {host} by username; link by account \
                     uuid with {{ id = \"{{…}}\" }}",
                    principal
                ),
            }
        }
        if h.host_kind() == Some(HostKind::GitLab) {
            crate::gitlab::check_link(principal, host, target)?;
        }
        Ok(())
    }

    /// `[auth] enrollment_key` and `trial_ends` (R124, `team-eval.md`
    /// §1.4, §1.6, §3.1), and the `eval:` reservation of configured
    /// principals. Settings are never ignored: each is refused where it
    /// would do nothing.
    fn validate_enrollment(&self) -> Result<()> {
        for p in &self.principals {
            ensure!(
                !lanternfish_scm::store::has_enrolled_prefix(&p.id),
                "principal {:?}: ids starting with {:?} are reserved for enrolled principals (lanternfish-daemon principal add)",
                p.id,
                lanternfish_scm::store::ENROLLED_PREFIX
            );
        }
        let Some(k) = &self.auth.enrollment_key else {
            ensure!(
                self.auth.trial_ends.is_none(),
                "auth.trial_ends is set without auth.enrollment_key: it bounds enrolled tokens only"
            );
            return Ok(());
        };
        ensure!(
            self.auth.mode == AuthMode::Static,
            "auth.enrollment_key is set but auth.mode is oidc: enrolled principals are a \
             static-mode evaluation feature (no enrolled token authenticates under OIDC)"
        );
        ensure!(
            self.serve.transport != Transport::PublishedLoopback,
            "auth.enrollment_key is refused with serve.transport = \"published_loopback\": members' tokens need transport = \"tls\" (or \"tls_proxy\", or loopback)"
        );
        let SecretRef::File(path) = k else {
            bail!("auth.enrollment_key must be file:<absolute path> (a key file, not env:)");
        };
        ensure!(
            !inside(path, &self.data_dir),
            "auth.enrollment_key {} is inside data_dir: the key must live apart from the store it \
             protects (backups copy data_dir)",
            path.display()
        );
        let t = self.auth.trial_ends.as_deref().context(
            "auth.trial_ends (YYYY-MM-DD) is required with auth.enrollment_key: enrolled tokens \
             always expire",
        )?;
        let end = trial_end_ms(t).context("auth.trial_ends must be a date YYYY-MM-DD")?;
        let max = lanternfish_scm::model::UnixMillis::now().0 + (MAX_TRIAL_DAYS + 1) * 86_400_000;
        ensure!(
            end <= max,
            "auth.trial_ends {t} is more than {MAX_TRIAL_DAYS} days ahead"
        );
        Ok(())
    }

    /// The enrollment key (`None` without `auth.enrollment_key`), read
    /// through the checked secret reader: owner, mode, symlinks, swap. It
    /// must be exactly 32 bytes. Errors never quote the file.
    pub fn enrollment_key(&self) -> Result<Option<lanternfish_scm::store::EnrollKey>> {
        let Some(SecretRef::File(p)) = &self.auth.enrollment_key else {
            return Ok(None);
        };
        let bytes = read_secret_file(p).context("auth.enrollment_key")?;
        let k = lanternfish_scm::store::EnrollKey::from_bytes(&bytes).with_context(|| {
            format!(
                "auth.enrollment_key {}: must be exactly 32 bytes (it holds {})",
                p.display(),
                bytes.len()
            )
        })?;
        Ok(Some(k))
    }

    /// `auth.trial_ends` as the first millisecond after that day (UTC).
    pub fn trial_ends_ms(&self) -> Option<i64> {
        self.auth.trial_ends.as_deref().and_then(trial_end_ms)
    }

    /// `auth.mode = "oidc"` (design `deploy.md` §2.3–§2.6).
    fn validate_oidc(&self) -> Result<()> {
        let o = self
            .auth
            .oidc
            .as_ref()
            .context("auth.oidc is required in oidc mode")?;
        ensure!(
            self.auth.static_tokens.is_none(),
            "auth.static_tokens is set but auth.mode is oidc (one mode per process)"
        );
        // Off loopback, OIDC needs serve.transport = "tls" or "tls_proxy"
        // like every bearer-token listener (checked in `validate`).
        let iss = crate::oidc::jwks::split_url(&o.issuer).with_context(
            || "auth.oidc.issuer must be an https:// URL without userinfo or fragment",
        )?;
        ensure!(
            !o.audience.is_empty(),
            "auth.oidc.audience must not be empty"
        );
        crate::oidc::resource_metadata(o)?;
        if let Some(u) = &o.jwks_uri {
            let (origin, _) = crate::oidc::jwks::split_url(u)
                .with_context(|| "auth.oidc.jwks_uri must be an https:// URL")?;
            ensure!(
                origin == iss.0 || o.jwks_cross_origin,
                "auth.oidc.jwks_uri is on another origin than the issuer: set jwks_cross_origin = true \
                 if the IdP really publishes its keys there"
            );
        }
        ensure!(
            !o.algorithms.is_empty(),
            "auth.oidc.algorithms must not be empty"
        );
        let mut algs = BTreeSet::new();
        for a in &o.algorithms {
            ensure!(
                crate::oidc::jws::Alg::parse(a).is_some(),
                "auth.oidc.algorithms: {a:?} is not allowed (RS256 and ES256 only)"
            );
            ensure!(algs.insert(a), "auth.oidc.algorithms: {a} twice");
        }
        ensure!(
            !o.principal_claim.is_empty(),
            "auth.oidc.principal_claim must not be empty"
        );
        ensure!(
            !USER_EDITABLE_CLAIMS.contains(&o.principal_claim.as_str())
                && !REASSIGNABLE_PRINCIPAL_CLAIMS.contains(&o.principal_claim.as_str()),
            "auth.oidc.principal_claim {:?} is user-editable or reassignable at many IdPs; the \
             principal id keys every link and grant, so use an immutable subject (\"sub\", or \
             Entra \"oid\", or Okta \"uid\")",
            o.principal_claim
        );
        if let Some(st) = &o.principal_claim_is_stable {
            ensure!(
                *st == o.principal_claim,
                "auth.oidc.principal_claim_is_stable is {st:?} but principal_claim is {:?}: it \
                 must name the claim it vouches for (set it again after changing principal_claim)",
                o.principal_claim
            );
        }
        ensure!(
            valid_principal_id(&o.principal_prefix),
            "auth.oidc.principal_prefix must be non-empty, without whitespace (e.g. \"oidc:\")"
        );
        // `eval:` is reserved in both directions (R124 review L3): with
        // prefix "e", subject "val:jane" would become "eval:jane".
        let ev = lanternfish_scm::store::ENROLLED_PREFIX;
        ensure!(
            !ev.starts_with(o.principal_prefix.as_str()) && !o.principal_prefix.starts_with(ev),
            "auth.oidc.principal_prefix {:?} overlaps the reserved enrolled prefix {ev:?}: neither \
             may be a prefix of the other",
            o.principal_prefix
        );
        for p in &self.principals {
            ensure!(
                p.id.starts_with(&o.principal_prefix),
                "principal {:?} does not start with auth.oidc.principal_prefix {:?}: in oidc mode \
                 every configured principal is an IdP principal",
                p.id,
                o.principal_prefix
            );
        }
        ensure!(o.leeway_s <= 300, "auth.oidc.leeway_s must be <= 300");
        ensure!(
            o.max_token_age_s != Some(0),
            "auth.oidc.max_token_age_s must be > 0"
        );
        ensure!(
            o.jwks_refresh_max_s >= 300,
            "auth.oidc.jwks_refresh_max_s must be >= 300"
        );
        ensure!(
            o.jwks_min_refresh_interval_s >= 1,
            "auth.oidc.jwks_min_refresh_interval_s must be >= 1"
        );
        ensure!(
            o.jwks_max_stale_s >= o.jwks_refresh_max_s,
            "auth.oidc.jwks_max_stale_s must be >= jwks_refresh_max_s"
        );
        ensure!(o.idp_link_ttl_s > 0, "auth.oidc.idp_link_ttl_s must be > 0");
        if let Some(ca) = &o.ca_file {
            check_public_file("auth.oidc.ca_file", ca)?;
        }
        for k in o.require_claims.keys() {
            ensure!(!k.is_empty(), "auth.oidc.require_claims: empty claim name");
        }
        for (host, lc) in &o.link_claims {
            let h = self
                .host(host)
                .with_context(|| format!("auth.oidc.link_claims: unknown host {host:?}"))?;
            let kind = h.host_kind().context("host kind")?;
            ensure!(
                lc.form == "id",
                "auth.oidc.link_claims.{host}: form {:?} is not available (\"id\" only: the host's \
                 stable account id)",
                lc.form
            );
            ensure!(
                !lc.claim.is_empty(),
                "auth.oidc.link_claims.{host}: empty claim"
            );
            ensure!(
                !USER_EDITABLE_CLAIMS.contains(&lc.claim.as_str()),
                "auth.oidc.link_claims.{host}: claim {:?} is user-editable at many IdPs; map an \
                 attribute only the IdP administrator controls",
                lc.claim
            );
            ensure!(
                matches!(
                    kind,
                    HostKind::Gitea
                        | HostKind::Forgejo
                        | HostKind::Gerrit
                        | HostKind::Bbc
                        | HostKind::AdoServices
                        | HostKind::AdoServer
                        | HostKind::GitHub
                        | HostKind::GitLab
                ),
                "auth.oidc.link_claims.{host}: kind {kind:?} has no linkable accounts"
            );
        }
        Ok(())
    }

    /// Advisory findings that do not fail `check-config`.
    pub fn warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        if let Some(o) = &self.auth.oidc
            && o.azp_allowlist.contains(&o.audience)
        {
            w.push(
                "auth.oidc.audience equals an azp_allowlist entry: that usually means ID tokens \
                 (audience = client id) are accepted; use an API audience for access tokens"
                    .to_string(),
            );
        }
        w.extend(env_secret_warnings(self));
        if let Some(o) = &self.auth.oidc {
            w.extend(shared_audience_warnings(self, o));
            w.extend(principal_warnings(self, o));
            w.extend(resource_warnings(self, o));
        }
        w.extend(crate::github::warnings(self));
        w.extend(bbc_floor_warnings(self));
        w.extend(allowed_hosts_warning(self));
        if self.serve.transport == Transport::PublishedLoopback {
            w.push(format!(
                "serve.transport = \"published_loopback\": plaintext bearer tokens on {}: safe only \
                 when this container's port is published to the host's loopback, see operator \
                 guide §1.0 (single-user evaluation mode, not a deployment)",
                self.serve.listen
            ));
        }
        if !self.serve.in_flight.enabled {
            w.push(
                "serve.in_flight.enabled = false: no per-principal cap on running calls; one \
                 principal can then occupy every search thread"
                    .to_string(),
            );
        }
        let r = &self.serve.rank;
        if r.default_order == lanternfish_server::rank::Order::Rank {
            w.push(
                "serve.rank.default_order = \"rank\": requests that name no order are ranked; \
                 ranked order has not passed the gates that make it a default (D50, \
                 docs/design/ranking.md §7), and broad queries end on the budget more often"
                    .to_string(),
            );
        }
        if r.profile == lanternfish_server::rank::ProfileSetting::Open {
            // Every daemon deployment runs synced permissions, so the
            // opt-in always reaches callers from whom something may be
            // hidden (ranking design §5.5, §6.3).
            w.push(format!(
                "serve.rank.profile = \"open\": ranked answers of callers who cannot see every \
                 repository may be ordered by code they cannot see (order, which results fill the \
                 top k, whether the budget is reached, timing); see the operator guide, ranked \
                 order (note: {})",
                r.open_note.as_deref().unwrap_or("")
            ));
        }
        if r.eval_variants {
            w.push(
                "serve.rank.eval_variants = true: search_code accepts rank_eval on the default \
                 arm, an evaluation facility (BM25 alone, one term zeroed, a forced profile); \
                 turn it off after the evaluation run (operator guide, ranked order)"
                    .to_string(),
            );
        }
        let a = &self.serve.api_search;
        if a.on_incomplete == PartialMode::Disclose && !a.allow_partial_request {
            w.push(
                "serve.api_search.allow_partial_request = false has no effect with on_incomplete = \
                 \"disclose\": there is no stricter default for a request to relax"
                    .to_string(),
            );
        }
        let t = &self.serve.tools;
        if t.on_incomplete == PartialMode::Disclose && !t.allow_partial_request {
            w.push(
                "serve.tools.allow_partial_request = false has no effect with on_incomplete = \
                 \"disclose\": there is no stricter default for a call to relax"
                    .to_string(),
            );
        }
        if t != &ToolsConfig::default()
            && let Ok(arm) = self.serve.arm.parse::<lanternfish_server::toolset::Arm>()
            && !arm.offers_on_incomplete()
        {
            w.push(format!(
                "serve.tools has no effect with serve.arm = \"{arm}\": on_incomplete is offered \
                 on the default arm only (the evaluation arms answer as they were measured)"
            ));
        }
        if self.ui_oidc().is_some()
            && self
                .auth
                .oidc
                .as_ref()
                .is_some_and(|o| o.principal_claim == "sub")
        {
            w.push(
                "serve.ui.oidc is set and auth.oidc.principal_claim = \"sub\": the UI is its own \
                 OAuth client, and at IdPs with pairwise subjects (Entra) one person is then one \
                 principal in the UI and another through an agent; on Entra use principal_claim = \
                 \"oid\" and request the profile scope"
                    .to_string(),
            );
        }
        w
    }

    /// `[serve.ui.oidc]` when the UI is enabled.
    pub fn ui_oidc(&self) -> Option<&UiOidcConfig> {
        self.serve
            .ui
            .as_ref()
            .filter(|u| u.enabled)
            .and_then(|u| u.oidc.as_ref())
    }

    /// `[serve.ui]` (design `web-ui.md` §5.8).
    fn validate_ui(&self) -> Result<()> {
        let Some(u) = self.serve.ui.as_ref().filter(|u| u.enabled) else {
            return Ok(());
        };
        let url = u
            .public_url
            .as_deref()
            .context("serve.ui.public_url is required when serve.ui.enabled = true")?;
        let public = lanternfish_server::web::url::PublicUrl::parse(url)
            .map_err(|e| anyhow::anyhow!("serve.ui.public_url: {e}"))?;
        // install.md §3.2 rule 5: `PublicUrl` already keeps http:// to a
        // loopback host; an https:// URL is a name other machines use.
        ensure!(
            self.serve.transport != Transport::PublishedLoopback || !public.secure(),
            "serve.ui.public_url must be http:// on a loopback host with serve.transport = \
             \"published_loopback\" (an https:// URL is a deployment: use transport = \"tls\")"
        );
        ensure!(
            u.session_idle_s > 0 && u.session_idle_s <= u.session_max_s,
            "serve.ui.session_idle_s must be > 0 and <= session_max_s"
        );
        match self.auth.mode {
            AuthMode::Static => ensure!(
                u.oidc.is_none(),
                "serve.ui.oidc is set but auth.mode is static (the UI signs in with static tokens)"
            ),
            AuthMode::Oidc => {
                ensure!(
                    public.secure(),
                    "serve.ui.public_url must be https:// in oidc mode (the session cookie carries \
                     an access token's session)"
                );
                let o = u
                    .oidc
                    .as_ref()
                    .context("serve.ui.oidc is required when the UI runs in oidc mode")?;
                let a = self.auth.oidc.as_ref().context("auth.oidc")?;
                validate_ui_oidc(o, a)?;
            }
        }
        Ok(())
    }

    /// The checks of `serve.arm` and `[serve.rank]` that do not need the
    /// arm to parse: shared by [`Config::validate`] and the OpenAPI
    /// printer (which also refuses an unknown arm, through
    /// `run::build_toolset`). Pure: reads nothing but `self`.
    pub fn validate_surface(&self) -> Result<()> {
        let s = &self.serve;
        s.rank
            .core()
            .validate()
            .map_err(|e| anyhow::anyhow!("serve.{e}"))?;
        // `run` refuses it too (`build_toolset`); here so `check-config`
        // shows it. An unknown arm is refused by `run` as before.
        let h = &self.history;
        ensure!(
            h.cursor_max_age_idle_s > 0 && h.cursor_max_age_abs_s > 0,
            "history cursor ages must be positive"
        );
        ensure!(
            h.cursor_max_age_abs_s >= h.cursor_max_age_idle_s,
            "history.cursor_max_age_abs_s must be at least history.cursor_max_age_idle_s"
        );
        // Zero would refuse every paging history call as busy, forever.
        ensure!(
            h.spill_max_bytes > 0,
            "history.spill_max_bytes must be positive"
        );
        ensure!(
            h.spill_max_chains > 0,
            "history.spill_max_chains must be positive"
        );
        ensure!(
            !h.content_search,
            "history.content_search = true is not built yet (history slice S5); leave it false"
        );
        ensure!(
            (1..=10_000).contains(&h.blame_max_lines),
            "history.blame_max_lines must be 1..=10000"
        );
        let d = &self.deps;
        ensure!(
            d.build_memory_mb >= 512,
            "deps.build_memory_mb must be at least 512"
        );
        ensure!(
            d.release_files >= 1,
            "deps.release_files must be at least 1"
        );
        d.name_rule()?;
        if let Ok(arm) = s.arm.parse::<lanternfish_server::toolset::Arm>() {
            ensure!(
                !(d.enabled && arm != lanternfish_server::toolset::Arm::Default),
                "serve.arm = \"{arm}\" is {}; [deps] enabled is served on the default arm only",
                arm.kind()
            );
            ensure!(
                !(h.enabled && arm != lanternfish_server::toolset::Arm::Default),
                "serve.arm = \"{arm}\" is {}; [history] enabled is served on the default arm only",
                arm.kind()
            );
            ensure!(
                !(arm.is_ranked() && !s.rank.enabled),
                "serve.arm = \"{arm}\" answers in ranked order; it is refused with ranked order \
                 disabled ([serve.rank] enabled = false)"
            );
            ensure!(
                !(s.rank.eval_variants && !arm.offers_order()),
                "serve.arm = \"{arm}\" is {}; serve.rank.eval_variants is served on the \
                 default arm only",
                arm.kind()
            );
        }
        Ok(())
    }

    /// Everything `check-config` checks (design §6.1).
    pub fn validate(&self) -> Result<()> {
        ensure!(self.data_dir.is_absolute(), "data_dir must be absolute");
        if let Some(f) = &self.log.file {
            ensure!(f.is_absolute(), "log.file must be an absolute path");
        }
        if let Some(f) = &self.log.pid_file {
            ensure!(f.is_absolute(), "log.pid_file must be an absolute path");
            ensure!(
                self.log.file.as_ref() != Some(f),
                "log.pid_file must not be log.file"
            );
        }
        self.content_rules()?;
        if let Some(scip) = &self.scip {
            let nav = self.index.as_ref().and_then(|i| i.nav.as_ref());
            scip.validate(nav.is_some_and(|n| n.enabled))?;
        }
        if let Some(q) = &self.quickstart {
            ensure!(
                q.skipped >= 1,
                "quickstart.skipped must be at least 1 (leave [quickstart] out when nothing was skipped)"
            );
            ensure!(
                self.principals.iter().any(|p| p.id == q.principal),
                "quickstart.principal must be a configured [[principal]]"
            );
        }
        ensure!(!self.roles.is_empty(), "roles must not be empty");
        let roles: BTreeSet<Role> = self.roles.iter().copied().collect();
        ensure!(roles.len() == self.roles.len(), "roles must be unique");

        // Listeners: transport (G1) and limits (G2) first.
        let s = &self.serve;
        check_transport(
            "serve",
            s.listen,
            s.transport,
            s.trusted_proxy_note.as_deref(),
            s.published_loopback_note.as_deref(),
            s.tls.as_ref(),
        )?;
        s.limits.validate("serve.limits", ListenerKind::Query)?;
        s.in_flight.validate()?;
        self.validate_surface()?;
        for h in &s.allowed_hosts {
            ensure!(
                !h.is_empty()
                    && h.len() <= 255
                    && !h
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control() || c == '/'),
                "serve.allowed_hosts: {h:?} is not a host name or host:port"
            );
        }
        let mut addrs = vec![("serve.listen", self.serve.listen)];
        if let Some(o) = &self.ops {
            addrs.push(("ops.listen", o.listen));
            match &o.token {
                Some(t) => check_ops_token(t)?,
                None => ensure!(
                    o.listen.ip().is_loopback(),
                    "ops.listen {} is not loopback: ops.token is required",
                    o.listen
                ),
            }
            check_transport(
                "ops",
                o.listen,
                o.transport,
                o.trusted_proxy_note.as_deref(),
                None,
                s.tls.as_ref(),
            )?;
            o.limits.validate("ops.limits", ListenerKind::Ops)?;
        }
        let tls_used = s.transport == Transport::Tls
            || self
                .ops
                .as_ref()
                .is_some_and(|o| o.transport == Transport::Tls);
        match (&s.tls, tls_used) {
            // The key is a secret: under systemd it is a credential path
            // that exists only while the service runs.
            (Some(t), true) if SKIP_SECRETS.with(std::cell::Cell::get) => {
                crate::tls::check_without_key(t).context("serve.tls")?;
            }
            (Some(t), true) => {
                crate::tls::server_config(t).context("serve.tls")?;
            }
            (Some(_), false) => bail!(
                "[serve.tls] is set but no listener has transport = \"tls\" (TLS settings are \
                 never ignored)"
            ),
            (None, _) => {}
        }
        if let Some(r) = &self.receiver {
            addrs.push(("receiver.listen", r.listen));
            ensure!(
                r.public_base_url.starts_with("https://")
                    || r.public_base_url.starts_with("http://"),
                "receiver.public_base_url must be an http(s) URL"
            );
        }
        for (i, (a, x)) in addrs.iter().enumerate() {
            for (b, y) in &addrs[i + 1..] {
                ensure!(
                    x != y || x.port() == 0,
                    "{a} and {b} are the same address {x}"
                );
            }
        }
        if self.serve.watch_current_s == Some(0) {
            bail!("serve.watch_current_s needs at least 1 second");
        }
        if let Some(b) = self.serve.index_lag_bound_s {
            ensure!(
                b <= MAX_INDEX_LAG_BOUND_S,
                "serve.index_lag_bound_s is {b}; at most {MAX_INDEX_LAG_BOUND_S} seconds (a day)"
            );
        }

        // The quick start's transport (install.md §3.2 rules 1, 2, 6).
        if s.transport == Transport::PublishedLoopback {
            // install.md §3.2 rule 1: a deployment with an IdP is a team
            // deployment, which uses tls or tls_proxy.
            ensure!(
                self.auth.mode == AuthMode::Static,
                "serve.transport = \"published_loopback\" is for the single-user static-token \
                 quick start; with auth.mode = \"oidc\" use transport = \"tls\" or \"tls_proxy\""
            );
            // Rule 2: the existing opt-in is the acknowledgment, even on a
            // loopback listen.
            ensure!(
                s.allow_dev_tokens_on_network,
                "serve.transport = \"published_loopback\" needs \
                 serve.allow_dev_tokens_on_network = true (plaintext static tokens)"
            );
            // Rule 6: /mcp accepts the loopback names and the UI's
            // authority only.
            ensure!(
                s.allowed_hosts.is_empty(),
                "serve.allowed_hosts must be empty with serve.transport = \"published_loopback\" \
                 (a name other machines use is a deployment: use transport = \"tls\")"
            );
        }

        // Auth.
        match self.auth.mode {
            AuthMode::Static => {
                let p = self
                    .auth
                    .static_tokens
                    .as_ref()
                    .context("auth.static_tokens is required in static mode")?;
                // Read only: `run` and `check-config` also parse it
                // ([`Config::check_startup_files`]); the other commands
                // must not depend on it (R46).
                check_secret_file(p).context("auth.static_tokens")?;
                ensure!(
                    self.serve.listen.ip().is_loopback() || self.serve.allow_dev_tokens_on_network,
                    "refusing static tokens on non-loopback {}: set serve.allow_dev_tokens_on_network",
                    self.serve.listen
                );
                ensure!(
                    self.auth.oidc.is_none(),
                    "auth.oidc is set but auth.mode is static"
                );
            }
            AuthMode::Oidc => self.validate_oidc()?,
        }
        self.validate_enrollment()?;
        self.validate_ui()?;

        // Perms.
        ensure!(
            self.perms.max_staleness_s > 0,
            "perms.max_staleness_s must be > 0"
        );

        // Hosts.
        validate_bbc_overlap(&self.hosts)?;
        let mut ids = BTreeSet::new();
        for h in &self.hosts {
            HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("host id {:?}: {e}", h.id))?;
            ensure!(ids.insert(h.id.clone()), "duplicate host id {:?}", h.id);
            let kind = h
                .host_kind()
                .with_context(|| format!("host {}: unknown kind {:?}", h.id, h.kind))?;
            if kind != HostKind::PlainGit {
                ensure!(
                    h.base_url.starts_with("https://"),
                    "host {}: base_url must be https://",
                    h.id
                );
            }
            ensure!(
                h.max_staleness_s != Some(0),
                "host {}: max_staleness_s must be > 0",
                h.id
            );
            for (what, f) in [("ca_file", &h.ca_file), ("policy_file", &h.policy_file)] {
                if let Some(f) = f {
                    ensure!(
                        f.is_file(),
                        "host {}: {what} {} is not a file",
                        h.id,
                        f.display()
                    );
                }
            }
            if let Some(si) = &h.sync_identity {
                check_secret(&format!("host {}: sync_identity.secret", h.id), &si.secret)?;
                // Only the Bitbucket Cloud path reads it (R78); elsewhere it
                // would be silently ignored.
                ensure!(
                    si.expires_at.is_none() || kind == HostKind::Bbc,
                    "host {}: sync_identity.expires_at is only read for kind = \"bbc\"",
                    h.id
                );
            }
            if let Some(ca) = &h.ca_file {
                ensure!(
                    ca.is_absolute() && ca.to_str().is_some(),
                    "host {}: ca_file must be an absolute UTF-8 path",
                    h.id
                );
                check_public_file(&format!("host {}: ca_file", h.id), ca)?;
            }
            // TM-G11: git:// is plaintext and unauthenticated. Only a
            // plain-git host may opt in, and then only explicitly.
            ensure!(
                !h.allow_insecure_git_protocol || kind == HostKind::PlainGit,
                "host {}: allow_insecure_git_protocol is for plain_git hosts",
                h.id
            );
            ensure!(
                h.allow_insecure_git_protocol || !h.base_url.starts_with("git://"),
                "host {}: base_url {} is git:// (plaintext, unauthenticated): use https, or set \
                 allow_insecure_git_protocol = true on this host",
                h.id,
                h.base_url
            );
            // The sync role talks to the host; a serve-only process reads
            // the store and needs no credentials.
            let syncs = self.roles.contains(&Role::Sync);
            ensure!(
                h.bbc.is_none() || kind == HostKind::Bbc,
                "host {}: [host.bbc] is for kind \"bbc\" only",
                h.id
            );
            if kind == HostKind::Bbc {
                validate_bbc(h, syncs)?;
            }
            ensure!(
                h.github.is_none() || kind == HostKind::GitHub,
                "host {}: [host.github] is for kind \"github\" only",
                h.id
            );
            ensure!(
                h.gitlab.is_none() || kind == HostKind::GitLab,
                "host {}: [host.gitlab] is for kind \"gitlab\" only",
                h.id
            );
            match kind {
                HostKind::Bbc => {}
                HostKind::Gitea | HostKind::Forgejo | HostKind::Gerrit if !syncs => {}
                HostKind::Gitea | HostKind::Forgejo | HostKind::Gerrit => {
                    let si = h.sync_identity.as_ref().with_context(|| {
                        format!("host {}: sync_identity is required for {:?}", h.id, kind)
                    })?;
                    if kind == HostKind::Gerrit {
                        ensure!(
                            si.username.as_deref().is_some_and(|u| !u.is_empty()),
                            "host {}: sync_identity.username is required for gerrit",
                            h.id
                        );
                    }
                }
                HostKind::AdoServices | HostKind::AdoServer => {
                    crate::ado::validate(self, h, syncs)?;
                }
                HostKind::GitHub => crate::github::validate(self, h, syncs)?,
                HostKind::GitLab => crate::gitlab::validate(h, syncs)?,
                HostKind::PlainGit => {}
                _ if !syncs => {}
                _ => bail!(
                    "host {}: kind {:?} is not available in this build (plain_git, gitea, forgejo, gerrit, ado_services, ado_server, bbc, github, gitlab)",
                    h.id,
                    h.kind
                ),
            }
            ensure!(
                h.ado.is_none() || matches!(kind, HostKind::AdoServices | HostKind::AdoServer),
                "host {}: [host.ado] is for ado_services and ado_server hosts",
                h.id
            );
            // GitHub: accepted on `deployment = "server"` only, which
            // `github::validate` checks (R8).
            ensure!(
                h.anonymous_public.is_none()
                    || matches!(kind, HostKind::Gitea | HostKind::Forgejo | HostKind::GitHub),
                "host {}: anonymous_public is for gitea, forgejo and github (deployment = \"server\") hosts",
                h.id
            );
            h.policy()?;
            h.fsck_policy(&self.sync)?;
            if kind == HostKind::PlainGit {
                // The production git options: https and git only, never
                // `file://` (tests inject their own options in-process).
                let mut git = lanternfish_scm::gitx::GitOptions::new(self.data_dir.join("tmp"));
                git.allow_git_protocol = h.allow_insecure_git_protocol;
                let mut urls = BTreeSet::new();
                let mut paths = BTreeSet::new();
                for r in &h.repos {
                    lanternfish_scm::gitx::check_url(&r.url, &git)
                        .map_err(|e| anyhow::anyhow!("host {}: repo {:?}: {e}", h.id, r.url))?;
                    ensure!(
                        valid_repo_path(&r.path),
                        "host {}: repo path {:?} is not valid",
                        h.id,
                        r.path
                    );
                    ensure!(
                        urls.insert(&r.url),
                        "host {}: repo URL {} twice",
                        h.id,
                        r.url
                    );
                    ensure!(
                        paths.insert(&r.path),
                        "host {}: repo path {} twice",
                        h.id,
                        r.path
                    );
                    if let Some(b) = &r.default_branch {
                        ensure!(
                            b.starts_with("refs/heads/")
                                && lanternfish_scm::model::valid_ref_name(b),
                            "host {}: repo {}: default_branch {b:?} is not a refs/heads/ name",
                            h.id,
                            r.path
                        );
                    }
                }
            } else {
                ensure!(
                    h.repos.is_empty(),
                    "host {}: [[host.repo]] is for plain-git hosts only",
                    h.id
                );
            }
        }
        ensure!(
            self.sync.min_interval_s > 0.0
                && self.sync.min_interval_s.is_finite()
                && self.sync.max_interval_s >= self.sync.min_interval_s
                && self.sync.max_interval_s.is_finite(),
            "sync: need 0 < min_interval_s <= max_interval_s"
        );
        ensure!(self.sync.tick_ms > 0, "sync.tick_ms must be > 0");
        ensure!(
            self.sync.location_max_age_s <= LOCATION_MAX_AGE_CEILING_S,
            "sync.location_max_age_s must be at most {LOCATION_MAX_AGE_CEILING_S}"
        );
        ensure!(
            self.sync.confirm_lag_max_s <= CONFIRM_LAG_MAX_CEILING_S,
            "sync.confirm_lag_max_s must be at most {CONFIRM_LAG_MAX_CEILING_S}"
        );
        if let Some(i) = &self.index {
            ensure!(
                i.max_delay_s != Some(0) && i.resync_s != Some(0),
                "index: max_delay_s and resync_s must be > 0"
            );
            if let Some(n) = &i.nav {
                ensure!(
                    n.workers.is_none_or(|w| (1..=64).contains(&w)),
                    "index.nav.workers must be 1..=64"
                );
                ensure!(
                    n.timeout_ms != Some(0)
                        && n.worker_memory_mb != Some(0)
                        && n.max_file_bytes != Some(0)
                        && n.max_line_bytes != Some(0)
                        && n.max_nesting != Some(0),
                    "index.nav: timeout_ms, worker_memory_mb, max_file_bytes, max_line_bytes \
                     and max_nesting must be > 0"
                );
                ensure!(
                    n.timeout_ms.is_none_or(|t| t <= 600_000),
                    "index.nav.timeout_ms must be at most 600000"
                );
                ensure!(
                    n.max_file_bytes
                        .is_none_or(|b| b <= lanternfish_nav::protocol::MAX_CONTENT_BYTES),
                    "index.nav.max_file_bytes must be at most {}",
                    lanternfish_nav::protocol::MAX_CONTENT_BYTES
                );
            }
            if let Some(h) = i.scrub.as_ref().and_then(|s| s.interval_hours) {
                ensure!(
                    h.is_finite()
                        && h >= 0.0
                        && std::time::Duration::try_from_secs_f64(h * 3600.0).is_ok(),
                    "index.scrub.interval_hours must be a number of hours >= 0"
                );
            }
            if let Some(c) = &i.compact {
                for (n, v) in [
                    ("overlay_doc_ratio", c.overlay_doc_ratio),
                    ("overlay_byte_ratio", c.overlay_byte_ratio),
                    ("update_cost_ratio", c.update_cost_ratio),
                ] {
                    if let Some(v) = v {
                        ensure!(v.is_finite() && v >= 0.0, "index.compact.{n} must be >= 0");
                    }
                }
            }
        }

        // Principals and their links.
        let mut pids = BTreeSet::new();
        let mut claimed: BTreeMap<(String, String), String> = BTreeMap::new();
        for p in &self.principals {
            ensure!(
                valid_principal_id(&p.id),
                "principal id {:?} is not valid",
                p.id
            );
            ensure!(pids.insert(p.id.clone()), "duplicate principal {:?}", p.id);
            for (host, target) in &p.links {
                self.check_link(&p.id, host, target)?;
                let (k, v) = match target {
                    LinkTarget::Username(u) => ("username", u),
                    LinkTarget::Id { id } => ("id", id),
                };
                if let Some(other) =
                    claimed.insert((host.clone(), format!("{k}:{v}")), p.id.clone())
                {
                    bail!(
                        "principals {other} and {} both link to the same account on host {host}",
                        p.id
                    );
                }
            }
        }

        // Grants.
        let mut seen = BTreeSet::new();
        for g in &self.grants {
            let h = self
                .host(&g.host)
                .with_context(|| format!("grant on unknown host {:?}", g.host))?;
            ensure!(
                h.host_kind() == Some(HostKind::PlainGit),
                "grant on host {}: explicit grants are for plain-git hosts only",
                g.host
            );
            ensure!(!g.repo.is_empty(), "grant on host {}: empty repo", g.host);
            lanternfish_scm::model::HostRepoId::new(g.repo.clone())
                .map_err(|e| anyhow::anyhow!("grant repo {:?}: {e}", g.repo))?;
            for p in &g.principals {
                ensure!(pids.contains(p), "grant names unknown principal {p:?}");
                ensure!(
                    seen.insert((g.host.clone(), g.repo.clone(), p.clone())),
                    "duplicate grant of {} to {p}",
                    g.repo
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod parse_error_tests {
    use super::Config;

    const BASE: &str =
        "data_dir = \"/x\"\n[serve]\nlisten = \"127.0.0.1:0\"\n[auth]\nmode = \"static\"\n";

    fn err(text: &str) -> String {
        format!("{:#}", Config::parse(text).unwrap_err())
    }

    #[test]
    fn the_base_parses() {
        Config::parse(BASE).unwrap();
    }

    /// R175: `[quickstart]` names a configured principal and a count of at
    /// least 1; anything else is refused.
    #[test]
    fn quickstart_names_a_configured_principal() {
        let at = |q: &str| {
            let text = format!("{BASE}[quickstart]\n{q}\n[[principal]]\nid = \"evaluator\"\n");
            Config::parse(&text)
                .unwrap()
                .validate()
                .err()
                .map(|e| format!("{e:#}"))
                .unwrap_or_default()
        };
        assert!(
            at("skipped = 2\nprincipal = \"someone\"")
                .contains("quickstart.principal must be a configured [[principal]]")
        );
        assert!(at("skipped = 0\nprincipal = \"evaluator\"").contains("at least 1"));
        assert!(!at("skipped = 2\nprincipal = \"evaluator\"").contains("quickstart"));
        assert!(
            err(&format!(
                "{BASE}[quickstart]\nskipped = 1\nprincipal = \"evaluator\"\nx = 1\n"
            ))
            .contains("unknown field")
        );
    }

    /// D81: the daemon has no budget profile. It serves the default budgets
    /// always (`CoreConfig::default()`); `eval` is `lanternfish-server
    /// serve` only. A `budget_profile` key anywhere a profile could be
    /// looked for is refused with R43's fixed unknown-field error, which
    /// never repeats the value (the CLI has no such flag either:
    /// `daemon_bin::d81_no_budget_profile_flag`).
    #[test]
    fn d81_a_budget_profile_is_refused() {
        let at = |section: &str| {
            format!(
                "data_dir = \"/x\"\n[auth]\nmode = \"static\"\n[serve]\nlisten = \"127.0.0.1:0\"\n\
                 {section}budget_profile = \"eval\"\n"
            )
        };
        for (section, key) in [
            ("", "serve.budget_profile"),
            ("[serve.limits]\n", "serve.limits.budget_profile"),
            ("[serve.rank]\n", "serve.rank.budget_profile"),
            ("[serve.in_flight]\n", "serve.in_flight.budget_profile"),
        ] {
            let e = err(&at(section));
            assert!(
                e.contains(&format!("(key {key}): unknown field `budget_profile`")),
                "{section:?}: {e}"
            );
            assert!(!e.contains("\"eval\""), "{e}");
        }
        let e = err(&format!("budget_profile = \"eval\"\n{BASE}"));
        assert!(
            e.contains("(key budget_profile): unknown field `budget_profile`"),
            "{e}"
        );
    }

    /// R43: no parse error repeats a value from the file, only a fixed
    /// class, a key name or path, and the line and column.
    #[test]
    fn parse_errors_quote_no_value() {
        let p = "FAKESECRET_unit";
        let cases = [
            (
                format!("{BASE}token = {p} oops\n"),
                "TOML syntax error at line 6, column 9: ",
            ),
            (
                format!("{BASE}x_token = \"{p}\"\n"),
                "config error at line 6, column 1 (key auth.x_token): unknown field `x_token`",
            ),
            (
                BASE.replace("\"static\"", &format!("\"{p}\"")),
                "config error at line 5, column 8 (key auth.mode): unknown variant, expected \
                 `static` or `oidc`",
            ),
            (
                BASE.replace("\"127.0.0.1:0\"", &format!("\"{p}\"")),
                "config error at line 3, column 10 (key serve.listen): invalid value",
            ),
            (
                format!("roles = \"{p}\"\n{BASE}"),
                "config error at line 1, column 9 (key roles): invalid type, expected a sequence",
            ),
            (
                format!(
                    "{BASE}[[host]]\nid = \"a\"\nkind = \"plain_git\"\nbase_url = \"file:///g\"\n\
                     [[host]]\nid = \"b\"\nkind = \"plain_git\"\nbase_url = \"file:///g\"\n\
                     [host.sync_identity]\ncred_kind = \"pat\"\nsecret = \"{p}\"\n"
                ),
                "(key host[1].sync_identity.secret): invalid value",
            ),
        ];
        for (text, want) in cases {
            let e = err(&text);
            assert!(!e.contains(p), "{e}");
            assert!(e.contains(want), "{want:?} not in {e:?}");
            assert!(!e.contains('|'), "no source excerpt: {e}");
        }
    }

    /// A value that imitates serde's `, expected ` tail is not kept.
    #[test]
    fn an_expected_tail_is_kept_only_in_its_shape() {
        use super::{expected_names, expected_text};
        assert_eq!(
            expected_names("unknown variant `x`, expected `a` or `b`"),
            Some("`a` or `b`")
        );
        assert_eq!(
            expected_names("unknown field `x`, expected one of `a`, `b`, `c`"),
            Some("one of `a`, `b`, `c`")
        );
        assert_eq!(
            expected_names("unknown variant `s, expected `FAKE` x`, there are no variants"),
            None
        );
        assert_eq!(
            expected_text("invalid type: string \"a, expected b\", expected u64"),
            Some("u64")
        );
        assert_eq!(
            expected_text("invalid type: string \"x\", expected `a`: b"),
            None
        );
    }

    #[test]
    fn line_and_column_count_characters() {
        assert_eq!(super::line_col("a\nbé c", 6), (2, 4));
        assert_eq!(super::line_col("abc", 0), (1, 1));
        assert_eq!(super::line_col("", 3), (1, 1));
    }
}

/// D78 (O21, ending A): a ref cap on a host with per-ref read is refused.
#[cfg(test)]
mod ref_cap_refusal_tests {
    use super::{Config, refuse_ref_caps};
    use lanternfish_scm::caps::HostKind;
    use lanternfish_scm::policy::{PolicyDoc, ref_caps_apply};

    const FILES: [(&str, &str, &str); 4] = [
        (
            "[[policy]]\nname = \"big\"\nmatch.repos = [\"*\"]\n[policy.refs]\nmax_refs = 5\n",
            "big",
            "max_refs",
        ),
        (
            "[[policy]]\nname = \"big\"\nmatch.repos = [\"*\"]\n[policy.refs]\nmax_tags = 5\n",
            "big",
            "max_tags",
        ),
        ("[default.refs]\nmax_refs = 5\n", "default", "max_refs"),
        ("[default.refs]\nmax_tags = 5\n", "default", "max_tags"),
    ];

    fn doc(text: &str) -> PolicyDoc {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn each_cap_is_refused_on_a_host_with_per_ref_read() {
        assert!(!ref_caps_apply(HostKind::Gerrit));
        for (text, name, field) in FILES {
            let e = format!(
                "{:#}",
                refuse_ref_caps("rv", HostKind::Gerrit, &doc(text)).unwrap_err()
            );
            assert!(
                e.starts_with(&format!(
                    "host rv: policy {name:?}: refs.{field} is not allowed on a gerrit host: "
                )),
                "{e}"
            );
            assert!(e.contains("threat model P24"), "{e}");
            assert!(e.contains("refs.active_within"), "{e}");
        }
    }

    #[test]
    fn the_same_file_loads_on_every_other_kind() {
        for kind in HostKind::ALL {
            if !ref_caps_apply(kind) {
                continue;
            }
            for (text, _, _) in FILES {
                refuse_ref_caps("h", kind, &doc(text)).unwrap();
            }
        }
        // Without a cap a Gerrit policy loads.
        refuse_ref_caps(
            "rv",
            HostKind::Gerrit,
            &doc("[default.refs]\nactive_within = \"90d\"\ninclude = [\"refs/heads/*\"]\n"),
        )
        .unwrap();
        refuse_ref_caps("rv", HostKind::Gerrit, &PolicyDoc::default()).unwrap();
    }

    /// Review L3 (R43 rule): a policy file's parse error names the line,
    /// column and key, never a value or a source excerpt.
    #[test]
    fn policy_file_errors_quote_no_value() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy.toml");
        let p = "FAKESECRET_policy";
        let cfg = Config::parse(&format!(
            "data_dir = \"/x\"\n[serve]\nlisten = \"127.0.0.1:0\"\n[auth]\nmode = \"static\"\n\
             [[host]]\nid = \"h\"\nkind = \"gitea\"\nbase_url = \"https://h.test\"\n\
             policy_file = {:?}\n",
            file.display().to_string()
        ))
        .unwrap();
        for (body, want) in [
            (
                format!("[default.refs]\nmax_refs = {p} oops\n"),
                "host h: policy_file: TOML syntax error at line 2, column 12: ",
            ),
            (
                format!("[default.refs]\nmax_refs = \"{p}\"\n"),
                "host h: policy_file: config error at line 2, column 12 (key default.refs.max_refs): invalid type",
            ),
            (
                format!("[default.refs]\ninclude = \"{p}\"\n"),
                "host h: policy_file: config error at line 2, column 11 (key default.refs.include): invalid type",
            ),
        ] {
            std::fs::write(&file, body).unwrap();
            let e = format!("{:#}", cfg.hosts[0].policy().unwrap_err());
            assert!(!e.contains(p), "{e}");
            assert!(!e.contains('|'), "no source excerpt: {e}");
            assert!(e.starts_with(want), "{want:?} not a prefix of {e:?}");
        }
    }

    /// Through the host's `policy()` (what `check-config` and the sync
    /// role call): the file is read, refused on Gerrit, compiled elsewhere.
    #[test]
    fn host_policy_refuses_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy.toml");
        std::fs::write(&file, FILES[0].0).unwrap();
        for (kind, refused) in [("gerrit", true), ("gitea", false)] {
            let cfg = Config::parse(&format!(
                "data_dir = \"/x\"\n[serve]\nlisten = \"127.0.0.1:0\"\n[auth]\nmode = \"static\"\n\
                 [[host]]\nid = \"h\"\nkind = \"{kind}\"\nbase_url = \"https://h.test\"\n\
                 policy_file = {:?}\n",
                file.display().to_string()
            ))
            .unwrap();
            let r = cfg.hosts[0].policy();
            assert_eq!(r.is_err(), refused, "{kind}");
            if let Err(e) = r {
                assert!(
                    format!("{e:#}").contains("refs.max_refs is not allowed on a gerrit host"),
                    "{e:#}"
                );
            }
        }
        // An unknown kind cannot say whether caps apply: refused, with or
        // without a policy file (D78 review).
        for file_line in [
            format!("policy_file = {:?}\n", file.display().to_string()),
            String::new(),
        ] {
            let cfg = Config::parse(&format!(
                "data_dir = \"/x\"\n[serve]\nlisten = \"127.0.0.1:0\"\n[auth]\nmode = \"static\"\n\
                 [[host]]\nid = \"h\"\nkind = \"nonsense\"\nbase_url = \"https://h.test\"\n{file_line}"
            ))
            .unwrap();
            let e = cfg.hosts[0].policy().unwrap_err();
            assert!(format!("{e:#}").contains("host h: unknown kind"), "{e:#}");
        }
    }
}

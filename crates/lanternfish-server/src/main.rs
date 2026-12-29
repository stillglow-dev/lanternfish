//! `lanternfish-server`: the P5 query server binary.
//!
//! - `serve`: HTTP/JSON (`/v1/tools/<tool>`), MCP Streamable HTTP
//!   (`/mcp`) and the Zoekt-shaped harness endpoint (`/api/search`) over
//!   one index, behind dev-mode static tokens. Prints
//!   `listening on http://<addr>` once bound. `--query-log` turns on the
//!   opt-in query log.
//!   `--arm` picks the toolset (`default`: the default toolset; `search`,
//!   `deps`, `deps_where`, `full`, and the frozen `deps1`, `deps_where1`
//!   for the agent evaluation, and the deps-experiment `deps1_union`,
//!   `deps1_followup` and `deps1_verify`, the ranked `search_ranked1`, and
//!   `search1` / `full1`, `search` and `full` frozen as agent-runs-2
//!   measured them; and the opt-in `lean`: a short tool list with short
//!   descriptions and instructions, and the default arm's answers in a
//!   shorter text); the
//!   deps arms read the dependency graph given by `--deps-db`.
//!   `--rank-enabled`, `--rank-default-order`, `--rank-profile` and
//!   `--rank-open-note` are `[serve.rank]` (docs/design/ranking.md §4.7).
//!   An index with `CURRENT` is served from a pinned generation:
//!   `lanternfish update` and `compact` run while it serves, and the server
//!   picks up the new generation on `SIGHUP` or, with `--watch-current
//!   <secs>`, by polling. A failed refresh keeps the old generation (see
//!   the operator log on stderr; `/healthz` answers 503
//!   `refresh_failing`). Expired snapshot leases are swept every minute.
//!   `--backend zoekt --zoekt-url URL` answers `search_code` and
//!   `explain_query` from a running Zoekt webserver instead, with the index
//!   as a pinned catalog for everything else (`--arm search` and
//!   AllVisible only; design `alt-backends.md`); `--zoekt-limits
//!   topk-shard:<n>` serves Zoekt as deployed (thesis-test §17.3) and
//!   `--zoekt-build go|re2` declares the webserver build to identity
//!   (`re2` with its `--zoekt-re2-threshold <bytes>`).
//!   `--backend rg --checkouts
//!   DIR` does the same with ripgrep over the checkouts that
//!   `lanternfish-rg-checkouts` wrote.
//!   `GET /v1/identity` reports the `--manifest` bytes' SHA-256 and digests
//!   of the catalog and engine pins (no names; refused with
//!   `--visibility`).
//!   `--ui` also serves the browser UI (design `web-ui.md`; static-token
//!   sign-in only) at the public URL `--ui-public-url`, by default
//!   `http://<the bound address>`; open exactly that URL.
//!   `--in-flight-interactive N --in-flight-batch N` cap each principal's
//!   running calls per class (D46 item 1); off unless both are given.
//! - `token-hash`: read a token from stdin and print the BLAKE3 hash that
//!   goes in the dev token file. The token itself is never echoed.
//! - `openapi`: print the OpenAPI 3.1 description (JSON, stdout) of the
//!   HTTP API that `serve` with the same `--arm`, `--deps-db`, `--nav`,
//!   `--history` and `--rank-*` flags would serve ([`lanternfish_server::openapi`]),
//!   refused where `serve` would refuse those flags (`serve`'s other flags
//!   are not taken). Opens nothing but the deps graph a deps arm needs.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};
use lanternfish_core::Manifest;
use lanternfish_server::admission::{BudgetProfile, InFlightCaps};
use lanternfish_server::alt::rg::RgBackend;
use lanternfish_server::alt::zoekt::{ZoektBackend, ZoektLimits};
use lanternfish_server::alt::{AltBackend, CatalogOnly, SearchBackend};
use lanternfish_server::clock::{Clock, SystemClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::http::{HttpConfig, router};
use lanternfish_server::identity::IdentityInfo;
use lanternfish_server::principal::{Authenticator, StaticTokens, token_hash_hex};
use lanternfish_server::query_log::{DEFAULT_MAX_BYTES, QueryLog};
use lanternfish_server::snapshot::{
    CurrentSource, IndexSnapshot, Refresh, SnapshotSource, StaticSource, has_current,
};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use lanternfish_server::web::UiConfig;
use lanternfish_server::zoekt_api::{ApiSearchPolicy, PartialMode};
use tokio::signal::unix::{Signal, SignalKind};

#[derive(Debug, Parser)]
#[command(name = "lanternfish-server", about = "lanternfish P5 query server")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Serve HTTP/JSON and MCP over one index.
    Serve(Box<ServeArgs>),
    /// Print the BLAKE3 hash of a token read from stdin (one trailing
    /// newline is stripped).
    TokenHash,
    /// Print the OpenAPI 3.1 description (JSON) of the HTTP API that
    /// `serve` with the same toolset flags would serve, to stdout.
    Openapi(SurfaceArgs),
}

/// The flags that decide which tools a server serves: `serve` and
/// `openapi` read the same ones, so `openapi` prints the surface that
/// `serve` would serve.
#[derive(Debug, Args)]
struct SurfaceArgs {
    /// The toolset: `default` (the default toolset, not frozen: D44), `search` (without
    /// where_else), `deps` (search + lf_deps_* + agent tools),
    /// `deps_where` (deps + where_else), `full` (the same list as
    /// deps_where), the frozen pre-agent-tools `deps1` / `deps_where1`, or
    /// `deps1_union` (deps1's surface plus the deps-experiment text sweep),
    /// `deps1_followup` (deps1's surface plus follow-up search_code calls)
    /// or `deps1_verify` (deps1 plus a mandatory verify_claims), the ranked
    /// `search_ranked1`, or `search1` / `full1` (`search` / `full` frozen,
    /// R62). Frozen arms reproduce evaluations; they are not for serving
    /// users, since later tool-text fixes never reach them.
    /// `lean` is opt-in, for agents that pay for every byte of tool text:
    /// a short tool list with short descriptions and instructions, and
    /// answers in a shorter text (operator guide §3.5).
    #[arg(long, default_value = "default")]
    arm: Arm,
    /// The dependency graph (`lanternfish-deps build` output) the deps
    /// arms read. Required by them, refused by the others.
    #[arg(long)]
    deps_db: Option<PathBuf>,
    /// Serve `lf_nav_definitions` and `lf_nav_references` (docs/design
    /// nav.md §7.6), reading nav files built under the default nav limits.
    /// Listed whatever the generation's nav state; a nav-unavailable
    /// generation answers at the search tier. Refused with `--backend` and
    /// on the five frozen eval arms.
    #[arg(long)]
    nav: bool,
    /// Serve the history tools `file_history`, `blame`, `line_history`,
    /// `list_commits` and `read_commit`
    /// (docs/design/history.md §7.3; the daemon's `[history] enabled`),
    /// walking the bare mirrors from visible refs' pinned commits. The
    /// default arm only. Off by default.
    #[arg(long)]
    history: bool,
    /// With `--history`: serve commit emails (`true`, default) or redact
    /// them (`false`; the daemon's `[history] show_emails`, design
    /// history H5).
    #[arg(long, value_name = "BOOL", default_value_t = true, action = clap::ArgAction::Set)]
    history_show_emails: bool,
    /// Accept `order: "rank"` on `search_code` and `explain_query`
    /// (`[serve.rank] enabled`, docs/design/ranking.md §4.7): `true`
    /// (default) or `false`. `false` refuses ranked requests and
    /// `--arm search_ranked1`.
    #[arg(long, value_name = "BOOL", default_value_t = true, action = clap::ArgAction::Set)]
    rank_enabled: bool,
    /// The order of a request that names none, on the default arm:
    /// `canonical` (default) or `rank` (needs `--rank-enabled true`).
    #[arg(long, value_name = "ORDER", default_value = "canonical")]
    rank_default_order: lanternfish_server::rank::Order,
    /// Which profile orders a ranked answer: `auto` (default: `open` only
    /// for a caller who sees every live ref with no shortfall), `strict`
    /// (never `open`) or `open` (the operator opt-in; needs
    /// `--rank-open-note`).
    #[arg(long, value_name = "PROFILE", default_value = "auto")]
    rank_profile: lanternfish_server::rank::ProfileSetting,
    /// With `--rank-profile open`: who decided to accept its exposure.
    #[arg(long, value_name = "TEXT")]
    rank_open_note: Option<String>,
    /// Accept `search_code`'s `rank_eval` argument, the evaluation
    /// variants of ranked order (`[serve.rank] eval_variants`,
    /// docs/design/ranking.md §7.8): `false` (default) or `true`. For an
    /// operator's evaluation runs on the default arm, never for agents;
    /// needs `--rank-enabled true` and the default arm.
    #[arg(long, value_name = "BOOL", default_value_t = false, action = clap::ArgAction::Set)]
    rank_eval_variants: bool,
}

impl SurfaceArgs {
    /// `[serve.rank]`, checked.
    fn rank(&self) -> anyhow::Result<lanternfish_server::rank::RankConfig> {
        let rank = lanternfish_server::rank::RankConfig {
            enabled: self.rank_enabled,
            default_order: self.rank_default_order,
            profile: self.rank_profile,
            open_note: self.rank_open_note.clone(),
            eval_variants: self.rank_eval_variants,
        };
        rank.validate().map_err(anyhow::Error::msg)?;
        Ok(rank)
    }

    /// The served toolset, refused exactly where `serve` refuses it.
    fn toolset(&self, rank: &lanternfish_server::rank::RankConfig) -> anyhow::Result<Toolset> {
        let deps = self
            .deps_db
            .as_deref()
            .map(|p| DepsDb::open(p).with_context(|| format!("deps db {}", p.display())))
            .transpose()?;
        let toolset = Toolset::new(self.arm, deps)?
            .with_nav(self.nav)?
            .with_history(self.history)?;
        toolset.check_rank(rank)?;
        Ok(toolset)
    }
}

/// `serve` arguments.
#[derive(Debug, Args)]
struct ServeArgs {
    /// The manifest the index's current generation answers for. Optional
    /// when the generation carries its own copy (indexes written since
    /// copies exist); when given, it must match.
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Poll the index's `CURRENT` every this many seconds and serve each
    /// new generation (`SIGHUP` refreshes at any time). Refused for an
    /// index without `CURRENT`.
    #[arg(long, value_name = "SECS")]
    watch_current: Option<u64>,
    /// Re-hash every open document's content once per this many hours
    /// (the background scrub; 0 disables). Indexes with `CURRENT` only.
    #[arg(long, value_name = "HOURS", default_value_t = 24.0)]
    scrub_interval_hours: f64,
    /// The scrub's cap, MiB hashed per second (0 disables).
    #[arg(long, value_name = "MIB", default_value_t = 32)]
    scrub_max_mib_per_s: u64,
    /// `first-read` (check each document's checksum at its first read,
    /// and scrub) or `off` (never: a corrupt byte can give a wrong
    /// answer marked complete). Indexes with `CURRENT` only.
    #[arg(long, value_name = "MODE", default_value = "first-read")]
    content_verify: lanternfish_index::reader::ContentVerify,
    /// The index directory.
    #[arg(long)]
    index: PathBuf,
    /// Dev token file (BLAKE3 hashes; must not be group/world readable).
    #[arg(long)]
    tokens: PathBuf,
    /// Dev visibility file (per-principal ref allowlist). Absent: every
    /// ref is visible to every authenticated principal.
    #[arg(long)]
    visibility: Option<PathBuf>,
    /// Listen address. Port 0 picks a free port.
    #[arg(long, default_value = "127.0.0.1:8765")]
    listen: SocketAddr,
    /// Allow a non-loopback listen address with dev tokens.
    #[arg(long)]
    allow_dev_tokens_on_network: bool,
    /// A browser origin allowed to call (repeatable). Requests with any
    /// other `Origin` header are refused.
    #[arg(long = "allowed-origin")]
    allowed_origins: Vec<String>,
    /// An extra `Host` value every route but `/healthz` and the RFC 9728
    /// document accepts: the API (`/v1`, `/api/search`, `/mcp`), the UI
    /// and unknown paths (repeatable; loopback names are always accepted).
    #[arg(long = "allowed-host")]
    allowed_hosts: Vec<String>,
    /// `default`; `parity` (unbounded verification, for harness runs
    /// against `/api/search`); or `eval` (the default byte budgets without
    /// the wall clock, for evaluation pools, D81; every tool answer then
    /// carries `budget_profile`). `parity` and `eval` need a loopback
    /// `--listen` (127.0.0.0/8 or ::1).
    #[arg(long, default_value = "default")]
    budget_profile: String,
    /// Append one JSON line per call here (opt-in; created 0600; see
    /// the README for what it holds). Requires `--query-log-key`.
    #[arg(long, requires = "query_log_key")]
    query_log: Option<PathBuf>,
    /// The 32-byte key (raw or 64 hex chars, mode 0600) that hashes
    /// principal ids in the query log.
    #[arg(long, requires = "query_log")]
    query_log_key: Option<PathBuf>,
    /// Stop logging (one `log_full` line) past this many bytes.
    #[arg(long, default_value_t = DEFAULT_MAX_BYTES)]
    query_log_max_bytes: u64,
    /// The toolset, navigation and ranked order (shared with `openapi`).
    #[command(flatten)]
    surface: SurfaceArgs,
    /// The engine behind `search_code` and `explain_query`: `lanternfish`
    /// (default), `zoekt` (a running `zoekt-webserver -rpc`, see
    /// `--zoekt-url`) or `rg` (ripgrep over `--checkouts`). With an alt
    /// backend the index serves as the catalog only
    /// (navigation tools, refs, file bytes), pinned at startup; only
    /// `--arm search` and AllVisible are served (design alt-backends §3.4).
    #[arg(long, default_value = "lanternfish")]
    backend: String,
    /// The Zoekt webserver (`--backend zoekt` only; loopback only).
    #[arg(long, value_name = "URL")]
    zoekt_url: Option<String>,
    /// Match limits of top-k calls on the Zoekt backend: `unlimited`
    /// (default, equal recall) or `topk-shard:<n>` (Zoekt as deployed:
    /// shard cap n, total cap 10n, at most k documents; a possible cut is
    /// disclosed as `budget`). `--backend zoekt` only.
    #[arg(long, value_name = "LIMITS")]
    zoekt_limits: Option<String>,
    /// The `zoekt-webserver` build the operator started: `go` or `re2`
    /// (a `re2_cgo` build). Reported by `/v1/identity`; the server cannot
    /// observe it. `--backend zoekt` only.
    #[arg(long, value_name = "BUILD")]
    zoekt_build: Option<String>,
    /// The `ZOEKT_RE2_THRESHOLD_BYTES` the operator started the `re2`
    /// webserver with. Required with `--zoekt-build re2`, refused
    /// otherwise; reported by `/v1/identity` (the server cannot observe it).
    #[arg(long, value_name = "BYTES")]
    zoekt_re2_threshold: Option<u64>,
    /// The checkouts `lanternfish-rg-checkouts` wrote (`--backend rg`
    /// only).
    #[arg(long, value_name = "DIR")]
    checkouts: Option<PathBuf>,
    /// Wall-clock deadline of an interactive alt-backend call; batch calls
    /// get five times as long (`--backend zoekt|rg` only).
    #[arg(long, value_name = "SECS")]
    alt_deadline_secs: Option<u64>,
    /// Serve the browser UI (static-token sign-in) on the same listener.
    #[arg(long)]
    ui: bool,
    /// The UI's browser-facing origin (`https://host[:port]`, or
    /// `http://` on loopback). Default: `http://<the bound address>`.
    #[arg(long, value_name = "URL", requires = "ui")]
    ui_public_url: Option<String>,
    /// How `/api/search` answers a shortfall when the request names no
    /// mode: `error` (422, the default) or `disclose` (200 with
    /// `Lanternfish.complete: false` and every skip named). A `budget`
    /// stop is a 422 either way.
    #[arg(long, value_name = "MODE", default_value = "error", value_parser = parse_partial_mode)]
    api_search_on_incomplete: PartialMode,
    /// May a request ask for `disclose` (`Opts.Lanternfish.Partial` or
    /// `?partial=`) when the default is `error`: `true` (default) or
    /// `false` (such a request is refused with 400). A request may always
    /// be stricter.
    #[arg(long, value_name = "BOOL", default_value_t = true, action = clap::ArgAction::Set)]
    api_search_allow_partial_request: bool,
    /// How the default arm's agent tools answer a shortfall when the call
    /// names no `on_incomplete` (R92): `disclose` (the default: the answer
    /// with `complete: false` and `skipped[]`) or `error` (an `incomplete`
    /// tool error naming the skips). The evaluation arms ignore it.
    #[arg(long, value_name = "MODE", default_value = "disclose", value_parser = parse_partial_mode)]
    tools_on_incomplete: PartialMode,
    /// May a call ask for `on_incomplete: "disclose"` when the default is
    /// `error`: `true` (default) or `false` (such a call is refused with
    /// `invalid_argument`). A call may always be stricter.
    #[arg(long, value_name = "BOOL", default_value_t = true, action = clap::ArgAction::Set)]
    tools_allow_partial_request: bool,
    /// Per-principal cap on running interactive tool calls (D46 item 1;
    /// one over it is refused with `overloaded`, 429). Off unless set,
    /// together with `--in-flight-batch`: this binary serves the frozen
    /// evaluation arms and parity runs, which must answer as before.
    #[arg(long, value_name = "N", requires = "in_flight_batch")]
    in_flight_interactive: Option<NonZeroU32>,
    /// Per-principal cap on running batch calls and `/api/search`
    /// requests; see `--in-flight-interactive`.
    #[arg(long, value_name = "N", requires = "in_flight_interactive")]
    in_flight_batch: Option<NonZeroU32>,
}

fn parse_partial_mode(s: &str) -> Result<PartialMode, String> {
    PartialMode::parse(s).ok_or_else(|| format!("{s:?}: expected error or disclose"))
}

/// Refuse flag combinations an alt backend cannot serve honestly (design
/// alt-backends §3.4). Runs before anything is opened.
fn check_backend_flags(a: &ServeArgs) -> anyhow::Result<bool> {
    if a.surface.nav && a.backend != "lanternfish" {
        // The lexical tier is a PostVerify, which no alt backend runs.
        bail!("--nav needs --backend lanternfish (the nav tools run on the index)");
    }
    if a.surface.history && a.backend != "lanternfish" {
        // Not built or tested over an alt backend's catalog: refused.
        bail!("--history needs --backend lanternfish");
    }
    if a.surface.arm.is_ranked() && a.backend != "lanternfish" {
        // Ranked order is refused on an alt backend (ranking §8.7), so
        // the arm could answer no search.
        bail!(
            "--arm {} needs --backend lanternfish (ranked order runs on the index)",
            a.surface.arm
        );
    }
    if a.surface.rank_default_order == lanternfish_server::rank::Order::Rank
        && a.backend != "lanternfish"
    {
        // The default arm would fall back to canonical without a word.
        bail!(
            "--rank-default-order rank needs --backend lanternfish (ranked order runs on the \
             index)"
        );
    }
    match a.backend.as_str() {
        "lanternfish" => {
            if a.alt_deadline_secs.is_some() {
                bail!("--alt-deadline-secs needs --backend zoekt or rg");
            }
        }
        "zoekt" | "rg" => {}
        other => bail!("unknown --backend {other:?} (lanternfish, zoekt, rg)"),
    }
    if a.zoekt_url.is_some() && a.backend != "zoekt" {
        bail!("--zoekt-url needs --backend zoekt");
    }
    if a.zoekt_limits.is_some() && a.backend != "zoekt" {
        bail!("--zoekt-limits needs --backend zoekt");
    }
    if a.zoekt_build.is_some() && a.backend != "zoekt" {
        bail!("--zoekt-build needs --backend zoekt");
    }
    if let Some(l) = &a.zoekt_limits {
        l.parse::<ZoektLimits>()?;
    }
    if let Some(b) = &a.zoekt_build
        && b != "go"
        && b != "re2"
    {
        bail!("unknown --zoekt-build {b:?} (go, re2)");
    }
    match (a.zoekt_build.as_deref(), a.zoekt_re2_threshold) {
        (Some("re2"), None) => {
            bail!(
                "--zoekt-build re2 needs --zoekt-re2-threshold (the webserver's ZOEKT_RE2_THRESHOLD_BYTES)"
            )
        }
        (Some("re2"), Some(_)) | (_, None) => {}
        (_, Some(_)) => bail!("--zoekt-re2-threshold needs --zoekt-build re2"),
    }
    if a.checkouts.is_some() && a.backend != "rg" {
        bail!("--checkouts needs --backend rg");
    }
    if a.backend == "lanternfish" {
        return Ok(false);
    }
    // `lean` has what the default arm has (`order`, cursors, spans), so
    // like the default arm it runs the lanternfish engine only.
    if !matches!(a.surface.arm, Arm::Search | Arm::Search1) {
        bail!(
            "--backend {} serves only --arm search or search1: the other arms need where_else, \
             the dependency tools or ranked order, which run the lanternfish engine",
            a.backend
        );
    }
    if a.visibility.is_some() {
        bail!(
            "--backend {} serves AllVisible only: --visibility is refused (engine-side counters \
             and cut points would be side channels under a real view)",
            a.backend
        );
    }
    if a.watch_current.is_some() {
        bail!(
            "--backend {}: --watch-current is refused; the catalog is pinned at startup to stay \
             in step with the backend's index",
            a.backend
        );
    }
    if a.budget_profile != "default" {
        bail!(
            "--backend {}: --budget-profile {} is refused; alt backends run on a wall-clock \
             deadline (--alt-deadline-secs)",
            a.backend,
            a.budget_profile
        );
    }
    if a.alt_deadline_secs == Some(0) {
        bail!("--alt-deadline-secs needs at least 1 second");
    }
    if a.backend == "zoekt" && a.zoekt_url.is_none() {
        bail!("--backend zoekt needs --zoekt-url http://127.0.0.1:PORT");
    }
    if a.backend == "rg" && a.checkouts.is_none() {
        bail!("--backend rg needs --checkouts DIR (built by lanternfish-rg-checkouts)");
    }
    Ok(true)
}

fn main() -> anyhow::Result<()> {
    lanternfish_index::update::warn_if_test_seams("lanternfish-server");
    match Cli::parse().cmd {
        Cmd::TokenHash => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            let t = s
                .strip_suffix("\r\n")
                .or_else(|| s.strip_suffix('\n'))
                .unwrap_or(&s);
            anyhow::ensure!(!t.is_empty(), "empty token on stdin");
            println!("{}", token_hash_hex(t));
        }
        Cmd::Openapi(s) => {
            let toolset = s.toolset(&s.rank()?)?;
            let mut out = std::io::stdout().lock();
            out.write_all(lanternfish_server::openapi::describe_text(&toolset).as_bytes())?;
            out.flush()?;
        }
        Cmd::Serve(a) => {
            let alt = check_backend_flags(&a)?;
            let ServeArgs {
                manifest,
                watch_current,
                scrub_interval_hours,
                scrub_max_mib_per_s,
                content_verify,
                index,
                tokens,
                visibility,
                listen,
                allow_dev_tokens_on_network,
                allowed_origins,
                allowed_hosts,
                budget_profile,
                query_log,
                query_log_key,
                query_log_max_bytes,
                surface,
                backend: backend_name,
                zoekt_url,
                zoekt_limits,
                zoekt_build,
                zoekt_re2_threshold,
                checkouts,
                alt_deadline_secs,
                ui,
                ui_public_url,
                api_search_on_incomplete,
                api_search_allow_partial_request,
                tools_on_incomplete,
                tools_allow_partial_request,
                in_flight_interactive,
                in_flight_batch,
            } = *a;
            let rank = surface.rank()?;
            if let Some(u) = &ui_public_url {
                // Refuse a bad URL before anything is opened.
                UiConfig::new(u).map_err(anyhow::Error::msg)?;
            }
            let toolset = surface.toolset(&rank)?;
            let nav = surface.nav;
            let history = lanternfish_server::history::HistoryConfig {
                show_emails: surface.history_show_emails,
                ..Default::default()
            };
            if let (lanternfish_server::rank::ProfileSetting::Open, Some(note)) =
                (rank.profile, rank.open_note.as_deref())
            {
                // Ranking design §5.5: the opt-in is logged at every start.
                eprintln!(
                    "warn rank_profile_open: ranked answers are ordered under `open` for every \
                     caller, including callers from whom repositories are hidden (note: {note})"
                );
            }
            let nav_scheme =
                nav.then(|| lanternfish_nav::nav_scheme(&lanternfish_nav::NavLimits::default()));
            let Some(budget_profile) = BudgetProfile::parse(&budget_profile) else {
                bail!(
                    "unknown --budget-profile {budget_profile:?} ({})",
                    BudgetProfile::NAMES
                );
            };
            // `parity` and `eval` (D81) serve on loopback only, whatever
            // --allow-dev-tokens-on-network says; the one listener (HTTP,
            // with /mcp and the UI on it) is checked before anything is
            // opened or bound.
            budget_profile
                .check_listen(listen)
                .map_err(anyhow::Error::msg)?;
            let budgets = budget_profile.budgets();
            if !listen.ip().is_loopback() && !allow_dev_tokens_on_network {
                bail!(
                    "refusing to expose dev tokens on {listen}: pass \
                     --allow-dev-tokens-on-network or listen on loopback"
                );
            }
            // The error names the file and never quotes it (R46).
            let auth: Arc<dyn Authenticator> = Arc::new(StaticTokens::load(&tokens)?);
            let clock: Arc<dyn Clock> = Arc::new(SystemClock);
            if watch_current == Some(0) {
                bail!("--watch-current needs at least 1 second");
            }
            let Ok(scrub_interval) =
                std::time::Duration::try_from_secs_f64(scrub_interval_hours * 3600.0)
            else {
                bail!("--scrub-interval-hours must be a number of hours >= 0");
            };
            let scrub_cfg = lanternfish_index::scrub::ScrubConfig {
                interval: scrub_interval,
                max_bytes_per_sec: scrub_max_mib_per_s.saturating_mul(1 << 20),
            };
            let (source, current): (Arc<dyn SnapshotSource>, Option<Arc<CurrentSource>>) =
                if has_current(&index).context("index")? {
                    let s = Arc::new(
                        CurrentSource::open_with_verify(
                            &index,
                            manifest.as_deref(),
                            nav_scheme,
                            content_verify,
                        )
                        .context("index")?,
                    );
                    eprintln!(
                        "serving generation {} of {}",
                        s.generation(),
                        index.display()
                    );
                    if nav && !s.nav_available() {
                        eprintln!(
                            "nav: generation {} is nav-unavailable; lf_nav_* answer at the \
                             search tier until a nav-available generation is served",
                            s.generation()
                        );
                    }
                    (s.clone(), Some(s))
                } else {
                    // TODO(index-robust): an index without CURRENT (from
                    // before snapshots) is not scrubbed.
                    if watch_current.is_some() {
                        bail!(
                            "--watch-current: {} has no CURRENT (an index from before \
                             snapshots); rebuild it with lanternfish index",
                            index.display()
                        );
                    }
                    let m = manifest
                        .as_deref()
                        .context("--manifest is required for an index without CURRENT")?;
                    let m = Manifest::load(m).context("manifest")?;
                    (
                        Arc::new(
                            StaticSource::open_with_nav(Some(&m), &index, nav_scheme)
                                .context("index")?,
                        ),
                        None,
                    )
                };
            // Kept for the process's life; dropping it stops the thread.
            let _scrub = current.as_ref().and_then(|c| {
                let src: Arc<dyn lanternfish_index::scrub::ScrubSource> = c.scrub_source();
                lanternfish_index::scrub::Scrubber::spawn(scrub_cfg, src)
            });
            let (source, current, backend) = if alt {
                // Pin the catalog: one generation for the server's life,
                // with the search methods blocked.
                let snap = source.current();
                let be: Arc<dyn SearchBackend> = if backend_name == "rg" {
                    let dir = checkouts.as_deref().context("--checkouts")?;
                    let r = RgBackend::open(dir, snap.as_ref()).context("--backend rg")?;
                    eprintln!(
                        "search backend rg ({}) over {}: {} catalog ref(s) without a checkout \
                         (ref_not_indexed), {} collision(s) (not_indexed)",
                        r.version(),
                        dir.display(),
                        r.missing_refs().len(),
                        r.collisions()
                    );
                    Arc::new(r)
                } else {
                    let url = zoekt_url.as_deref().context("--zoekt-url")?;
                    let mut z =
                        ZoektBackend::connect(url, snap.as_ref()).context("--backend zoekt")?;
                    let limits: ZoektLimits =
                        zoekt_limits.as_deref().unwrap_or("unlimited").parse()?;
                    z.set_limits(limits);
                    if let Some(b) = zoekt_build.as_deref() {
                        z.set_build(b)?;
                    }
                    if let Some(t) = zoekt_re2_threshold {
                        z.set_re2_threshold(t)?;
                    }
                    eprintln!(
                        "search backend zoekt at {url} (limits {limits}, build {}, re2 threshold \
                         {}): {} catalog \
                         ref(s) not held by zoekt (ref_not_indexed), {} ref(s) with index-time \
                         placeholders",
                        zoekt_build.as_deref().unwrap_or("undeclared"),
                        zoekt_re2_threshold.map_or("none".to_string(), |t| t.to_string()),
                        z.missing_refs().len(),
                        z.placeholders().len()
                    );
                    Arc::new(z)
                };
                let mut b = AltBackend::new(be);
                if let Some(s) = alt_deadline_secs {
                    b.deadline = Duration::from_secs(s);
                }
                let catalog: Arc<dyn IndexSnapshot> = Arc::new(CatalogOnly::new(snap));
                let source: Arc<dyn SnapshotSource> = Arc::new(StaticSource::new(catalog));
                (source, None, Some(b))
            } else {
                (source, current, None)
            };
            let identity = Arc::new(
                IdentityInfo::of_process(manifest.as_deref(), visibility.is_none())
                    .context("identity")?,
            );
            let vis: Arc<dyn Visibility> = match visibility {
                None => Arc::new(AllVisible::new(clock.now())),
                Some(p) => {
                    let s = std::fs::read_to_string(&p).context("visibility file")?;
                    Arc::new(RefSetVisibility::from_json_str(&s, clock.now())?)
                }
            };
            let log = match (query_log, query_log_key) {
                (Some(l), Some(k)) => Some(Arc::new(
                    QueryLog::open(&l, &k, query_log_max_bytes, clock.clone())
                        .context("query log")?,
                )),
                _ => None,
            };
            let core = Arc::new(Core::with_config(
                source,
                vis,
                clock,
                CoreConfig {
                    budgets,
                    budget_profile,
                    toolset,
                    backend,
                    in_flight: in_flight_interactive
                        .zip(in_flight_batch)
                        .map(|(interactive, batch)| InFlightCaps { interactive, batch }),
                    rank,
                    history,
                    on_incomplete: lanternfish_server::on_incomplete::OnIncompletePolicy {
                        on_incomplete: tools_on_incomplete,
                        allow_partial_request: tools_allow_partial_request,
                    },
                    ..Default::default()
                },
            ));
            let mut cfg = HttpConfig {
                query_log: log,
                allowed_origins,
                identity: Some(identity),
                api_search: ApiSearchPolicy {
                    on_incomplete: api_search_on_incomplete,
                    allow_partial_request: api_search_allow_partial_request,
                },
                ..HttpConfig::default()
            };
            cfg.allowed_hosts.extend(allowed_hosts);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let watch_core = core.clone();
            rt.block_on(async move {
                if let Some(src) = current {
                    // Installed before `listening on` is printed: SIGHUP's
                    // default action would otherwise end the process.
                    let hup = tokio::signal::unix::signal(SignalKind::hangup())
                        .context("installing the SIGHUP handler")?;
                    tokio::spawn(watch(watch_core, src, hup, watch_current));
                } else if alt {
                    let hup = tokio::signal::unix::signal(SignalKind::hangup())
                        .context("installing the SIGHUP handler")?;
                    tokio::spawn(alt_watch(watch_core, hup));
                }
                let l = tokio::net::TcpListener::bind(listen).await?;
                let addr = l.local_addr()?;
                if ui {
                    // The public URL comes from the bound listener, so port
                    // 0 gets the real port (design web-ui §5.8).
                    let public = ui_public_url.unwrap_or_else(|| format!("http://{addr}"));
                    cfg.ui = Some(UiConfig::new(&public).map_err(anyhow::Error::msg)?);
                }
                let app = router(core.clone(), auth, &cfg);
                let mut out = std::io::stdout().lock();
                writeln!(out, "listening on http://{addr}")?;
                if let Some(u) = &cfg.ui {
                    writeln!(out, "web UI at {}/", u.public_url.origin())?;
                }
                out.flush()?;
                drop(out);
                // TODO(R45): no server-side request timeout exists here (the
                // daemon's listener has one, 120 s); under `--budget-profile
                // eval` or `parity` a request is bounded only by the byte
                // budgets, a caller's MaxWallTime (/api/search only) and
                // client disconnect.
                axum::serve(l, app).await?;
                anyhow::Ok(())
            })?;
        }
    }
    Ok(())
}

/// The alt-backend watcher: SIGHUP changes nothing (the catalog is pinned
/// to the backend's index); leases are swept every [`SWEEP_SECS`].
async fn alt_watch(core: Arc<Core>, mut hup: Signal) {
    let mut sweep = tokio::time::interval(Duration::from_secs(SWEEP_SECS));
    loop {
        tokio::select! {
            _ = hup.recv() => eprintln!("refresh disabled with --backend; still serving the pinned catalog"),
            _ = sweep.tick() => {
                let swept = core.sweep_leases();
                if swept > 0 {
                    eprintln!("swept {swept} expired snapshot leases");
                }
            }
        }
    }
}

/// Seconds between lease sweeps (design `serving-incremental.md` §2.5)
/// **[T]**.
const SWEEP_SECS: u64 = 60;

/// The generation watcher: refresh on SIGHUP and on every `poll` tick,
/// and sweep expired leases every [`SWEEP_SECS`] and after each refresh.
/// Refreshes run on the blocking pool (they open files and may wait on the
/// publish lock), one at a time.
async fn watch(core: Arc<Core>, src: Arc<CurrentSource>, mut hup: Signal, poll: Option<u64>) {
    let mut poll = poll.map(|s| tokio::time::interval(Duration::from_secs(s)));
    let mut sweep = tokio::time::interval(Duration::from_secs(SWEEP_SECS));
    loop {
        let refresh = tokio::select! {
            _ = hup.recv() => true,
            _ = async {
                match poll.as_mut() {
                    Some(p) => {
                        p.tick().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => true,
            _ = sweep.tick() => false,
        };
        let (core, src) = (core.clone(), src.clone());
        let done = tokio::task::spawn_blocking(move || {
            if refresh {
                match core.refresh(src.as_ref()) {
                    Ok(Refresh::Unchanged) => {}
                    Ok(Refresh::Published {
                        generation,
                        provenance_changed,
                    }) => eprintln!(
                        "serving generation {generation}{}",
                        if provenance_changed {
                            " (new provenance: every snapshot lease was dropped)"
                        } else {
                            ""
                        }
                    ),
                    Err(e) => eprintln!(
                        "refresh failed, still serving generation {}: {e:#}",
                        src.generation()
                    ),
                }
            }
            let swept = core.sweep_leases();
            if swept > 0 {
                eprintln!(
                    "swept {swept} expired snapshot leases; {} segments still open",
                    src.live_segments()
                );
            }
        })
        .await;
        if let Err(e) = done {
            eprintln!("generation watcher task failed: {e}");
        }
    }
}

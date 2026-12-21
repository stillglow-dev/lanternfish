//! `lanternfish-daemon estimate` (R95, `docs/design/estimator.md`): an
//! offline sizing estimate for one Bitbucket Cloud host, from the config,
//! a saved repository listing (the `/2.0/repositories/{workspace}` JSON)
//! and an optional facts file.
//!
//! What it may touch: the inputs it is handed and the host's policy file
//! (read as the daemon reads it). It builds no client of any kind, opens
//! no store, index or log file, and reads no secret: the command validates
//! the config with [`Config::validate_without_secrets`], which opens no
//! secret file and reads no `env:` variable, and the estimate only compares
//! secret references with each other, to know whether two roles share a
//! token (`tests/estimate.rs` asserts each).
//!
//! A partial listing (a `next` page not in the file, a total above the
//! rows read, a configured workspace with no rows) makes every fleet-wide
//! figure "at least" and is named in the output; rows of a workspace the
//! config does not have are left out and counted.
//!
//! Every figure is a range (low, central, high) with a provenance tag:
//! **[M]** measured, **[D]** derived from measured figures or code
//! constants, **[I]** inferred, **[V]** a vendor fact. An unknown input is
//! disclosed, never filled in: a total with an unknown part is printed as
//! "at least" its known part. The constants are the code's own (the
//! adapter's limits, the scheduler, the sweep's page size), never copies.
//!
//! Once mirrors exist (after the first fetch), [`mirror_content`] measures
//! the index's content from them instead: the unique blobs of the kept
//! refs' tip trees under the configured content rules, by the walk the
//! index build runs, so it equals the `content.bin` a build would write
//! (`tests/estimate_content.rs`). It reads the mirrors with the hardened,
//! read-only git the indexer uses and writes nothing; the listing estimate
//! above never calls it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{Context, Result, anyhow, bail};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::cost::Tier;
use lanternfish_scm::fetch::{DEFAULT_MAX_MIRROR_BYTES, mirror_cap};
use lanternfish_scm::hosts::bbcloud::wire::norm_uuid;
use lanternfish_scm::hosts::bbcloud::{
    BbcConfig, GIT_CONCURRENCY_SLOTS, REST_PER_HOUR, SCALED_REST_PER_HOUR, TARGET,
};
use lanternfish_scm::hosts::gitea::wire::parse_rfc3339;
use lanternfish_scm::model::{HostId, HostRepoId, RepoKey, RepoMeta, UnixMillis, Visibility};
use lanternfish_scm::policy::ref_caps_apply;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bbc::{BBC_TARGETED_MAX, BOUND_L_S, BOUND_W_S, PERM_ROUND_WAIT_MAX};
use crate::config::{Config, HostConfig, parse_toml};
use crate::indexer::DEFAULT_DISK_FLOOR_GB;
use crate::sync::schedule_config;

const GIB: f64 = (1u64 << 30) as f64;
const MIB: f64 = (1u64 << 20) as f64;

/// Index bytes per mirror byte when a policy keeps at most
/// [`CAPPED_REFS`] refs a repo (low, central, high). Low and central
/// **[M]**: T1 0.50×, T0 0.57× (`operator-guide.md` §6.1), both long-history
/// public repos where deltas shrink the mirror. High **[I]**: 3×, for a
/// young or text-heavy repo whose mirror is about its zlib'd HEAD while
/// the index keeps the kept refs' blobs raw (R95 review M2; R97 calls the
/// 0.5× unverified).
pub const INDEX_RATIO_CAPPED: (f64, f64, f64) = (0.50, 0.57, 3.0);
/// A policy whose `max_refs` is at most this uses [`INDEX_RATIO_CAPPED`].
pub const CAPPED_REFS: usize = 8;
/// Every branch and tag, from mirror bytes: the low only. The index
/// follows the logical size of the unique indexable blobs: `content.bin`
/// stores each raw, while the mirrors are delta-packed (R97,
/// `status/r97-allrefs-size.md`). T1-refs averaged about 10.3× its mirrors
/// **[M]** (13,092,641,542 B of `content.bin` and 1,035,132,489 B of
/// `lanternfish.idx`, `status/t1.md`, against 1.281 GiB of mirror
/// `objects/`, R95's read-only du), but its blobs compress from 4× to 67×
/// a repo, so a single repo's index can be several times that average.
/// Mirror bytes give no upper bound: without `blob_bytes` the figure is
/// "at least" this low.
pub const INDEX_RATIO_ALL_REFS: f64 = 0.50;
/// Index bytes per logical blob byte of a full mirror (`blob_bytes` in
/// the facts: on a fresh `git clone --mirror`, `git cat-file
/// --batch-all-objects` blob sizes summed). Times 1.079 for
/// `lanternfish.idx` (T1-refs, R97). Central **[I]**: 0.95 indexable. R97
/// found skip classes (binary, too large, symlinks, LFS, submodules) only
/// about 0.6 GiB of 26.29 GiB; a fresh Bitbucket mirror has no PR refs or
/// unreachable objects. Low **[M]**: T1-refs' 0.46, whose mirrors held
/// about 13.5 GiB unreachable from the indexed refs. High **[D]**: every
/// blob indexed, with T1's larger idx share (1.118).
pub const INDEX_PER_BLOB_BYTE: (f64, f64, f64) = (0.46 * 1.079, 0.95 * 1.079, 1.118);
/// The listing's `size` is not yet compared with fetched mirror bytes
/// (R73): its high carries this margin **[I]**.
pub const MIRROR_SIZE_MARGIN: f64 = 1.5;
/// `lanternfish.idx` as a share of the index (T1: 2.46 of 23.3 GB) **[M]**.
const IDX_SHARE: f64 = 2.46 / 23.3;
/// Index build rate in MiB of index a second **[M]**: T1's 23.3 GB in
/// 478 s on a 12-core dev machine and in 672 s on a 16-vCPU cloud VM
/// (`operator-guide.md` §6.1).
const BUILD_MIB_S_DEV: f64 = 23.3e9 / MIB / 478.0;
const BUILD_MIB_S_VM: f64 = 23.3e9 / MIB / 672.0;
/// Git throughput per stream in MiB/s (low, central, high). Central
/// **[M]**: T1's mirror run, 46.32 GiB in 18 min over 12 streams
/// (`status/t1.md` §d); the ends are **[I]**.
const STREAM_MIB_S: (f64, f64, f64) = (1.0, 46.32 * 1024.0 / (18.0 * 60.0 * 12.0), 10.0);
/// Seconds a sweep page takes (low, central, high) **[I]**, until R73's
/// `TIME` and `COST` lines measure it.
const PAGE_LATENCY_S: (f64, f64, f64) = (0.2, 0.5, 1.0);
/// RAM beside `lanternfish.idx`: the 4 GiB build budget plus 2 GiB
/// (`operator-guide.md` §6.2).
const RAM_BASE_GIB: f64 = 6.0;
/// Bitbucket's scaled limits **[V]**: Standard or Premium with at least
/// 100 paid users, +10/h a paid user beyond 100, at most 10,000/h, for
/// access tokens only.
const SCALED_MIN_USERS: u32 = 100;
const SCALED_PER_USER: f64 = 10.0;

/// REST calls one repo's reconcile spends on the inventory account,
/// pinned to a replayed reconcile by
/// `tests/bbc_sync.rs::bbc_reconcile_rest_costs_match_the_estimator`,
/// all `Op::GetRepo` (R83, `location-check-cost.md`): no read at an idle
/// poll a recent listing confirms (G skipped), and the check before a
/// fetch (P) and the read after it (5a) when a poll fetches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PollCost {
    pub first_fetch: u32,
    pub idle_poll: u32,
    pub fetching_poll: u32,
    /// A quiet poll of a repo polled less often than `confirm_lag_max_s`
    /// minus the listing interval: its confirmation is too old, so G runs
    /// anyway (R83 §3.5, the forced G). One `GetRepo`, as before R83; not
    /// replayed (the test's polls follow a listing at once).
    pub forced_idle_poll: u32,
}

/// See [`PollCost`].
pub const BBC_POLL_COST: PollCost = PollCost {
    first_fetch: 2,
    idle_poll: 0,
    fetching_poll: 2,
    forced_idle_poll: 1,
};

/// Whether the permission round charges the budget before each call (B4,
/// R78). Pinned by `tests/bbc_sync.rs::bbc_sweep_metering_matches_the_estimator`,
/// so the sweep verdict's text changes with the daemon.
pub const SWEEP_METERED: bool = true;

/// What the estimate reads.
#[derive(Debug)]
pub struct Inputs<'a> {
    pub config: &'a Config,
    /// The host's id; needed only with several Bitbucket Cloud hosts.
    pub host: Option<&'a str>,
    /// The listing JSON: one page object, or an array of pages.
    pub inventory: &'a [u8],
    /// The facts TOML.
    pub facts: Option<&'a str>,
    /// R119: the effective-permission listing's first page (or pages) per
    /// configured workspace, a JSON object keyed by workspace slug.
    pub perm_size: Option<&'a [u8]>,
    /// For the age of `updated_on`.
    pub now: UnixMillis,
    /// List this many of the largest repos by name.
    pub top: usize,
}

/// Low, central and high. `central: None`: a part is unknown, the figure
/// is at least `low`; `high: None`: no upper bound is known.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Range {
    pub low: f64,
    pub central: Option<f64>,
    pub high: Option<f64>,
}

fn both(a: Option<f64>, b: Option<f64>, f: impl Fn(f64, f64) -> f64) -> Option<f64> {
    Some(f(a?, b?))
}

impl Range {
    pub fn exact(v: f64) -> Self {
        Self::new(v, v, v)
    }
    pub fn new(low: f64, central: f64, high: f64) -> Self {
        Range {
            low,
            central: Some(central),
            high: Some(high),
        }
    }
    const ZERO: Range = Range {
        low: 0.0,
        central: Some(0.0),
        high: Some(0.0),
    };
    fn add(self, o: Range) -> Range {
        Range {
            low: self.low + o.low,
            central: both(self.central, o.central, |a, b| a + b),
            high: both(self.high, o.high, |a, b| a + b),
        }
    }
    fn scale(self, k: f64) -> Range {
        self.map(|v| v * k)
    }
    /// `f` must be non-decreasing.
    fn map(self, f: impl Fn(f64) -> f64) -> Range {
        Range {
            low: f(self.low),
            central: self.central.map(&f),
            high: self.high.map(&f),
        }
    }
    fn max(self, o: Range) -> Range {
        Range {
            low: self.low.max(o.low),
            central: both(self.central, o.central, f64::max),
            high: both(self.high, o.high, f64::max),
        }
    }
    /// The known part of a figure with an unknown part.
    fn at_least(self) -> Range {
        Range {
            low: self.low,
            central: None,
            high: None,
        }
    }
}

/// Provenance of a figure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Tag {
    M,
    D,
    I,
    V,
}

/// One figure.
#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub id: &'static str,
    pub label: &'static str,
    pub unit: &'static str,
    pub value: Range,
    pub tag: Tag,
    pub source: &'static str,
    pub narrowed_by: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A conclusion drawn from the figures.
#[derive(Debug, Clone, Serialize)]
pub struct Verdict {
    pub id: &'static str,
    pub text: String,
}

/// What the inventory held.
#[derive(Debug, Clone, Default, Serialize)]
pub struct InputSummary {
    pub repos: usize,
    pub private: usize,
    /// Rows without `is_private`, counted as private.
    pub private_unknown: usize,
    pub workspaces: usize,
    pub without_size: usize,
    pub without_updated_on: usize,
    /// Rows listed twice (overlapping pages), counted once.
    pub duplicates: usize,
    /// Repos over their mirror cap: quarantined, never indexed.
    pub over_cap: usize,
    /// Rows of workspaces the config does not have: left out.
    pub excluded: usize,
    /// The listing is partial: every fleet-wide figure is "at least".
    pub partial: bool,
}

/// One Bitbucket account's hourly allowance and what the daemon would
/// spend of it.
#[derive(Debug, Clone, Serialize)]
pub struct Account {
    /// The facts file's label, or the role when none was given.
    pub label: String,
    /// `inventory`, `perms`, or `inventory+perms` (one account).
    pub role: &'static str,
    pub limit_per_hour: f64,
    /// The daemon meters at [`TARGET`] of the limit.
    pub metered_per_hour: f64,
    pub demand: Range,
    pub verdict: String,
}

/// A repo of `--top`.
#[derive(Debug, Clone, Serialize)]
pub struct TopRepo {
    pub full_name: String,
    pub size_gib: f64,
}

/// The estimate.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub host: String,
    pub inputs: InputSummary,
    pub lines: Vec<Line>,
    pub accounts: Vec<Account>,
    pub verdicts: Vec<Verdict>,
    /// The defaults used for facts not given.
    pub defaults: Vec<String>,
    /// Unknowns and mismatches found in the inputs.
    pub disclosures: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub top: Vec<TopRepo>,
    /// R119: the sweep's size, measured from `--perm-size`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sweep_size: Option<SweepSizing>,
    /// The index content measured from fetched mirrors (`--manifest`,
    /// [`mirror_content`]); `None` before any fetch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<MirrorContent>,
    pub footer: Vec<&'static str>,
    /// R142 final B, NIT-4: the intake gate, machine-readable (the text's
    /// last line, `gate: pass (…)` or `gate: fail (…)`).
    pub gate: Gate,
}

/// What the gate covers (r142-final-b-fixes NIT-2): the permission sweep's
/// budget and revocation bound, not polls or the metered content budgets.
pub const GATE_SCOPE: &str = "permission-sweep budget only, not polls or metered content budgets";

/// The intake gate (R152): only a plain "within the bound" passes; with
/// no `sweep_pass` verdict, only a measured sweep shown to fit in one
/// round.
#[derive(Debug, Clone, Serialize)]
pub struct Gate {
    pub pass: bool,
    /// What it covers: `GATE_SCOPE`.
    pub scope: &'static str,
    pub reason: &'static str,
}

impl Gate {
    /// The gate from `sweep_pass`'s outcome, or, with none, from whether
    /// the measured sweep (`--perm-size`) was shown to fit in one round.
    /// Fail closed otherwise, unmeasured fits included.
    pub fn of(pass: Option<PassOutcome>, sweep_fits: bool, size_fine: bool) -> Gate {
        let (pass, reason) = match pass {
            Some(PassOutcome::Within) => (true, "sweep_pass is a plain within the bound"),
            Some(PassOutcome::OnlyIf) => (
                false,
                "sweep_pass is conditional; only a plain within the bound passes",
            ),
            Some(PassOutcome::Over) => (false, "sweep_pass is over the bound"),
            Some(PassOutcome::Unknown) => (false, "sweep_pass is unknown; treat it as over"),
            // r142-final-b-fixes LOW-1: only a measurement passes. A fit on
            // unmeasured facts (a mean, no `--perm-size`) is not a plain
            // within: 2 ceil(r / 100) - 1 is not convex, so a mean can
            // understate the cost.
            None if size_fine => (
                true,
                "no sweep_pass: the measured sweep fits in one round (sweep_size fine)",
            ),
            None if sweep_fits => (
                false,
                "no sweep_pass: the sweep fits in one round only on unmeasured facts; \
                 measure it (operator guide, \"Size the sweep at intake\") and pass \
                 --perm-size; fail closed",
            ),
            None => (
                false,
                "no sweep_pass and the sweep is not shown to fit in one round; fail closed",
            ),
        };
        Gate {
            pass,
            scope: GATE_SCOPE,
            reason,
        }
    }

    /// The text form: `gate: pass (…)` or `gate: fail (…)`.
    pub fn line(&self) -> String {
        let v = if self.pass { "pass" } else { "fail" };
        format!("gate: {v} ({GATE_SCOPE}; {})", self.reason)
    }
}

const FOOTER: [&str; 4] = [
    "Estimates, not measurements: do not publish these figures (K10).",
    "The biggest unknowns: the all-refs index, which follows the logical size of unique \
     indexable blobs, not mirror bytes (at least 0.5x of the mirrors, no upper bound; narrowed by \
     blob_bytes in the facts, a policy with max_refs <= 8, or a measured build), and the \
     effective permission rows E (narrowed by the live sweep measurement or your workspace's \
     members and readers).",
    "The daemon's first sync of a large host has never been timed: that figure is a bound, not a \
     measurement.",
    "The listing's size is not yet compared with fetched mirror bytes (R73): the mirror term is [I].",
];

impl Report {
    pub fn line(&self, id: &str) -> Option<&Line> {
        self.lines.iter().find(|l| l.id == id)
    }

    pub fn verdict(&self, id: &str) -> Option<&str> {
        self.verdicts
            .iter()
            .find(|v| v.id == id)
            .map(|v| v.text.as_str())
    }

    /// The plain-text table.
    pub fn text(&self) -> String {
        let mut o = String::new();
        let i = &self.inputs;
        let _ = writeln!(
            o,
            "lanternfish-daemon estimate: host {} (Bitbucket Cloud)",
            self.host
        );
        let _ = writeln!(
            o,
            "inputs: {} repos ({} private), {} workspace(s); {} without size, {} without \
             updated_on, {} over the mirror cap, {} left out{}",
            i.repos,
            i.private,
            i.workspaces,
            i.without_size,
            i.without_updated_on,
            i.over_cap,
            i.excluded,
            if i.partial {
                "; LISTING INCOMPLETE: figures are lower bounds"
            } else {
                ""
            }
        );
        let _ = writeln!(o, "{}", FOOTER[0]);
        let sections = [
            ("disk.", "Disk"),
            ("first_sync.", "First sync"),
            ("sweep.", "Permission sweep"),
            ("polls.", "Polls"),
            ("rest.", "REST an hour"),
            ("ram.", "RAM"),
        ];
        for (prefix, title) in sections {
            let lines: Vec<&Line> = self
                .lines
                .iter()
                .filter(|l| l.id.starts_with(prefix))
                .collect();
            if lines.is_empty() {
                continue;
            }
            let _ = writeln!(o, "\n{title}");
            for l in lines {
                let _ = writeln!(
                    o,
                    "  {:<30} {:<34} [{:?}] {}; narrowed by {}",
                    l.label,
                    show(&l.value, l.unit),
                    l.tag,
                    l.source,
                    l.narrowed_by
                );
                if let Some(n) = &l.note {
                    let _ = writeln!(o, "  {:<30} note: {n}", "");
                }
            }
        }
        let _ = writeln!(o, "\nAccounts");
        for a in &self.accounts {
            let _ = writeln!(
                o,
                "  {} ({}): {} of {:.0}/h metered ({:.0}/h allowance): {}",
                a.label,
                a.role,
                show(&a.demand, "calls/h"),
                a.metered_per_hour,
                a.limit_per_hour,
                a.verdict
            );
        }
        let _ = writeln!(o, "\nVerdicts");
        for v in &self.verdicts {
            let _ = writeln!(o, "  {}: {}", v.id, v.text);
        }
        for (title, items) in [
            ("Defaults used", &self.defaults),
            ("Disclosures", &self.disclosures),
        ] {
            if !items.is_empty() {
                let _ = writeln!(o, "\n{title}");
                for d in items {
                    let _ = writeln!(o, "  - {d}");
                }
            }
        }
        if !self.top.is_empty() {
            let _ = writeln!(o, "\nLargest repos by listed size");
            for t in &self.top {
                let _ = writeln!(o, "  {:<50} {} GiB", t.full_name, num(t.size_gib));
            }
        }
        if let Some(c) = &self.content {
            let _ = writeln!(o, "\nFrom the fetched mirrors");
            for l in c.text().lines() {
                let _ = writeln!(o, "  {l}");
            }
        }
        let _ = writeln!(o);
        for f in &self.footer {
            let _ = writeln!(o, "{f}");
        }
        let _ = writeln!(o, "{}", self.gate.line());
        o
    }
}

fn num(v: f64) -> String {
    if v.abs() >= 100.0 {
        format!("{v:.0}")
    } else if v.abs() >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    }
}

fn show(r: &Range, unit: &str) -> String {
    match (r.central, r.high) {
        (Some(c), Some(h)) if r.low == c && c == h => format!("{} {unit}", num(c)),
        (Some(c), Some(h)) => format!("{} {unit} ({} to {})", num(c), num(r.low), num(h)),
        (Some(c), None) => format!("{} {unit} ({} to unbounded)", num(c), num(r.low)),
        (None, Some(h)) => format!("at least {} {unit}, up to {}", num(r.low), num(h)),
        (None, None) => format!("at least {} {unit}", num(r.low)),
    }
}

// ------------------------------------------------------------ formulas

/// `operator-guide.md` §6.2: mirrors + index + the compaction reserve (a
/// second index) + 10 % of the mirrors + the disk floor.
pub fn disk_total_gib(mirrors: f64, index: f64, floor: f64) -> f64 {
    mirrors + 2.0 * index + 0.1 * mirrors + floor
}

/// The calls of one Bitbucket Cloud listing of `rows` rows: P pages, and
/// page n read again after page n + 1 (R111, `status/r111-bbc-listing-sweep.md`),
/// so 2P - 1. A listing always reads its first page, even when empty.
pub fn listing_calls(rows: f64, page_len: u32) -> f64 {
    2.0 * (rows / f64::from(page_len)).ceil().max(1.0) - 1.0
}

/// R119: how one round's Bitbucket Cloud sweep fits its bucket (R111's
/// bands, `status/r111-bbc-listing-sweep.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SweepBand {
    Fine,
    Intermittent,
    Never,
    Unknown,
}

impl SweepBand {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fine => "fine",
            Self::Intermittent => "intermittent",
            Self::Never => "never",
            Self::Unknown => "unknown",
        }
    }

    /// The `lf_bbc_sweep_size_band` gauge: 0 fine, 1 intermittent, 2
    /// never, 3 unknown.
    pub fn gauge(self) -> u8 {
        match self {
            Self::Fine => 0,
            Self::Intermittent => 1,
            Self::Never => 2,
            Self::Unknown => 3,
        }
    }
}

/// The calls of one sweep listing of `rows` rows (R111): P pages and a
/// re-read of every page but the last, 2P - 1; an empty listing still
/// reads its first page. [`listing_calls`] in integers.
pub fn sweep_calls(rows: u64, page_len: u32) -> u64 {
    let pages = rows.div_ceil(u64::from(page_len.max(1))).max(1);
    pages
        .saturating_mul(2)
        .saturating_sub(1)
        .min(SWEEP_CALLS_CAP)
}

/// R119 (review L1): the most calls one listing is counted at. Anything
/// near it is never by far; the cap keeps sums and logs finite whatever a
/// host's `size` says (with `page_len` 1, a `size` of 2⁶² would otherwise
/// wrap a sum back to a small number).
pub const SWEEP_CALLS_CAP: u64 = 1 << 40;

/// R119 (review H1, H2): what other demand keeps from the sweep in its
/// bucket an hour: `unmetered_per_hour` (calls the budget never sees, as
/// the inventory's listings), and per other tier `(used, reserve)` over
/// the trailing hour. A tier that spent in that hour counts at no less
/// than its reserve: the budget keeps an active tier's unused reserve
/// from the sweep (`Budget::try_charge`).
pub fn other_load(unmetered_per_hour: f64, tiers: &[(f64, f64)]) -> f64 {
    unmetered_per_hour
        + tiers
            .iter()
            .map(|(used, reserve)| if *used > 0.0 { used.max(*reserve) } else { 0.0 })
            .sum::<f64>()
}

/// R142 final B, NIT-4: which of [`pass_verdict`]'s verdicts was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PassOutcome {
    /// "pass: within the bound": the only one that passes the gate.
    Within,
    /// "conditional: within the bound only if …".
    OnlyIf,
    /// "over the bound".
    Over,
    /// "unknown": treated as over.
    Unknown,
}

/// R152: how far a pass's calls are known ([`pass_verdict`]).
#[derive(Debug, Clone, PartialEq)]
pub enum PassCalls {
    /// Every repository's own readers are given: the pass's calls.
    Exact,
    /// The calls under conditions the inputs cannot check. `capped`: some
    /// repositories are costed from the mean (`readers_per_repo`) or from
    /// nothing, at one call, so only if no repository has more than
    /// `page_len` readers. `partial`: the listing is incomplete, so also
    /// only if it is complete. `unmeasured` (R152 re-read 3 LOW-2): some
    /// configured workspace has no measured row count (`--perm-size`), so
    /// the facts are unchecked: only if they are complete.
    OnlyIf {
        capped: bool,
        partial: bool,
        unmeasured: bool,
    },
    /// A lower figure only, for the reason given: over is still over, but
    /// within it is unknown.
    Floor(String),
}

/// R152, **the plain-within rule**, in one place: `sweep_pass` reads a
/// plain "within the bound" only when the inputs fully determine every
/// repository's pass cost (readers given, the listing whole, each
/// repository its own readers, and every configured workspace's rows
/// measured to check them) and agree with each other (no workspace has a
/// [`WsPass::disagreement`]). Anything inconsistent with that
/// determination gives a lower figure ([`PassCalls::Floor`]), which
/// [`pass_verdict`] reads over when that figure alone is over and unknown
/// otherwise; inputs that agree but do not determine every cost give the
/// "only if" condition.
#[allow(clippy::too_many_arguments)]
fn plain_within_rule(
    unmatched: usize,
    mean_over: bool,
    disagree: bool,
    estimable: bool,
    each_own_readers: bool,
    partial: bool,
    measured: bool,
    page_len: u32,
) -> PassCalls {
    if unmatched > 0 {
        PassCalls::Floor(format!(
            "the --perm-size file has {unmatched} key(s) that name no configured workspace, so \
             it is not exactly accounted for; give exactly the configured workspaces"
        ))
    } else if mean_over {
        PassCalls::Floor(format!(
            "readers_per_repo, a mean, is above {page_len}, so some repository has more than \
             {page_len} readers and the pass's calls are not known; give each repository's \
             readers"
        ))
    } else if disagree {
        PassCalls::Floor(
            "the inputs disagree (the sweep_pass disclosures say where), so the pass's calls are \
             not known; correct the facts or the inventory"
                .to_string(),
        )
    } else if !estimable {
        PassCalls::Floor(
            "readers are not given (neither members nor readers), so the pass's calls are not \
             known; give readers"
                .to_string(),
        )
    } else if !each_own_readers || partial || !measured {
        PassCalls::OnlyIf {
            // Repositories missing from a partial listing have no figure.
            capped: !each_own_readers || partial,
            partial,
            unmeasured: !measured,
        }
    } else {
        PassCalls::Exact
    }
}

/// R152: one workspace's inputs to the pass ([`plain_within_rule`]).
#[derive(Debug, Default)]
struct WsPass {
    /// The repositories the inventory lists.
    repos: u64,
    /// Of those, the ones without readers of their own (costed from the
    /// mean, or from nothing).
    other: u64,
    /// The readers of the repositories with their own figure, summed.
    exact_rows: u64,
    /// The most readers any repository of it has of its own.
    exact_max: u64,
    /// The facts' calls for its repositories.
    facts_calls: f64,
    /// The measured listing's rows (`--perm-size`, R119): the readers of
    /// its repositories, summed. `None` when not measured, or measured
    /// without an exact count (`inexact`).
    rows: Option<u64>,
    /// R152 re-read 3 MEDIUM-1: a `--perm-size` entry was given for it but
    /// yields no exact row count; why, and the rows it does count (`lower`,
    /// a lower bound).
    inexact: Option<String>,
    lower: u64,
    /// Facts entries naming a repository of it the inventory does not list.
    unlisted: usize,
}

impl WsPass {
    /// The rows the measured listing has at least: its count, or the
    /// lower bound of an entry without one. Never the facts' figure.
    fn rows_at_least(&self) -> Option<u64> {
        self.rows.or(self.inexact.as_ref().map(|_| self.lower))
    }

    /// The measured floor: Σ(2 ceil(rᵢ / p) - 1) >= 2 ceil(rows / p) - N.
    fn floor(&self, page_len: u32) -> f64 {
        self.rows_at_least().map_or(0.0, |rows| {
            2.0 * (rows as f64 / f64::from(page_len)).ceil() - self.repos as f64
        })
    }

    /// What the inputs say against each other about this workspace, if
    /// anything. The measured rows are the readers summed, so they must
    /// equal the readers given while every repository has its own; with
    /// others they must cover the readers given (and the mean's, when its
    /// figure counts, above a page) and fit the "only if" condition (at most
    /// `page_len` on each other repository, and at most `members`, the
    /// upper bound on any repository's readers). The repositories the facts
    /// name must be listed, and rows need a repository to sit on.
    fn disagreement(
        &self,
        mean: Option<f64>,
        members: Option<u32>,
        page_len: u32,
    ) -> Option<String> {
        if let Some(m) = members.map(u64::from)
            && self.exact_max > m
        {
            return Some(format!(
                "the facts give a repository of it {} readers, more than members ({m}), the \
                 most any repository can have",
                self.exact_max
            ));
        }
        if self.unlisted > 0 {
            return Some(format!(
                "the facts give {} repositories of it that the inventory does not list, so the \
                 two disagree on its repositories",
                self.unlisted
            ));
        }
        // At most a page on each other repository under the condition, and
        // never more than the members.
        let p = members.map_or(u64::from(page_len), |m| {
            u64::from(m).min(u64::from(page_len))
        });
        // Re-read 3 MEDIUM-1: an entry given without an exact count is a
        // disagreement, never "not measured"; its lower bound is compared
        // with the most the facts allow (only "more than" is valid on it).
        if let Some(why) = &self.inexact {
            let limit = self.exact_rows.saturating_add(p.saturating_mul(self.other));
            let more = if self.lower > limit {
                format!(", more than the facts allow ({limit})")
            } else {
                String::new()
            };
            return Some(format!(
                "its measured listing (--perm-size) gives no row count ({why}), so the facts \
                 cannot be checked against it: it has at least {} rows{more}",
                self.lower
            ));
        }
        // Not measured: nothing to check the facts against here; the
        // plain-within rule reads it as "only if the facts are complete"
        // (re-read 3 LOW-2), never as agreement.
        match self.rows {
            None => None,
            Some(rows) => self.rows_disagreement(rows, mean, p, page_len),
        }
    }

    /// [`WsPass::disagreement`] for a workspace measured at exactly `rows`
    /// rows, `p` being the most readers a repository without its own may
    /// hold under the condition.
    fn rows_disagreement(
        &self,
        rows: u64,
        mean: Option<f64>,
        p: u64,
        page_len: u32,
    ) -> Option<String> {
        let measured = format!("its measured listing (--perm-size) has {rows} rows");
        if self.repos == 0 {
            return (rows > 0)
                .then(|| format!("{measured}, but the inventory lists no repository of it"));
        }
        if rows < self.exact_rows {
            return Some(format!(
                "{measured}, fewer than the readers given for its repositories sum to ({}): the \
                 facts are high for some, so they may be low for others",
                self.exact_rows
            ));
        }
        if self.other == 0 && rows > self.exact_rows {
            return Some(format!(
                "{measured}, more than every repository's own readers sum to ({}): the rows they \
                 miss may sit on repositories with more than {page_len} readers",
                self.exact_rows
            ));
        }
        if self.other > 0 && rows > self.exact_rows + p * self.other {
            return Some(format!(
                "{measured}, more than its repositories hold if none without its own readers \
                 has more than {p} ({} + {p} x {}; {page_len} a page, members the most), so \
                 that condition cannot hold",
                self.exact_rows, self.other
            ));
        }
        if let Some(m) = mean.filter(|m| *m > f64::from(page_len))
            && self.other > 0
            && self.exact_rows as f64 + m * self.other as f64 > rows as f64
        {
            return Some(format!(
                "{measured}, fewer than the readers given and readers_per_repo ({}) sum to, so \
                 the mean's figure is no lower bound",
                num(m)
            ));
        }
        let floor = self.floor(page_len);
        (floor > self.facts_calls).then(|| {
            format!(
                "{measured}, so its pass needs at least {} calls (2 ceil(rows / {page_len}) - \
                 {}), more than the facts give ({})",
                num(floor),
                self.repos,
                num(self.facts_calls)
            )
        })
    }

    /// The pass's calls for this workspace, its discovery listing included:
    /// the facts' while the inputs agree; otherwise only what holds whatever
    /// the readers, one call a repository and the measured floor (with no
    /// repository listed, rows of r need at least ceil(r / p) of them, as
    /// max(N, 2 ceil(r / p) - N) is least at N = ceil(r / p)).
    fn calls(&self, agree: bool, page_len: u32) -> f64 {
        let floor = self.floor(page_len);
        let repos = if agree {
            self.facts_calls.max(floor)
        } else if self.repos == 0 {
            self.rows_at_least()
                .map_or(0.0, |r| (r as f64 / f64::from(page_len)).ceil())
        } else {
            (self.repos as f64).max(floor)
        };
        // A workspace that has a `WsPass` pays its discovery listing's one
        // page a pass (the daemon reads it, even when empty), so an empty
        // one here is not priced at 0. A configured workspace with no
        // inventory repository and no `--perm-size` entry has no `WsPass`
        // and is still 0: harmless, as its verdict is never a plain within
        // (`measured` needs an entry for every configured workspace) and
        // "at least" stays a true lower bound.
        repos + listing_calls(self.repos as f64, page_len)
    }
}

/// R152: the intake verdict on a sweep read in passes (R115, mode R):
/// a pass of `calls` at `room` calls an hour takes D, and revoked access
/// can be served for up to D + I + W + L (`bbc.rs` `bound_for`). Within
/// `max_staleness_s` the workspace is in the supported scope whatever its
/// band; over it, the oldest repositories are refused before their next
/// read. Only [`PassCalls::Exact`] reads a plain within; a lower figure is
/// never softened when over; an unknown room is fail closed: treated as
/// over.
pub fn pass_verdict(
    calls: f64,
    known: &PassCalls,
    room: Option<f64>,
    interval_s: u64,
    max_staleness_s: u64,
    page_len: u32,
) -> (String, PassOutcome) {
    let least = if *known == PassCalls::Exact {
        ""
    } else {
        "at least "
    };
    let what = format!(
        "a pass needs {least}{} calls (mode R: one a repository with up to {page_len} \
         readers, 2 ceil(readers / {page_len}) - 1 above, plus each workspace's discovery \
         listing)",
        num(calls)
    );
    let Some(room) = room.filter(|r| *r > 0.0) else {
        return (
            format!(
                "unknown: {what}, but the room the perms bucket leaves it is unknown. Fail \
                 closed: treat it as over the bound until lf_bbc_sweep_over_budget reads 0"
            ),
            PassOutcome::Unknown,
        );
    };
    let d = calls * 3600.0 / room;
    let bound = d + crate::bbc::bound_floor_s(interval_s) as f64;
    let h = |s: f64| num(s / 3600.0);
    let figures = format!(
        "{what}; at {}/h it takes D = {least}{} h, and the revocation bound D + I + W + L is \
         {least}{} h (I {interval_s} s, W {BOUND_W_S} s, L {BOUND_L_S} s) against \
         max_staleness_s {max_staleness_s} s ({} h)",
        num(room),
        h(d),
        h(bound),
        h(max_staleness_s as f64)
    );
    if bound > max_staleness_s as f64 {
        return (
            format!(
                "over the bound: {figures}: the oldest repositories are refused before their \
                 next read (bbc_sweep_pass_over_staleness, lf_bbc_sweep_over_budget). Out of the \
                 supported scope: give the perms role its own account, or split the workspaces \
                 across perms accounts"
            ),
            PassOutcome::Over,
        );
    }
    // R142 final B, NIT-4: a plain within and a conditional one start
    // with distinct words, so neither reads as the other.
    match known {
        PassCalls::Exact => (
            format!(
                "pass: within the bound: {figures}. In the supported scope whatever the band; \
                 after install lf_bbc_sweep_over_budget checks the measured pass"
            ),
            PassOutcome::Within,
        ),
        PassCalls::OnlyIf {
            capped,
            partial,
            unmeasured,
        } => {
            let mut conds = Vec::new();
            let mut todo = Vec::new();
            if *partial {
                conds.push("the listing is complete".to_string());
            }
            if *capped {
                conds.push(format!("no repository has more than {page_len} readers"));
                todo.push(
                    "give each repository's readers (facts [repo.\"<name>\"] readers; \
                     readers_per_repo is a mean) to know",
                );
            }
            if *unmeasured {
                conds.push("the facts are complete (measure with --perm-size)".to_string());
                todo.push("measure every configured workspace with --perm-size to check the facts");
            }
            todo.push("after install lf_bbc_sweep_over_budget decides");
            let todo = todo.join("; ");
            (
                format!(
                    "conditional: within the bound only if {}: {figures}. {}{}",
                    conds.join(" and "),
                    todo[..1].to_ascii_uppercase(),
                    &todo[1..]
                ),
                PassOutcome::OnlyIf,
            )
        }
        PassCalls::Floor(why) => (
            format!(
                "unknown: {figures}; under the bound on that floor, but {why}. Fail closed: \
                 treat it as over the bound until lf_bbc_sweep_over_budget reads 0"
            ),
            PassOutcome::Unknown,
        ),
    }
}

/// R119: the band of one round's sweep of every workspace, `calls` being
/// Σ(2Pᵢ − 1) (the workspaces share the perms bucket, R111 review L1),
/// against `metered_per_hour`, the calls an hour the bucket may spend:
/// - never: more than the bucket holds, so no round can spend it (a round
///   is under an hour and the window slides over an hour), at any
///   interval: the budget stops it, and the workspace is read in passes
///   across rounds (R115, mode R), so the revocation bound decides (R152);
/// - fine: no more than one interval refills (`metered × interval / 3600`),
///   so every round's sweep completes;
/// - intermittent: in between; a single-round sweep completes only when
///   the bucket is full enough at the round's start, so passes span
///   rounds (R115, mode R) and the revocation bound decides.
pub fn sweep_band(calls: u64, metered_per_hour: f64, interval_s: u64) -> SweepBand {
    sweep_band_in(calls, metered_per_hour, 0.0, 0, interval_s)
}

/// R119: [`sweep_band`] with what else spends the bucket. The sweep's room
/// an hour is `metered_per_hour - other_per_hour` ([`other_load`]):
/// never above it; fine only when the round's calls plus `margin` (the
/// worst case of other calls in one round: targeted syncs, a hooks
/// token's check; review M4) fit what one interval gives the sweep.
pub fn sweep_band_in(
    calls: u64,
    metered_per_hour: f64,
    other_per_hour: f64,
    margin: u64,
    interval_s: u64,
) -> SweepBand {
    let room = (metered_per_hour - other_per_hour).max(0.0);
    let c = calls as f64;
    if c > room {
        SweepBand::Never
    } else if (c + margin as f64) * 3600.0 / interval_s.max(1) as f64 <= room {
        SweepBand::Fine
    } else {
        SweepBand::Intermittent
    }
}

/// R119: the band of `workspaces`, failing closed: any workspace of
/// unknown size makes it unknown, unless the known part is already never
/// (more rows only add calls).
pub fn sweep_sizing(
    workspaces: Vec<WorkspaceSize>,
    metered_per_hour: f64,
    interval_s: u64,
) -> SweepSizing {
    let calls = workspaces
        .iter()
        .filter_map(|w| w.calls)
        .fold(0u64, u64::saturating_add)
        .min(SWEEP_CALLS_CAP);
    let mut z = SweepSizing {
        band: SweepBand::Unknown,
        calls,
        metered_per_hour,
        interval_s,
        margin: 0,
        other_per_hour: Some(0.0),
        shared_with_inventory: false,
        budget_stopped: false,
        unknown_floor: 0,
        workspaces,
    };
    z.reband();
    z
}

/// R119 (review M4): the worst case of other calls in one round on the
/// sweep's bucket. [`BBC_TARGETED_MAX`] targeted repo syncs, each one
/// perms page (a repo with more readers than a page holds costs more), and
/// one inventory read each when the inventory shares the bucket; and a
/// hooks token's credential check (`/2.0/user`, the workspace listing,
/// and a lookup and a probe per workspace) when it shares the bucket.
pub fn sweep_margin(shared: bool, hooks_share: bool, workspaces: u64) -> u64 {
    let targeted = BBC_TARGETED_MAX as u64 * if shared { 2 } else { 1 };
    let hooks = if hooks_share { 2 + 2 * workspaces } else { 0 };
    targeted + hooks
}

/// R119: the workspaces after a sweep that did not run to the end: those
/// whose first page it read take that page's `size`; the others keep
/// `prev`'s entry, or are unknown when there is none (review M22).
pub fn first_page_sizes(
    n: usize,
    first: &[(usize, u64)],
    prev: Option<&SweepSizing>,
    page_len: u32,
) -> Vec<WorkspaceSize> {
    (0..n)
        .map(|i| {
            if let Some((_, rows)) = first.iter().find(|(w, _)| *w == i) {
                return WorkspaceSize {
                    workspace: i.to_string(),
                    rows: Some(*rows),
                    source: "sweep",
                    calls: Some(sweep_calls(*rows, page_len)),
                };
            }
            prev.and_then(|p| p.workspaces.get(i).cloned())
                .unwrap_or(WorkspaceSize {
                    workspace: i.to_string(),
                    rows: None,
                    source: "unknown",
                    calls: None,
                })
        })
        .collect()
}

impl SweepSizing {
    /// The worst case of other calls in one round on the sweep's bucket
    /// (review M4): fine needs the sweep's calls plus this to fit.
    pub fn with_margin(mut self, margin: u64) -> Self {
        self.margin = margin;
        self.reband();
        self
    }

    /// What other demand keeps from the sweep an hour ([`other_load`]);
    /// `None` while it is not measured, which makes a fine or
    /// intermittent band unknown (fail closed; never stays never).
    /// `shared`: the inventory spends the sweep's bucket.
    pub fn with_other(mut self, other_per_hour: Option<f64>, shared: bool) -> Self {
        self.other_per_hour = other_per_hour;
        self.shared_with_inventory |= shared;
        self.reband();
        self
    }

    /// R149: the calls the workspaces of unknown size need at the least,
    /// one each for those the sweep reads (every listing reads its first
    /// page, [`sweep_calls`]). Counted toward never only: it can make an
    /// unknown band never (a bucket that cannot give even those calls),
    /// never fine or intermittent.
    pub fn with_unknown_floor(mut self, calls: u64) -> Self {
        self.unknown_floor = calls;
        self.reband();
        self
    }

    /// The calls of a round at the least: the known workspaces' and
    /// [`SweepSizing::with_unknown_floor`]'s.
    pub fn calls_at_least(&self) -> u64 {
        self.calls
            .saturating_add(self.unknown_floor)
            .min(SWEEP_CALLS_CAP)
    }

    /// The budget stopped this round's sweep (review M3): whatever the
    /// sizes say, it did not complete, so it is never fine.
    pub fn stopped_by_budget(mut self) -> Self {
        self.budget_stopped = true;
        self.reband();
        self
    }

    fn reband(&mut self) {
        let b = sweep_band_in(
            self.calls,
            self.metered_per_hour,
            self.other_per_hour.unwrap_or(0.0),
            self.margin,
            self.interval_s,
        );
        let unknown = self.workspaces.iter().any(|w| w.calls.is_none());
        let never_at_least = unknown
            && sweep_band_in(
                self.calls_at_least(),
                self.metered_per_hour,
                self.other_per_hour.unwrap_or(0.0),
                self.margin,
                self.interval_s,
            ) == SweepBand::Never;
        self.band = if b == SweepBand::Never || never_at_least {
            SweepBand::Never
        } else if unknown || self.other_per_hour.is_none() {
            SweepBand::Unknown
        } else if self.budget_stopped && b == SweepBand::Fine {
            SweepBand::Intermittent
        } else {
            b
        };
    }

    /// The calls an hour the sweep can count on.
    pub fn room_per_hour(&self) -> f64 {
        (self.metered_per_hour - self.other_per_hour.unwrap_or(0.0)).max(0.0)
    }

    /// One line for the operator: the band, the figures, what follows.
    pub fn text(&self) -> String {
        let hour = self.room_per_hour();
        let room = hour * self.interval_s.max(1) as f64 / 3600.0;
        let unknown = self.workspaces.iter().filter(|w| w.calls.is_none()).count();
        let at_least = if unknown > 0 { "at least " } else { "" };
        let t = match self.band {
            SweepBand::Fine => format!(
                "fine: {} calls a round, plus a margin of {} for other calls, within the {} \
                 an interval of {} s gives the sweep ({}/h): every round's sweep completes",
                self.calls,
                self.margin,
                num(room),
                self.interval_s,
                num(hour)
            ),
            SweepBand::Intermittent if self.budget_stopped => format!(
                "intermittent: the budget stopped this round's sweep ({} calls a round, {}/h \
                 for the sweep); it completes only when the bucket is full enough at the \
                 round's start, so passes span rounds (R115) and the revocation bound \
                 decides (lf_bbc_sweep_over_budget)",
                self.calls,
                num(hour)
            ),
            SweepBand::Intermittent => format!(
                "intermittent: {} calls a round, plus a margin of {} for other calls, more \
                 than the {} an interval of {} s gives the sweep, but within the {} a round \
                 can spend: a single-round sweep completes only when the bucket is full \
                 enough at the round's start, so passes span rounds (R115) and the \
                 revocation bound decides (lf_bbc_sweep_over_budget)",
                self.calls,
                self.margin,
                num(room),
                self.interval_s,
                num(hour)
            ),
            SweepBand::Never => format!(
                "never: {at_least}{} calls a round, more than the {}/h any round can spend on \
                 the sweep: no single round completes it, so it is read in passes across \
                 rounds (R115, mode R) and the revocation bound decides \
                 (lf_bbc_sweep_over_budget); past max_staleness_s the oldest repositories are \
                 refused. Give the perms role its own account or sweep fewer workspaces on it \
                 to shorten the pass",
                self.calls_at_least(),
                num(hour)
            ),
            SweepBand::Unknown if unknown == 0 => format!(
                "unknown: {} calls a round against {}/h, but the perms token shares its \
                 bucket with the inventory, whose demand is not yet measured (a completed \
                 listing and a whole hour of the budget's record). Fail closed: treat it as \
                 not fine, or give the perms role its own account",
                self.calls,
                num(self.metered_per_hour)
            ),
            SweepBand::Unknown => format!(
                "unknown: {unknown} workspace(s) without a row count; at least {} calls a \
                 round. Fail closed: treat it as not fine until the size is known (a \
                 completed sweep counts it)",
                self.calls
            ),
        };
        match self.other_per_hour {
            Some(o) if o > 0.0 => format!(
                "{t} (the sweep's room is {}/h less {}/h that other calls keep from it{})",
                num(self.metered_per_hour),
                num(o),
                if self.shared_with_inventory {
                    ", the inventory's on this shared bucket"
                } else {
                    ""
                }
            ),
            _ => t,
        }
    }
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// R119: one workspace's measured size.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkspaceSize {
    pub workspace: String,
    /// Rows of the effective-permission listing, when known.
    pub rows: Option<u64>,
    /// `size` (the listing's own count), `counted` (every page given), or
    /// `unknown`.
    pub source: &'static str,
    pub calls: Option<u64>,
}

/// R119: the sweep's size and its band.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SweepSizing {
    pub band: SweepBand,
    /// Σ(2Pᵢ − 1) over the workspaces whose size is known.
    pub calls: u64,
    pub metered_per_hour: f64,
    pub interval_s: u64,
    /// The worst case of other calls in one round on the bucket (review
    /// M4): targeted syncs, and a hooks token's check when it shares it.
    pub margin: u64,
    /// What other demand keeps from the sweep an hour ([`other_load`]);
    /// `None` while not measured.
    pub other_per_hour: Option<f64>,
    /// The perms token shares its account's bucket with the inventory, so
    /// the sweep's room is what the inventory leaves.
    pub shared_with_inventory: bool,
    /// The budget stopped this round's sweep: never fine (review M3).
    pub budget_stopped: bool,
    /// R149: the least calls of the workspaces of unknown size
    /// ([`SweepSizing::with_unknown_floor`]); 0 when not given.
    #[serde(skip_serializing_if = "is_zero")]
    pub unknown_floor: u64,
    pub workspaces: Vec<WorkspaceSize>,
}

/// One workspace's sweep calls an hour (`bbc.rs` `sweep_report`): its
/// listing's calls times sweeps an hour.
pub fn sweep_calls_per_hour(rows: f64, page_len: u32, interval_s: u64) -> f64 {
    listing_calls(rows, page_len) * 3600.0 / interval_s as f64
}

/// Gap S2: the minutes one poll of every repo takes at `cost` calls a
/// poll, with `usable` calls an hour of which `other` go elsewhere.
pub fn full_cycle_minutes(repos: f64, cost: f64, usable: f64, other: f64) -> f64 {
    repos * cost / (usable - other) * 60.0
}

// ------------------------------------------------------------ inputs

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Plan {
    Free,
    Standard,
    Premium,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Facts {
    plan: Option<Plan>,
    paid_users: Option<u32>,
    members: Option<u32>,
    readers_per_repo: Option<f64>,
    inventory_account: Option<String>,
    perms_account: Option<String>,
    hooks_account: Option<String>,
    #[serde(default)]
    repo: BTreeMap<String, RepoFacts>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoFacts {
    readers: Option<u32>,
    changes_per_day: Option<f64>,
    /// Logical bytes of the mirror's blobs (see [`INDEX_PER_BLOB_BYTE`]).
    blob_bytes: Option<u64>,
}

#[derive(Debug)]
struct Repo {
    uuid: String,
    full_name: String,
    private: Option<bool>,
    size: Option<u64>,
    updated: Option<i64>,
    parent: Option<String>,
}

/// What one listing page says about its workspace's listing.
#[derive(Debug)]
struct PageInfo {
    /// The workspace of its first row, lowercase.
    ws: Option<String>,
    /// Its `page` number.
    page: Option<u64>,
    /// Its `size`: the total rows of the listing.
    total: Option<u64>,
    /// Its `next` link: `Some(Some(n))` names page `n`, `Some(None)` a link
    /// without a page number.
    next: Option<Option<u64>>,
}

impl Repo {
    fn ws(&self) -> String {
        self.full_name
            .split_once('/')
            .map(|(w, _)| w.to_ascii_lowercase())
            .unwrap_or_default()
    }
}

/// The page number a `next` link asks for.
fn next_page(link: &str) -> Option<u64> {
    let q = link.split_once('?')?.1;
    q.split('&')
        .find_map(|kv| kv.strip_prefix("page="))
        .and_then(|v| v.parse().ok())
}

/// The listing's repos, deduplicated by uuid, the duplicates' count, and
/// what each page says about completeness. A row without a uuid or
/// `workspace/slug` full name refuses the file, as it fails the adapter's
/// listing; errors name the position only.
fn parse_inventory(bytes: &[u8]) -> Result<(Vec<Repo>, usize, Vec<PageInfo>)> {
    let v: Value = serde_json::from_slice(bytes).map_err(|e| {
        anyhow!(
            "inventory: not JSON (line {}, column {})",
            e.line(),
            e.column()
        )
    })?;
    let pages: Vec<&Value> = match &v {
        Value::Array(a) => a.iter().collect(),
        Value::Object(_) => vec![&v],
        _ => bail!("inventory: expected a listing page or an array of pages"),
    };
    let mut seen = BTreeSet::new();
    let mut dups = 0;
    let mut out = Vec::new();
    let mut infos = Vec::new();
    for (pi, p) in pages.iter().enumerate() {
        let rows = p
            .get("values")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("inventory page {}: no values array", pi + 1))?;
        infos.push(PageInfo {
            ws: rows
                .first()
                .and_then(|r| r.get("full_name"))
                .and_then(Value::as_str)
                .and_then(|f| f.split_once('/'))
                .map(|(w, _)| w.to_ascii_lowercase()),
            page: p.get("page").and_then(Value::as_u64),
            total: p.get("size").and_then(Value::as_u64),
            next: match p.get("next") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_str().and_then(next_page)),
            },
        });
        for (ri, r) in rows.iter().enumerate() {
            let at = || format!("inventory page {} row {}", pi + 1, ri + 1);
            let uuid = r
                .get("uuid")
                .and_then(Value::as_str)
                .and_then(norm_uuid)
                .ok_or_else(|| anyhow!("{}: no valid uuid", at()))?;
            let full_name = r
                .get("full_name")
                .and_then(Value::as_str)
                .filter(|s| {
                    s.split_once('/')
                        .is_some_and(|(w, n)| !w.is_empty() && !n.is_empty())
                })
                .ok_or_else(|| anyhow!("{}: no full_name (workspace/slug)", at()))?
                .to_string();
            let private = match r.get("is_private") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(b)) => Some(*b),
                Some(_) => bail!("{}: is_private is not a boolean", at()),
            };
            let size = match r.get("size") {
                None | Some(Value::Null) => None,
                Some(s) => Some(
                    s.as_u64()
                        .ok_or_else(|| anyhow!("{}: size is not a whole number of bytes", at()))?,
                ),
            };
            let updated = r
                .get("updated_on")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339);
            let parent = r
                .get("parent")
                .and_then(|p| p.get("uuid"))
                .and_then(Value::as_str)
                .and_then(norm_uuid);
            if !seen.insert(uuid.clone()) {
                dups += 1;
                continue;
            }
            out.push(Repo {
                uuid,
                full_name,
                private,
                size,
                updated,
                parent,
            });
        }
    }
    if out.is_empty() {
        bail!("inventory: no repositories");
    }
    Ok((out, dups, infos))
}

/// R119: `--perm-size`, a JSON object keyed by workspace slug, each the
/// first page (or an array of every page) of that workspace's
/// effective-permission listing. In the config's order; a key the config
/// does not have is left out and named.
///
/// The acceptance rule (R152 re-read 4; `estimator.md`, "--perm-size
/// acceptance"), in one place, [`judge_entry`]: a workspace's measurement
/// is exact only when
/// 1. exactly one key of the file names it (keys compared ignoring ASCII
///    case, an exact repeat counted), and no object inside its entry
///    repeats a key;
/// 2. its entry is a page object or a non-empty array of page objects,
///    each page holding only `pagelen`, `page`, `size`, `values`, `next`
///    and `previous`: `pagelen`, `page` and `size` whole numbers (`page`
///    from 1, each page number once), `values` an array no longer than
///    `pagelen`, `next` and `previous` a string or null; in an array of
///    several pages every page has its number (re-read 5 MEDIUM A); a page
///    with a `next` holds exactly `pagelen` values (re-read 5 LOW-2);
/// 3. the pages agree with themselves: every `size` given is the same; with
///    a `size`, the rows the pages show are at most it and a complete
///    listing (page 1 to the page with no `next`, every page present)
///    counts exactly it; without one, the pages are a complete listing.
///
/// Its rows are then `size`, or the complete listing's count. Anything else
/// was supplied but is not exact ([`Inexact`]): disclosed with why, the
/// band unknown, and `sweep_pass` reads it as a disagreement, never as "not
/// measured". Its lower bound is the most the file proves: the rows its
/// pages show, or the least `size` given when that is more; for a
/// workspace named by several keys, the least of theirs, since none is
/// trusted over another.
fn parse_perm_size(bytes: &[u8], configured: &[String], page_len: u32) -> Result<PermSize> {
    let v: Value = serde_json::from_slice(bytes).context("perm-size: not JSON")?;
    if !v.is_object() {
        bail!("perm-size: expected an object keyed by workspace slug");
    }
    // Again, keeping every key and noting repeats (`Value` keeps the last).
    let Entries(entries) = serde_json::from_slice(bytes).context("perm-size: not JSON")?;
    let mut notes = Vec::new();
    // Re-read 5 LOW-1 (design decision): a key that names no
    // configured workspace, compared as the inventory compares them
    // (ASCII case ignored, `Repo::ws`), leaves the file not exactly
    // accounted for. Counted, not quoted: the keys are untrusted text.
    let unmatched = entries
        .iter()
        .filter(|(k, _)| !configured.iter().any(|w| w.eq_ignore_ascii_case(k)))
        .count();
    if unmatched > 0 {
        notes.push(format!(
            "perm-size: {unmatched} key{} of the file name{} no configured workspace (compared \
             ignoring ASCII case, as the inventory is): left out of the sizes, and the file is \
             not exactly accounted for, so sweep_pass is unknown",
            if unmatched == 1 { "" } else { "s" },
            if unmatched == 1 { "s" } else { "" },
        ));
    }
    let mut out = Vec::new();
    let mut inexact = BTreeMap::new();
    for w in configured {
        let named: Vec<&(String, Strict)> = entries
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(w))
            .collect();
        let judged = match named.as_slice() {
            [] => {
                notes.push(format!(
                    "perm-size: workspace {w:?} is not in the file: unknown"
                ));
                None
            }
            [(_, e)] => Some(judge_entry(e)),
            many => {
                let keys: Vec<&str> = many.iter().map(|(k, _)| k.as_str()).collect();
                Some(Judged::Inexact(Inexact {
                    lower: many
                        .iter()
                        .map(|(_, e)| judge_entry(e).lower())
                        .min()
                        .unwrap_or(0),
                    why: format!(
                        "it is named by {} keys that repeat or differ only in letter case \
                         ({keys:?})",
                        many.len()
                    ),
                }))
            }
        };
        let (rows, source) = match judged {
            Some(Judged::Exact { rows, source }) => (Some(rows), source),
            Some(Judged::Inexact(x)) => {
                notes.push(format!(
                    "perm-size: workspace {w:?} gives no exact row count ({}): unknown, at least \
                     {} rows; sweep_pass reads it as a disagreement",
                    x.why, x.lower
                ));
                inexact.insert(w.to_ascii_lowercase(), x);
                (None, "unknown")
            }
            None => (None, "unknown"),
        };
        out.push(WorkspaceSize {
            workspace: w.clone(),
            rows,
            source,
            calls: rows.map(|r| sweep_calls(r, page_len)),
        });
    }
    Ok((out, notes, inexact, unmatched))
}

/// [`parse_perm_size`]'s answer: the sizes, the notes, the entries given
/// without an exact count, and how many keys name no configured workspace.
type PermSize = (
    Vec<WorkspaceSize>,
    Vec<String>,
    BTreeMap<String, Inexact>,
    usize,
);

/// R152 re-read 3: a `--perm-size` entry given that yields no exact row
/// count: why, and the rows it does count (a lower bound).
#[derive(Debug, Clone, PartialEq)]
struct Inexact {
    lower: u64,
    why: String,
}

/// One `--perm-size` entry under the acceptance rule.
#[derive(Debug, Clone, PartialEq)]
enum Judged {
    Exact { rows: u64, source: &'static str },
    Inexact(Inexact),
}

impl Judged {
    fn lower(&self) -> u64 {
        match self {
            Judged::Exact { rows, .. } => *rows,
            Judged::Inexact(x) => x.lower,
        }
    }
}

/// The fields a listing page may hold ([`parse_perm_size`], rule 2).
const PAGE_FIELDS: [&str; 6] = ["pagelen", "page", "size", "values", "next", "previous"];

/// [`parse_perm_size`]'s acceptance rule for one key's entry.
fn judge_entry(e: &Strict) -> Judged {
    let pages: Vec<&Value> = match &e.value {
        Value::Array(a) => a.iter().collect(),
        p => vec![p],
    };
    let seen = rows_seen(&pages);
    let sizes: BTreeSet<u64> = pages
        .iter()
        .filter_map(|p| p.get("size").and_then(Value::as_u64))
        .collect();
    // The most the file proves, whatever else is wrong with it.
    let lower = seen.max(sizes.first().copied().unwrap_or(0));
    let not = |why: String| Judged::Inexact(Inexact { lower, why });
    if e.repeats {
        return not("an object in it repeats a key".into());
    }
    if pages.is_empty() {
        return not("it has no page".into());
    }
    let mut numbers = BTreeSet::new();
    for p in &pages {
        if let Some(why) = page_shape(p) {
            return not(why);
        }
        if let Some(n) = p.get("page").and_then(Value::as_u64)
            && !numbers.insert(n)
        {
            return not(format!("its page {n} is given more than once"));
        }
    }
    // Re-read 5 MEDIUM A: unnumbered pages may repeat each other, so the
    // rows they show are only the most on one of them; an array of several
    // pages numbers each.
    if pages.len() > 1 && pages.iter().any(|p| p.get("page").is_none()) {
        return not("a page of several has no number".into());
    }
    // Re-read 6 MEDIUM B: several pages are one listing at one page
    // length, so every page says it, they agree, and every page but the
    // last (by number) holds exactly that many values. A page cut short
    // with its own pagelen dropped or lowered would otherwise undercount.
    if pages.len() > 1 {
        let lens: BTreeSet<Option<u64>> = pages
            .iter()
            .map(|p| p.get("pagelen").and_then(Value::as_u64))
            .collect();
        let l = match lens.iter().copied().collect::<Vec<_>>().as_slice() {
            [Some(0)] => return not("its pagelen is 0".into()),
            [Some(l)] => *l,
            _ if lens.contains(&None) => {
                return not("a page of several has no pagelen".into());
            }
            _ => {
                let lens: Vec<u64> = lens.into_iter().flatten().collect();
                return not(format!("its pages disagree on pagelen ({lens:?})"));
            }
        };
        let number = |p: &Value| p.get("page").and_then(Value::as_u64).unwrap_or(0);
        let last = pages.iter().map(|p| number(p)).max().unwrap_or(0);
        let len = |p: &Value| {
            p.get("values")
                .and_then(Value::as_array)
                .map_or(0, |a| a.len() as u64)
        };
        if let Some(p) = pages.iter().find(|p| number(p) < last && len(p) != l) {
            return not(format!(
                "its page {} is not the last but holds {} values, not its pagelen {l}",
                number(p),
                len(p)
            ));
        }
    }
    // Re-read 5 LOW-2: a page with a `next` is full; a shorter one was
    // truncated, and a listing counted through it undercounts.
    if let Some(n) = pages.iter().find_map(|p| short_page(p)) {
        return not(format!(
            "its page {n} has a next but fewer values than its pagelen"
        ));
    }
    if sizes.len() > 1 {
        return not(format!("its pages disagree on size ({sizes:?})"));
    }
    let counted = counted_rows(&pages);
    match (sizes.first().copied(), counted) {
        (Some(s), _) if seen > s => not(format!("its pages show {seen} rows against size {s}")),
        (Some(s), Some(c)) if c != s => not(format!(
            "its complete listing counts {c} rows against size {s}"
        )),
        (Some(s), _) => Judged::Exact {
            rows: s,
            source: "size",
        },
        (None, Some(c)) => Judged::Exact {
            rows: c,
            source: "counted",
        },
        (None, None) => not("it has no size and not every page of its listing".into()),
    }
}

/// A page with a `next` and a `pagelen` holding fewer values than
/// `pagelen`: its number (or 0 when it has none), else `None`.
fn short_page(p: &Value) -> Option<u64> {
    let has_next = p.get("next").is_some_and(|x| !x.is_null());
    let len = p
        .get("values")
        .and_then(Value::as_array)
        .map_or(0, |a| a.len() as u64);
    let l = p.get("pagelen").and_then(Value::as_u64)?;
    (has_next && len < l).then(|| p.get("page").and_then(Value::as_u64).unwrap_or(0))
}

/// Why a page is not of the shape rule 2 allows, if it is not.
fn page_shape(p: &Value) -> Option<String> {
    let Value::Object(m) = p else {
        return Some("it holds something that is not a page".into());
    };
    let whole = |k: &str| m.get(k).is_none_or(|v| v.as_u64().is_some());
    let link = |k: &str| m.get(k).is_none_or(|v| v.is_string() || v.is_null());
    if let Some(k) = m.keys().find(|k| !PAGE_FIELDS.contains(&k.as_str())) {
        return Some(format!(
            "a page has the field {k:?}, which no listing page has"
        ));
    }
    if let Some(k) = ["pagelen", "size"].into_iter().find(|k| !whole(k)) {
        return Some(format!("a page's {k} is {}, not a whole number", m[k]));
    }
    if m.get("page")
        .is_some_and(|v| v.as_u64().is_none_or(|n| n == 0))
    {
        return Some(format!(
            "a page's number is {}, not a whole number from 1",
            m["page"]
        ));
    }
    if let Some(k) = ["next", "previous"].into_iter().find(|k| !link(k)) {
        return Some(format!("a page's {k} is not a link"));
    }
    match (m.get("values"), m.get("pagelen").and_then(Value::as_u64)) {
        (Some(v), _) if !v.is_array() => Some("a page's values is not an array".into()),
        (Some(Value::Array(a)), Some(l)) if a.len() as u64 > l => Some(format!(
            "a page holds {} values, more than its pagelen {l}",
            a.len()
        )),
        _ => None,
    }
}

/// A JSON value with whether any object in it repeats a key, which
/// serde_json's `Value` hides (it keeps the last).
struct Strict {
    value: Value,
    repeats: bool,
}

/// The `--perm-size` object's entries, every key in the file's order, a
/// repeated key kept each time.
struct Entries(Vec<(String, Strict)>);

impl<'de> serde::Deserialize<'de> for Entries {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Entries;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object keyed by workspace slug")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Entries, A::Error> {
                let mut out = Vec::new();
                while let Some((k, v)) = a.next_entry::<String, Strict>()? {
                    out.push((k, v));
                }
                Ok(Entries(out))
            }
        }
        d.deserialize_map(V)
    }
}

impl<'de> serde::Deserialize<'de> for Strict {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        fn leaf<E>(value: Value) -> std::result::Result<Strict, E> {
            Ok(Strict {
                value,
                repeats: false,
            })
        }
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Strict;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, b: bool) -> std::result::Result<Strict, E> {
                leaf(Value::Bool(b))
            }
            fn visit_i64<E>(self, n: i64) -> std::result::Result<Strict, E> {
                leaf(n.into())
            }
            fn visit_u64<E>(self, n: u64) -> std::result::Result<Strict, E> {
                leaf(n.into())
            }
            fn visit_f64<E>(self, n: f64) -> std::result::Result<Strict, E> {
                leaf(n.into())
            }
            fn visit_str<E>(self, s: &str) -> std::result::Result<Strict, E> {
                leaf(s.into())
            }
            fn visit_string<E>(self, s: String) -> std::result::Result<Strict, E> {
                leaf(s.into())
            }
            fn visit_unit<E>(self) -> std::result::Result<Strict, E> {
                leaf(Value::Null)
            }
            fn visit_none<E>(self) -> std::result::Result<Strict, E> {
                leaf(Value::Null)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Strict, A::Error> {
                let (mut out, mut repeats) = (Vec::new(), false);
                while let Some(s) = a.next_element::<Strict>()? {
                    repeats |= s.repeats;
                    out.push(s.value);
                }
                Ok(Strict {
                    value: Value::Array(out),
                    repeats,
                })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Strict, A::Error> {
                let (mut out, mut repeats) = (serde_json::Map::new(), false);
                while let Some((k, s)) = a.next_entry::<String, Strict>()? {
                    repeats |= s.repeats;
                    repeats |= out.insert(k, s.value).is_some();
                }
                Ok(Strict {
                    value: Value::Object(out),
                    repeats,
                })
            }
        }
        d.deserialize_any(V)
    }
}

/// The rows the pages show at least: each numbered page's rows once (the
/// most, when a number repeats), or the most on one unnumbered page.
fn rows_seen(pages: &[&Value]) -> u64 {
    let len = |p: &Value| {
        p.get("values")
            .and_then(Value::as_array)
            .map_or(0, |a| a.len() as u64)
    };
    let mut by_page: BTreeMap<u64, u64> = BTreeMap::new();
    let mut unnumbered = 0;
    for p in pages {
        match p.get("page").and_then(Value::as_u64) {
            Some(n) => {
                let e = by_page.entry(n).or_default();
                *e = (*e).max(len(p));
            }
            None => unnumbered = unnumbered.max(len(p)),
        }
    }
    by_page
        .values()
        .fold(0u64, |a, b| a.saturating_add(*b))
        .max(unnumbered)
}

/// The rows of a complete listing: pages 1 to n each once, every page but
/// the last with a `next`, the last without; `None` otherwise.
fn counted_rows(pages: &[&Value]) -> Option<u64> {
    let mut by_page: BTreeMap<u64, &Value> = BTreeMap::new();
    for p in pages {
        let n = p.get("page").and_then(Value::as_u64)?;
        if by_page.insert(n, p).is_some() {
            return None;
        }
    }
    let last = *by_page.keys().next_back()?;
    if by_page.keys().copied().ne(1..=last) {
        return None;
    }
    let mut rows = 0u64;
    for (n, p) in &by_page {
        let has_next = p.get("next").is_some_and(|x| !x.is_null());
        if has_next != (*n < last) {
            return None;
        }
        rows += p.get("values")?.as_array()?.len() as u64;
    }
    Some(rows)
}

/// The configured workspaces whose listing is partial, each with its gap.
fn listing_gaps(repos: &[Repo], infos: &[PageInfo], configured: &[String]) -> Vec<String> {
    let mut gaps = Vec::new();
    for w in configured {
        let w = w.to_ascii_lowercase();
        let seen = repos.iter().filter(|r| r.ws() == w).count() as u64;
        let pages: Vec<&PageInfo> = infos
            .iter()
            .filter(|p| p.ws.as_deref() == Some(w.as_str()))
            .collect();
        let have: BTreeSet<u64> = pages.iter().filter_map(|p| p.page).collect();
        let total = pages.iter().filter_map(|p| p.total).max();
        let unfollowed = pages.iter().any(|p| match p.next {
            None => false,
            Some(Some(n)) => !have.contains(&n),
            Some(None) => true,
        });
        if seen == 0 {
            gaps.push(format!("workspace {w}: no rows in the listing"));
        } else if let Some(t) = total.filter(|t| *t > seen) {
            gaps.push(format!("workspace {w}: {seen} of {t} rows"));
        } else if unfollowed {
            gaps.push(format!(
                "workspace {w}: {seen} rows, and a next page not in the file"
            ));
        }
    }
    gaps
}

fn parse_facts(text: Option<&str>) -> Result<Facts> {
    let Some(t) = text else {
        return Ok(Facts::default());
    };
    let f: Facts = parse_toml(t).context("facts")?;
    let bad = |v: f64| !(v.is_finite() && v >= 0.0);
    if f.readers_per_repo.is_some_and(bad) {
        bail!("facts: readers_per_repo must be a number >= 0");
    }
    if f.repo.values().any(|r| r.changes_per_day.is_some_and(bad)) {
        bail!("facts: changes_per_day must be a number >= 0");
    }
    Ok(f)
}

/// Ref changes an hour (low, central, high) **[I]**: the facts' rate, or a
/// range from the age of `updated_on` (a listing has no rate).
/// `None`: no rate and no `updated_on`, the activity is unknown.
fn activity(
    changes_per_day: Option<f64>,
    updated: Option<i64>,
    now: UnixMillis,
) -> Option<(f64, f64, f64)> {
    if let Some(c) = changes_per_day {
        return Some((c / 24.0, c / 24.0, c / 24.0));
    }
    const DAY: i64 = 86_400_000;
    Some(match updated.map(|u| now.0 - u) {
        None => return None,
        Some(a) if a <= DAY => (1.0 / 24.0, 0.25, 2.0),
        Some(a) if a <= 7 * DAY => (1.0 / 168.0, 1.0 / 24.0, 0.25),
        Some(a) if a <= 30 * DAY => (0.0, 1.0 / 168.0, 1.0 / 24.0),
        Some(_) => (0.0, 0.0, 1.0 / 168.0),
    })
}

// ------------------------------------------------------------ estimate

struct Lines(Vec<Line>);

impl Lines {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        id: &'static str,
        label: &'static str,
        unit: &'static str,
        value: Range,
        tag: Tag,
        source: &'static str,
        narrowed_by: &'static str,
        note: Option<String>,
    ) -> Range {
        self.0.push(Line {
            id,
            label,
            unit,
            value,
            tag,
            source,
            narrowed_by,
            note,
        });
        value
    }
}

fn pick_host<'a>(c: &'a Config, id: Option<&str>) -> Result<&'a HostConfig> {
    let bbc: Vec<&HostConfig> = c.hosts.iter().filter(|h| h.kind == "bbc").collect();
    match id {
        Some(id) => bbc
            .into_iter()
            .find(|h| h.id == id)
            .ok_or_else(|| anyhow!("the config has no Bitbucket Cloud host {id:?}")),
        None => match bbc.as_slice() {
            [h] => Ok(h),
            [] => bail!(
                "the config has no Bitbucket Cloud host (kind = \"bbc\"); the estimate covers only \
                 Bitbucket Cloud"
            ),
            _ => bail!(
                "the config has {} Bitbucket Cloud hosts: name one with --host",
                bbc.len()
            ),
        },
    }
}

/// Run the estimate. Reads nothing but `i` and the host's policy file.
pub fn estimate(i: &Inputs<'_>) -> Result<Report> {
    let c = i.config;
    let h = pick_host(c, i.host)?;
    let b = h
        .bbc
        .as_ref()
        .ok_or_else(|| anyhow!("host {}: no [host.bbc] table", h.id))?;
    let facts = parse_facts(i.facts)?;
    let (listed, duplicates, infos) = parse_inventory(i.inventory)?;
    let configured: BTreeSet<String> = b
        .workspaces
        .iter()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    let (repos, excluded): (Vec<Repo>, Vec<Repo>) = listed
        .into_iter()
        .partition(|r| configured.contains(&r.ws()));
    if repos.is_empty() {
        bail!(
            "inventory: no rows of a configured workspace ({} rows of other workspaces)",
            excluded.len()
        );
    }
    let gaps = listing_gaps(&repos, &infos, &b.workspaces);
    let partial = !gaps.is_empty();
    // A fleet-wide sum of a partial listing is only its known part.
    let fleet = |r: Range| if partial { r.at_least() } else { r };
    let policy = h.policy()?;
    let host_id = HostId::new(h.id.clone()).map_err(|e| anyhow!("host id: {e}"))?;

    let mut defaults = Vec::new();
    let mut disclosures = Vec::new();
    let mut verdicts = Vec::new();
    let mut lines = Lines(Vec::new());

    // ---- inputs
    let n = repos.len() as f64;
    let is_private = |r: &Repo| r.private.unwrap_or(true);
    let workspaces: BTreeSet<&str> = repos
        .iter()
        .filter_map(|r| r.full_name.split_once('/').map(|(w, _)| w))
        .collect();
    let mut inputs = InputSummary {
        repos: repos.len(),
        private: repos.iter().filter(|r| is_private(r)).count(),
        private_unknown: repos.iter().filter(|r| r.private.is_none()).count(),
        workspaces: workspaces.len(),
        without_size: repos.iter().filter(|r| r.size.is_none()).count(),
        without_updated_on: repos.iter().filter(|r| r.updated.is_none()).count(),
        duplicates,
        over_cap: 0,
        excluded: excluded.len(),
        partial,
    };
    if partial {
        disclosures.push(format!(
            "listing incomplete ({}): every fleet-wide figure is 'at least' its known part; save \
             every page of each configured workspace",
            gaps.join("; ")
        ));
    }
    if !excluded.is_empty() {
        disclosures.push(format!(
            "{} repos of workspaces not configured (host.bbc.workspaces) are left out: the \
             daemon never syncs them",
            excluded.len()
        ));
    }
    let unknown_facts: Vec<&String> = facts
        .repo
        .keys()
        .filter(|k| !repos.iter().any(|r| &r.full_name == *k))
        .collect();
    if !unknown_facts.is_empty() {
        disclosures.push(format!(
            "the facts name {} repos the inventory does not list; they are ignored in the \
             figures, and sweep_pass reads unknown on those of a configured workspace",
            unknown_facts.len()
        ));
    }
    if inputs.private_unknown > 0 {
        disclosures.push(format!(
            "{} repos have no is_private; counted as private (the sweep covers them)",
            inputs.private_unknown
        ));
    }
    if duplicates > 0 {
        disclosures.push(format!(
            "{duplicates} rows were listed twice (overlapping pages); counted once"
        ));
    }

    // ---- disk
    let caps_apply = ref_caps_apply(HostKind::Bbc);
    let mut mirrors = Range::ZERO;
    let mut index = Range::ZERO;
    let mut over_cap_bytes = 0u64;
    let mut all_refs = 0usize;
    let mut by_blobs = 0usize;
    let mut index_unknown = 0usize;
    for r in &repos {
        let meta = RepoMeta {
            key: RepoKey::new(
                host_id.clone(),
                HostRepoId::new(r.uuid.clone()).map_err(|e| anyhow!("repo uuid: {e}"))?,
            ),
            repo_id: format!("{}/{}", h.id, r.full_name),
            clone_url: String::new(),
            default_branch: None,
            visibility: if is_private(r) {
                Visibility::Private
            } else {
                Visibility::Public
            },
            archived: false,
            disabled: false,
            fork_of: match &r.parent {
                Some(p) => Some(RepoKey::new(
                    host_id.clone(),
                    HostRepoId::new(p.clone()).map_err(|e| anyhow!("parent uuid: {e}"))?,
                )),
                None => None,
            },
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: r.updated.map(UnixMillis),
        };
        let p = policy.select(&meta);
        let capped = caps_apply && p.max_refs.is_some_and(|m| m <= CAPPED_REFS);
        if !capped {
            all_refs += 1;
        }
        let blobs = facts.repo.get(&r.full_name).and_then(|x| x.blob_bytes);
        let cap = mirror_cap(p.max_mirror_bytes, DEFAULT_MAX_MIRROR_BYTES);
        if let Some(size) = r.size {
            let m = size.min(cap) as f64 / GIB;
            mirrors = mirrors.add(Range::new(m, m, m * MIRROR_SIZE_MARGIN));
            if size > cap {
                inputs.over_cap += 1;
                over_cap_bytes += size;
                continue;
            }
        }
        if !capped && let Some(b) = blobs {
            // The logical size is the better predictor (R97).
            let g = b as f64 / GIB;
            by_blobs += 1;
            index = index.add(Range::new(
                g * INDEX_PER_BLOB_BYTE.0,
                g * INDEX_PER_BLOB_BYTE.1,
                g * INDEX_PER_BLOB_BYTE.2,
            ));
            continue;
        }
        let Some(size) = r.size else {
            index_unknown += 1;
            continue;
        };
        let s = size as f64 / GIB;
        index = index.add(if capped {
            Range::new(
                s * INDEX_RATIO_CAPPED.0,
                s * INDEX_RATIO_CAPPED.1,
                s * INDEX_RATIO_CAPPED.2,
            )
        } else {
            Range {
                low: s * INDEX_RATIO_ALL_REFS,
                central: None,
                high: None,
            }
        });
    }
    if index_unknown > 0 {
        index = index.at_least();
    }
    let index = fleet(index);
    if inputs.without_size > 0 {
        mirrors = mirrors.at_least();
        disclosures.push(format!(
            "disk unknown for {} repo{} (no size in the listing): the disk and git figures are \
             'at least'",
            inputs.without_size,
            if inputs.without_size == 1 { "" } else { "s" }
        ));
    }
    let mirrors = fleet(mirrors);
    if inputs.over_cap > 0 {
        disclosures.push(format!(
            "{} repos ({} GiB listed) are over their mirror cap: quarantined at the cap and never \
             indexed (counted at the cap in mirrors, not in the index)",
            inputs.over_cap,
            num(over_cap_bytes as f64 / GIB)
        ));
    }
    let floor = c
        .index
        .as_ref()
        .and_then(|x| x.disk_floor_gb)
        .unwrap_or(DEFAULT_DISK_FLOOR_GB) as f64;
    lines.push(
        "disk.mirrors",
        "mirrors",
        "GiB",
        mirrors,
        Tag::I,
        "sum of the listing's size",
        "a measured mirror fetch (listing size against fetched bytes)",
        None,
    );
    let from_mirrors = all_refs - by_blobs;
    let index_note = (all_refs > 0).then(|| {
        format!(
            "{all_refs} repos keep every branch and tag (no max_refs <= {CAPPED_REFS}); {by_blobs} \
             estimated from blob_bytes, {from_mirrors} from mirror bytes at least 0.5x, with no \
             upper bound: the index stores unique indexable blobs raw, the mirrors are \
             delta-packed (R97: T1-refs averaged 10.3x; its blobs compress up to 67x a repo)"
        )
    });
    if from_mirrors > 0 {
        defaults.push(format!(
            "blob_bytes: not given for {from_mirrors} repos that keep every branch and tag; their \
             index is 0.5x to 10.3x their mirrors"
        ));
    }
    lines.push(
        "disk.index",
        "index",
        "GiB",
        index,
        Tag::I,
        "operator-guide 6.1 ratios; T1-refs (R95 du, R97)",
        "blob_bytes in the facts, a capped policy or a measured build",
        index_note,
    );
    lines.push(
        "disk.reserve",
        "compaction reserve",
        "GiB",
        index,
        Tag::I,
        "operator-guide 6.2 (a second index)",
        "the index term",
        None,
    );
    lines.push(
        "disk.headroom",
        "headroom (10 % of mirrors)",
        "GiB",
        mirrors.scale(0.1),
        Tag::I,
        "operator-guide 6.2",
        "the mirror term",
        None,
    );
    lines.push(
        "disk.floor",
        "disk floor",
        "GiB",
        Range::exact(floor),
        Tag::D,
        "[index] disk_floor_gb",
        "the config",
        None,
    );
    let disk_total = mirrors
        .scale(1.1)
        .add(index.scale(2.0))
        .add(Range::exact(floor));
    lines.push(
        "disk.total",
        "total",
        "GiB",
        disk_total,
        Tag::I,
        "operator-guide 6.2 formula",
        "the index ratio and a measured mirror fetch",
        None,
    );

    // ---- identities, limits, accounts (the daemon's buckets after R87
    // and R96: the adapter's `default_buckets` and `note_account`)
    let perms_id = h.sync_identity.as_ref();
    let inv_id = b.inventory_identity.as_ref().or(perms_id);
    let hooks_id = b.hooks_identity.as_ref();
    let inv_access = inv_id.is_some_and(|x| x.cred_kind == "access_token");
    let same_secret = match (b.inventory_identity.as_ref(), perms_id) {
        (None, _) => true,
        (Some(x), Some(p)) => x.secret == p.secret,
        (Some(_), None) => false,
    };
    let labels = (
        facts.inventory_account.as_deref(),
        facts.perms_account.as_deref(),
    );
    let same_label = |a: Option<&str>, b: Option<&str>| a.is_some() && a == b;
    // A hooks token on the perms account, by secret or by label (R96).
    let hooks_on_perms = hooks_id.is_some_and(|hk| {
        perms_id.is_some_and(|p| p.secret == hk.secret)
            || same_label(facts.hooks_account.as_deref(), labels.1)
    });
    // Two API tokens of one account: merged into the inventory's bucket
    // after the first credential check (R96). An access token is its own
    // account.
    let label_merged = !same_secret && !inv_access && same_label(labels.0, labels.1);
    let shared = same_secret || label_merged;
    let raised = b.perms_rest_per_hour.filter(|l| *l > REST_PER_HOUR);
    let perms_limit = if hooks_on_perms {
        REST_PER_HOUR
    } else {
        b.perms_rest_per_hour.unwrap_or(REST_PER_HOUR)
    };
    let inv_limit = if inv_access {
        b.scaled_rest_per_hour.unwrap_or(REST_PER_HOUR)
    } else if same_secret {
        // One token for both roles: never above 1000/h (R87, R78 L4).
        b.perms_rest_per_hour
            .map_or(REST_PER_HOUR, |l| l.min(REST_PER_HOUR))
    } else {
        REST_PER_HOUR
    };
    if let Some(l) = raised {
        if same_secret {
            disclosures.push(format!(
                "perms_rest_per_hour = {l:.0} is not applied: one token holds both roles, and its \
                 listings and repo reads keep the bucket at the documented {REST_PER_HOUR:.0}/h \
                 (R87)"
            ));
        } else if hooks_on_perms {
            disclosures.push(format!(
                "perms_rest_per_hour = {l:.0} is not applied: the hooks token is on the perms \
                 account, so its bucket is the documented {REST_PER_HOUR:.0}/h (R96)"
            ));
        }
    }
    let vendor_scaled = match (facts.plan, facts.paid_users) {
        (Some(Plan::Standard | Plan::Premium), Some(u)) if u >= SCALED_MIN_USERS => Some(
            (REST_PER_HOUR + SCALED_PER_USER * f64::from(u - SCALED_MIN_USERS))
                .min(SCALED_REST_PER_HOUR),
        ),
        (Some(_), _) => Some(REST_PER_HOUR),
        (None, _) => None,
    };
    match vendor_scaled {
        None => defaults.push(
            "plan: not given; the inventory limit is the config's (1000/h unless an access token \
             has scaled_rest_per_hour), not checked against a plan"
                .to_string(),
        ),
        Some(v) => {
            if inv_access && b.scaled_rest_per_hour.is_some_and(|s| s > v) {
                disclosures.push(format!(
                    "scaled_rest_per_hour = {:.0} is above the {v:.0}/h the plan allows [V]: \
                     expect 429s; set it to {v:.0}",
                    inv_limit
                ));
            } else if v > REST_PER_HOUR && !(inv_access && b.scaled_rest_per_hour.is_some()) {
                disclosures.push(format!(
                    "the plan allows a scaled {v:.0}/h for a workspace access token [V]: an \
                     access-token inventory_identity with scaled_rest_per_hour = {v:.0} would \
                     shorten the first sync"
                ));
            }
        }
    }
    if same_secret {
        if let (Some(a), Some(p)) = labels
            && a != p
        {
            disclosures.push(
                "the config uses one secret for both roles, so they are one account; the facts' \
                 two account labels are ignored"
                    .to_string(),
            );
        }
    } else if inv_access && same_label(labels.0, labels.1) {
        disclosures.push(
            "the inventory is a workspace access token, its own account: the same account label \
             for both roles is ignored"
                .to_string(),
        );
    } else if label_merged {
        disclosures.push(format!(
            "both roles are on one account: Bitbucket counts one {REST_PER_HOUR:.0}/h for it. The \
             daemon merges the two tokens into the inventory's {REST_PER_HOUR:.0}/h bucket after \
             its first credential check (R96); before that check (the first round's listing and \
             fetches) it meters each token at 80 % of its own limit, so together they may draw up \
             to 1.6x the allowance. The figures add both demands into one"
        ));
    } else if labels.0.is_none() || labels.1.is_none() {
        defaults.push(
            "accounts: inventory_account and perms_account not given; two accounts assumed (the \
             template's two tokens)"
                .to_string(),
        );
    }

    // ---- the sweep
    let page_len = b.page_len.unwrap_or_else(|| BbcConfig::default().page_len);
    let sweep_s = c.perms.repo_sweep_interval_s.max(1);
    let user_s = c.perms.user_sync_interval_s.max(1);
    let readers = |r: &Repo| facts.repo.get(&r.full_name).and_then(|x| x.readers);
    let estimable = repos.iter().filter(|r| is_private(r)).all(|r| {
        readers(r).is_some() || facts.readers_per_repo.is_some() || facts.members.is_some()
    });
    if facts.members.is_none() {
        defaults.push(
            "members: not given; the sweep is not estimable unless readers are given".to_string(),
        );
    }
    if facts.readers_per_repo.is_none() {
        defaults.push(
            "readers: readers_per_repo not given; private repos x members, the upper bound"
                .to_string(),
        );
    }
    let mut sweep_per_hour: Option<Range> = None;
    // R152: whether the sweep can outgrow a round (so it is read in passes
    // and the revocation bound decides), and the room an hour the pass has.
    let mut pass_wanted = false;
    // R142 final B, NIT-4: for the gate when no `sweep_pass` is given.
    let mut sweep_fits = false;
    let mut pass_outcome: Option<PassOutcome> = None;
    if !estimable {
        verdicts.push(Verdict {
            id: "sweep",
            text: "not estimable: members not given (nor readers for every private repo)"
                .to_string(),
        });
    } else {
        let mut rows = Range::ZERO;
        // Each workspace's sweep is its own listing (R111: 2P - 1 calls).
        let mut ws_rows: BTreeMap<String, Range> = BTreeMap::new();
        for r in &repos {
            let per = readers(r).map(f64::from);
            let rpr = facts.readers_per_repo;
            let members = facts.members.map(f64::from);
            let low = if is_private(r) {
                per.or(rpr).unwrap_or(1.0)
            } else {
                0.0
            };
            let central = if is_private(r) {
                per.or(rpr).or(members).unwrap_or(1.0)
            } else {
                0.0
            };
            let high = per.or(members);
            let one = Range {
                low,
                central: Some(central),
                high,
            };
            rows = rows.add(one);
            let w = ws_rows.entry(r.ws()).or_insert(Range::ZERO);
            *w = w.add(one);
        }
        let rows = fleet(rows);
        let calls = fleet(ws_rows.values().fold(Range::ZERO, |acc, w| {
            acc.add(w.map(|e| listing_calls(e, page_len)))
        }));
        lines.push(
            "sweep.rows",
            "effective rows E",
            "rows",
            rows,
            Tag::I,
            "facts: members, readers (p7-scm 21.4)",
            "the live sweep measurement",
            Some("the high counts every repo, public ones too, at members readers".to_string()),
        );
        let pages = calls;
        lines.push(
            "sweep.pages",
            "calls per sweep",
            "calls",
            pages,
            Tag::I,
            "2 ceil(E / page_len) - 1 a workspace (R111's re-read of each page)",
            "the live sweep measurement",
            None,
        );
        let per_hour = calls.map(|k| k * 3600.0 / sweep_s as f64);
        lines.push(
            "sweep.calls_per_hour",
            "sweep calls an hour",
            "calls/h",
            per_hour,
            Tag::I,
            "calls x 3600 / repo_sweep_interval_s (bbc.rs sweep_report)",
            "E",
            None,
        );
        lines.push(
            "sweep.minutes",
            "time per sweep",
            "min",
            Range {
                low: pages.low * PAGE_LATENCY_S.0 / 60.0,
                central: pages.central.map(|p| p * PAGE_LATENCY_S.1 / 60.0),
                high: pages.high.map(|p| p * PAGE_LATENCY_S.2 / 60.0),
            },
            Tag::I,
            "calls x 0.2 to 1 s a call",
            "the live sweep measurement",
            None,
        );
        let mean = rows.central.unwrap_or(rows.low) / (inputs.private.max(1) as f64);
        let targeted = BBC_TARGETED_MAX as f64 * (1.0 + listing_calls(mean, page_len)) * 3600.0
            / sweep_s as f64;
        lines.push(
            "sweep.targeted_worst",
            "targeted repo syncs, worst case",
            "calls/h",
            fleet(Range::new(0.0, 0.0, targeted)),
            Tag::I,
            "BBC_TARGETED_MAX per round, 1 + (2 ceil(rows / page_len) - 1) calls each",
            "how often repos change visibility",
            None,
        );
        sweep_per_hour = Some(per_hour);
    }

    // ---- polls and the inventory's REST
    let sc = schedule_config(&c.sync);
    let mut polls = Range::ZERO;
    let mut fetches = Range::ZERO;
    let mut poll_rest = Range::ZERO;
    let mut no_rate = 0usize;
    let mut no_activity = 0usize;
    for r in &repos {
        let cpd = facts.repo.get(&r.full_name).and_then(|x| x.changes_per_day);
        if cpd.is_none() {
            no_rate += 1;
        }
        let one = |lambda: f64| {
            let interval = sc.base_interval(lambda);
            let p = 3600.0 / interval;
            let f = lambda.min(p);
            // R83 §3.5: a repo whose poll interval is at most
            // `confirm_lag_max_s` minus the listing interval is always
            // confirmed by a listing; a slower one forces G at its polls.
            let quiet = if interval + sweep_s.min(user_s) as f64 <= c.sync.confirm_lag_max_s as f64
            {
                BBC_POLL_COST.idle_poll
            } else {
                BBC_POLL_COST.forced_idle_poll
            };
            (
                p,
                f,
                p * f64::from(quiet) + f * f64::from(BBC_POLL_COST.fetching_poll - quiet),
            )
        };
        let Some((l, m, hi)) = activity(cpd, r.updated, i.now) else {
            // Unknown activity: at least an idle repo's polls.
            let a = one(0.0);
            no_activity += 1;
            polls = polls.add(Range::exact(a.0).at_least());
            fetches = fetches.add(Range::exact(a.1).at_least());
            poll_rest = poll_rest.add(Range::exact(a.2).at_least());
            continue;
        };
        let (a, bb, cc) = (one(l), one(m), one(hi));
        polls = polls.add(Range::new(a.0, bb.0, cc.0));
        fetches = fetches.add(Range::new(a.1, bb.1, cc.1));
        poll_rest = poll_rest.add(Range::new(a.2, bb.2, cc.2));
    }
    if no_activity > 0 {
        disclosures.push(format!(
            "{no_activity} repos have neither updated_on nor changes_per_day: their activity is \
             unknown, so the poll figures are 'at least'"
        ));
    }
    let polls = fleet(polls);
    let fetches = fleet(fetches);
    let poll_rest = fleet(poll_rest);
    if no_rate > 0 {
        defaults.push(format!(
            "changes_per_day: not given for {no_rate} repos; their activity is a range from the \
             age of updated_on [I]"
        ));
    }
    // The daemon pages each workspace's listing on its own.
    let mut per_ws: BTreeMap<String, usize> = BTreeMap::new();
    for r in &repos {
        *per_ws.entry(r.ws()).or_default() += 1;
    }
    let listing_pages: f64 = per_ws
        .values()
        .map(|k| listing_calls(*k as f64, page_len))
        .sum();
    let listings_per_hour = 3600.0 / sweep_s.min(user_s) as f64;
    let listings = fleet(Range::exact(listing_pages * listings_per_hour));
    lines.push(
        "polls.per_hour",
        "polls an hour",
        "polls/h",
        polls,
        Tag::I,
        "12 sqrt(lambda + 0.001) a repo (schedule.rs)",
        "facts: changes_per_day",
        None,
    );
    lines.push(
        "polls.fetches_per_hour",
        "fetching polls an hour",
        "fetches/h",
        fetches,
        Tag::I,
        "one fetch a change",
        "facts: changes_per_day",
        None,
    );
    lines.push(
        "rest.inventory.listings",
        "inventory: listings",
        "calls/h",
        listings,
        Tag::D,
        "2 ceil(repos / page_len) - 1 a workspace (R111), at each sweep or user sync",
        "the config",
        None,
    );
    lines.push(
        "rest.inventory.polls",
        "inventory: polls and post-fetch reads",
        "calls/h",
        poll_rest,
        Tag::I,
        "BBC_POLL_COST (pinned to a replayed reconcile); a quiet poll is 0, or 1 (forced G) slower than confirm_lag_max_s minus the listing interval",
        "facts: changes_per_day; R83",
        None,
    );
    let inv_total = lines.push(
        "rest.inventory.total",
        "inventory: total",
        "calls/h",
        listings.add(poll_rest),
        Tag::I,
        "listings + polls",
        "facts: changes_per_day",
        None,
    );
    let sweep_or_unknown = sweep_per_hour.unwrap_or(Range::ZERO.at_least());
    let inv_metered = TARGET * inv_limit;
    // What else draws on the inventory's bucket: the listings, and the
    // sweep when one account holds both roles.
    let inv_other = if shared {
        listings.add(sweep_or_unknown)
    } else {
        listings
    };
    let mean_cost = |p: f64, r: f64| if p > 0.0 { r / p } else { 1.0 };
    let cycle = |cost: f64, other: Option<f64>| {
        other
            .filter(|o| *o < inv_metered)
            .map(|o| full_cycle_minutes(n, cost, inv_metered, o))
    };
    let cycle_r = Range {
        low: cycle(mean_cost(polls.low, poll_rest.low), Some(inv_other.low))
            .unwrap_or(f64::INFINITY),
        central: both(polls.central, poll_rest.central, mean_cost)
            .and_then(|k| cycle(k, inv_other.central)),
        high: both(polls.high, poll_rest.high, mean_cost).and_then(|k| cycle(k, inv_other.high)),
    };
    lines.push(
        "polls.full_cycle",
        "one poll of every repo",
        "min",
        cycle_r,
        Tag::I,
        "S2: repos x calls a poll / (80 % of the limit - listings)",
        "a scaled token; R83",
        None,
    );
    let inv_demand = if shared {
        inv_total.add(sweep_or_unknown)
    } else {
        inv_total
    };
    verdicts.push(Verdict {
        id: "polls",
        text: match inv_demand.central {
            Some(d) if d <= inv_metered => format!(
                "within budget: {} of {inv_metered:.0} calls/h; the scheduler's own intervals hold",
                num(d)
            ),
            Some(d) => format!(
                "over budget {}x: the scheduler stretches poll intervals, so freshness is the full \
                 cycle above, not the activity's intervals",
                num(d / inv_metered)
            ),
            None if inv_demand.low > inv_metered => format!(
                "over budget, at least {}x: the scheduler stretches poll intervals",
                num(inv_demand.low / inv_metered)
            ),
            None => format!(
                "unknown: at least {} of {inv_metered:.0} calls/h, the rest is unknown (see the \
                 disclosures); it may not fit",
                num(inv_demand.low)
            ),
        },
    });

    // ---- the sweep's verdict
    let perms_metered = TARGET * if shared { inv_limit } else { perms_limit };
    let perms_budget_left = if shared {
        inv_total.central.map(|d| perms_metered - d)
    } else {
        Some(perms_metered)
    };
    // The room the sweep has: the perms bucket, less what other demand
    // keeps from it. On a shared account that is the inventory's high
    // figure plus the reserves of the tiers it spends on (Hot and WarmCold
    // polls, Meta listings since R112), which the budget keeps from the
    // sweep while they run: the most it can keep, as the daemon counts it
    // (R119 review M2, H1, round 2 L1). No high figure: unknown (fail
    // closed; never stays never). R152 (review LOW-1): the pass's room is
    // this one, measured or not.
    let reserves: f64 = [Tier::Hot, Tier::WarmCold, Tier::Meta]
        .into_iter()
        .map(|t| (t.default_share() * perms_metered + 1e-9).floor())
        .sum();
    let other = if shared {
        inv_total.high.map(|h| h + reserves)
    } else {
        Some(0.0)
    };
    // R152 re-read 4 L2 (design decision): the pass is judged at the
    // documented limit at most. A configured perms_rest_per_hour above it
    // is unmeasured for the permission endpoint (bbc-multi-round-sweep.md,
    // [U], R73 stage 2), so a plain within never rests on it. Re-read 5
    // LOW-3 (design decision): whether the pass is judged at all is
    // decided at this rate too, so a raised rate never hides `sweep_pass`,
    // and the disclosure is given wherever the clamp applies.
    let pass_metered = perms_metered.min(TARGET * REST_PER_HOUR);
    let pass_room = other.map(|o| (pass_metered - o).max(0.0));
    if perms_metered > pass_metered {
        disclosures.push(format!(
            "sweep_pass: perms_rest_per_hour = {} is above the documented {}/h, and the \
             permission endpoint's real limit is unmeasured [U] (R73 stage 2): the pass is \
             judged at {}/h, and whether the sweep may outgrow a round (so the pass is \
             judged) is decided at that rate too, so a plain within rests on the documented \
             limit only",
            num(perms_metered / TARGET),
            num(REST_PER_HOUR),
            num(pass_metered)
        ));
    }
    if let Some(per_hour) = sweep_per_hour {
        // Known: both the sweep and what is left for it are estimates, not
        // only lower bounds.
        let known = per_hour.central.is_some() && perms_budget_left.is_some();
        let c_h = per_hour.central.unwrap_or(per_hour.low);
        let allowance = if shared { inv_limit } else { perms_limit };
        let left = perms_budget_left.unwrap_or(perms_metered - inv_total.low);
        let pages_c = c_h * sweep_s as f64 / 3600.0;
        let needed_s = (pages_c * 3600.0 / left.max(1.0)).ceil();
        // R111: a round spends at most the metered limit, so a sweep that
        // needs more is stopped by the budget in every round, at any
        // interval. R115: the workspace is then read in passes across
        // rounds (mode R), so the revocation bound decides (`sweep_pass`,
        // R152), not this band.
        let never = pages_c > left;
        // R152 re-read NIT-1: `left` is the inventory's central figure,
        // but the pass's room is what its high figure and the reserves
        // leave; so on a shared account, or when the figures are only
        // lower bounds, the pass's verdict is given too.
        // Re-read 5 LOW-3: the same at the clamped rate (the room it
        // leaves on the perms role's own account; a shared account is
        // never above it).
        let pass_left = left.min(pass_metered);
        pass_wanted = never || c_h > left || c_h > pass_left || !known || shared;
        let remedy = if never {
            format!(
                "one sweep needs about {pages_c:.0} calls, more than a round can spend ({left:.0}): \
                 no single round completes it, so it is read in passes across rounds (R115, \
                 mode R) and the revocation bound decides (see sweep_pass)"
            )
        } else {
            format!("A repo_sweep_interval_s of at least {needed_s:.0} s fits.")
        };
        let consequence = if SWEEP_METERED {
            format!(
                "the sweep is metered (R78): a round waits up to {} s for room, then stops; \
                 the workspace is then read in passes across rounds (R115), and past \
                 max_staleness_s ({} s) a repository not read again is refused. {remedy}",
                PERM_ROUND_WAIT_MAX.as_secs(),
                c.perms.max_staleness_s
            )
        } else {
            format!(
                "the sweep is not metered (B4): it draws 429s, evidence ages, and past \
                 max_staleness_s ({} s) every repo is refused. {remedy}",
                c.perms.max_staleness_s
            )
        };
        let at_least = if known { "" } else { "at least " };
        sweep_fits = !never && known && c_h <= left;
        verdicts.push(Verdict {
            id: "sweep",
            text: if never {
                format!(
                    "never in one round: {at_least}{} calls/h; {consequence}",
                    num(c_h)
                )
            } else if !known && c_h <= left {
                format!(
                    "unknown: at least {} calls/h against at most {} left on the perms account; \
                     the rest is unknown (see the disclosures)",
                    num(c_h),
                    num(left)
                )
            } else if c_h <= left {
                format!(
                    "fits: {} of {} calls/h left on the perms account (80 % of {allowance:.0})",
                    num(c_h),
                    num(left)
                )
            } else if c_h <= allowance {
                format!(
                    "over the 80 % target: {at_least}{} calls/h against {} metered; \
                     {consequence}",
                    num(c_h),
                    num(left)
                )
            } else {
                format!(
                    "over the allowance: {at_least}{} calls/h against {allowance:.0}; \
                     {consequence}",
                    num(c_h)
                )
            },
        });
    }

    // ---- R119: the sweep's measured size
    let mut perm_inexact: BTreeMap<String, Inexact> = BTreeMap::new();
    let mut perm_unmatched = 0usize;
    let sweep_size = match i.perm_size {
        None => {
            verdicts.push(Verdict {
                id: "sweep_size",
                text: "not measured: give --perm-size, the first page of each workspace's \
                       effective-permission listing (sizing check; operator guide \
                       2.2.3)"
                    .to_string(),
            });
            None
        }
        Some(bytes) => {
            let (ws, notes, inexact, unmatched) = parse_perm_size(bytes, &b.workspaces, page_len)?;
            perm_unmatched = unmatched;
            disclosures.extend(notes);
            // The room: `other` above (the inventory's high figure plus
            // the reserves on a shared account).
            let margin = sweep_margin(shared, hooks_on_perms, b.workspaces.len() as u64);
            // R152 re-read 4: an entry without an exact count is unknown
            // to the band, but the rows it shows still count toward never.
            let floor = inexact
                .values()
                .map(|x| sweep_calls(x.lower, page_len))
                .fold(0u64, u64::saturating_add);
            // Re-read 5 LOW-3: the band at the clamped rate, for whether
            // the pass is judged.
            let clamped = sweep_sizing(ws.clone(), pass_metered, sweep_s)
                .with_margin(margin)
                .with_other(other, shared)
                .with_unknown_floor(floor);
            pass_wanted |= clamped.band != SweepBand::Fine;
            let z = sweep_sizing(ws, perms_metered, sweep_s)
                .with_margin(margin)
                .with_other(other, shared)
                .with_unknown_floor(floor);
            perm_inexact = inexact;
            if shared {
                disclosures.push(match (other, inv_total.high) {
                    (Some(o), Some(h)) => format!(
                        "sweep_size: the inventory shares the perms account, so the sweep's \
                         room is {}/h less {}/h: the inventory's high figure ({}/h) and the \
                         reserves of its polls and listings ({}), which the budget keeps from the sweep while \
                         polls run",
                        num(perms_metered),
                        num(o),
                        num(h),
                        num(reserves)
                    ),
                    _ => "sweep_size: the inventory shares the perms account and its demand \
                          has no upper figure, so the room left for the sweep is unknown"
                        .to_string(),
                });
            }
            let calls = Range::exact(z.calls as f64);
            lines.push(
                "sweep.measured_calls",
                "calls per sweep round, measured",
                "calls",
                if z.workspaces.iter().any(|w| w.calls.is_none()) {
                    calls.at_least()
                } else {
                    calls
                },
                Tag::M,
                "perm-size: sum of 2 ceil(rows / page_len) - 1 over the workspaces",
                "a completed sweep's pages (bbc_sweep_sizing)",
                None,
            );
            verdicts.push(Verdict {
                id: "sweep_size",
                text: z.text(),
            });
            Some(z)
        }
    };

    // ---- R152: the pass's revocation bound decides, not the band
    if let Some(z) = &sweep_size
        && z.band != SweepBand::Fine
    {
        pass_wanted = true;
    }
    // Review LOW-2: the intake gate reads this verdict, so it is never absent
    // while the sweep may outgrow a round: neither estimable nor measured
    // is such a case.
    if !estimable && sweep_size.is_none() {
        pass_wanted = true;
    }
    // Re-read 5 LOW-1: a file not exactly accounted for gives the pass's
    // verdict (unknown), whatever the band.
    if perm_unmatched > 0 {
        pass_wanted = true;
    }
    if pass_wanted {
        // Mode R: one listing of each repository's readers, plus each
        // workspace's discovery listing (R115 design §5). Exact only from
        // a repository's own readers (review MEDIUM-1): `readers_per_repo`
        // is a mean, and 2 ceil(r / page_len) - 1 is not convex, so the
        // mean gives the linear floor max(1, 2 mean / page_len - 1), and a
        // repository with no figure one call (its listing's first page).
        let mut from_mean = false;
        let mut no_figure = false;
        let mut mean_over = false;
        // Per workspace (lowercase): its repositories, their facts and its
        // measured rows, for the plain-within rule.
        let mut ws_pass: BTreeMap<String, WsPass> = BTreeMap::new();
        for r in &repos {
            let e = ws_pass.entry(r.ws()).or_default();
            e.repos += 1;
            e.facts_calls += match (readers(r), facts.readers_per_repo) {
                (Some(x), _) => {
                    e.exact_rows += u64::from(x);
                    e.exact_max = e.exact_max.max(u64::from(x));
                    listing_calls(f64::from(x), page_len)
                }
                (None, Some(m)) => {
                    from_mean = true;
                    mean_over |= m > f64::from(page_len);
                    e.other += 1;
                    (2.0 * m / f64::from(page_len) - 1.0).max(1.0)
                }
                (None, None) => {
                    no_figure = true;
                    e.other += 1;
                    1.0
                }
            };
        }
        // Review MEDIUM-2: the measured listing (R119) is each workspace's
        // readers summed, measured; every configured workspace it gives
        // rows for is checked, listed or not.
        for w in sweep_size.iter().flat_map(|z| &z.workspaces) {
            if let Some(rows) = w.rows {
                ws_pass
                    .entry(w.workspace.to_ascii_lowercase())
                    .or_default()
                    .rows = Some(rows);
            }
        }
        // Re-read 3 MEDIUM-1: an entry given without an exact count
        // disagrees, and its lower bound floors the pass.
        for (ws, x) in &perm_inexact {
            let e = ws_pass.entry(ws.clone()).or_default();
            e.rows = None;
            e.inexact = Some(x.why.clone());
            e.lower = x.lower;
        }
        for name in facts.repo.keys() {
            let ws = name
                .split_once('/')
                .map(|(w, _)| w.to_ascii_lowercase())
                .unwrap_or_default();
            if configured.contains(&ws) && !repos.iter().any(|r| &r.full_name == name) {
                ws_pass.entry(ws).or_default().unlisted += 1;
            }
        }
        let mut disagree = false;
        let mut calls = 0.0;
        for (ws, w) in &ws_pass {
            let why = w.disagreement(facts.readers_per_repo, facts.members, page_len);
            if let Some(why) = &why {
                disagree = true;
                disclosures.push(format!("sweep_pass: workspace {ws}: {why}"));
            }
            calls += w.calls(why.is_none(), page_len);
        }
        // Re-read 3 LOW-2: a plain within needs every configured
        // workspace's rows measured (an exact count), to check the facts.
        let measured = configured
            .iter()
            .all(|w| ws_pass.get(w).is_some_and(|p| p.rows.is_some()));
        let known = plain_within_rule(
            perm_unmatched,
            mean_over,
            disagree,
            estimable,
            !(from_mean || no_figure),
            partial,
            measured,
            page_len,
        );
        let (text, outcome) = pass_verdict(
            calls,
            &known,
            pass_room,
            sweep_s,
            c.max_staleness_s(&h.id),
            page_len,
        );
        pass_outcome = Some(outcome);
        verdicts.push(Verdict {
            id: "sweep_pass",
            text,
        });
    }

    // ---- accounts
    let verdict_of = |d: &Range, metered: f64| match d.central {
        Some(x) if x <= metered => "within the metered budget".to_string(),
        Some(x) => format!("over the metered budget {}x", num(x / metered)),
        None => format!("at least {} calls/h; the rest is unknown", num(d.low)),
    };
    let label = |l: Option<&str>, role: &str| l.unwrap_or(role).to_string();
    let accounts = if shared {
        vec![Account {
            label: label(labels.0.or(labels.1), "inventory+perms"),
            role: "inventory+perms",
            limit_per_hour: inv_limit,
            metered_per_hour: TARGET * inv_limit,
            demand: inv_demand,
            verdict: verdict_of(&inv_demand, TARGET * inv_limit),
        }]
    } else {
        vec![
            Account {
                label: label(labels.0, "inventory"),
                role: "inventory",
                limit_per_hour: inv_limit,
                metered_per_hour: inv_metered,
                demand: inv_total,
                verdict: verdict_of(&inv_total, inv_metered),
            },
            Account {
                label: label(labels.1, "perms"),
                role: "perms",
                limit_per_hour: perms_limit,
                metered_per_hour: TARGET * perms_limit,
                demand: sweep_or_unknown,
                verdict: verdict_of(&sweep_or_unknown, TARGET * perms_limit),
            },
        ]
    };

    // ---- first sync
    let slots = f64::from(GIT_CONCURRENCY_SLOTS);
    let git_h = Range {
        low: mirrors.low * 1024.0 / (STREAM_MIB_S.2 * slots) / 3600.0,
        central: mirrors
            .central
            .map(|m| m * 1024.0 / (STREAM_MIB_S.1 * slots) / 3600.0),
        high: mirrors
            .high
            .map(|m| m * 1024.0 / (STREAM_MIB_S.0 * slots) / 3600.0),
    };
    lines.push(
        "first_sync.git_hours",
        "git bound",
        "h",
        git_h,
        Tag::I,
        "mirrors / (3.7 MiB/s x 4 git slots), T1's mirror run",
        "a measured fetch from your network",
        Some("fsckObjects is on and was off in T1's run: the central is optimistic".to_string()),
    );
    let first_calls = n * f64::from(BBC_POLL_COST.first_fetch);
    let rest_hours =
        |other: f64| (other < inv_metered).then(|| first_calls / (inv_metered - other));
    let rest_h = fleet(Range {
        low: rest_hours(inv_other.low).unwrap_or(f64::INFINITY),
        central: inv_other.central.and_then(rest_hours),
        high: inv_other.high.and_then(rest_hours),
    });
    lines.push(
        "first_sync.rest_hours",
        "REST bound",
        "h",
        rest_h,
        Tag::D,
        "repos x 2 GetRepo / (80 % of the limit - listings)",
        "a scaled inventory token",
        None,
    );
    let first_gen =
        ((inv_metered - listing_pages) / f64::from(BBC_POLL_COST.first_fetch)).clamp(0.0, n) / n
            * 100.0;
    lines.push(
        "first_sync.first_generation",
        "repos in the first index (at most)",
        "%",
        Range::exact(first_gen),
        Tag::D,
        "the first drain stops at the budget (driver.rs Deferred)",
        "a scaled inventory token",
        Some(
            "an upper bound: tier reserves are ignored; the rest arrive in later ticks, \
             disclosed as not fetched yet"
                .to_string(),
        ),
    );
    let build_h = Range {
        low: index.low * 1024.0 / BUILD_MIB_S_DEV / 3600.0,
        central: index.central.map(|x| x * 1024.0 / BUILD_MIB_S_DEV / 3600.0),
        high: index.high.map(|x| x * 1024.0 / BUILD_MIB_S_VM / 3600.0),
    };
    lines.push(
        "first_sync.index_hours",
        "index build",
        "h",
        build_h,
        Tag::I,
        "index / T1's build rate (12-core dev machine; 16-vCPU cloud VM for the high)",
        "the index ratio",
        None,
    );
    let first_total = git_h.max(rest_h).add(build_h);
    lines.push(
        "first_sync.total_hours",
        "first sync",
        "h",
        first_total,
        Tag::I,
        "max(git, REST) + index build",
        "the bounds above",
        None,
    );
    let (g, r) = (
        git_h.central.unwrap_or(git_h.low),
        rest_h.central.unwrap_or(rest_h.low),
    );
    let bounds = if first_total.central.is_none() {
        " (lower bounds: see the disclosures)"
    } else {
        ""
    };
    verdicts.push(Verdict {
        id: "first_sync",
        text: format!("{}{bounds}", if r >= g {
            format!(
                "REST-bound ({} h against git's {} h): a scaled inventory token moves it; at most \
                 {}% of the repos are in the first index",
                num(r),
                num(g),
                num(first_gen)
            )
        } else {
            format!(
                "git-bound ({} h against REST's {} h): network throughput moves it",
                num(g),
                num(r)
            )
        }),
    });

    // ---- RAM
    lines.push(
        "ram.minimum",
        "minimum",
        "GiB",
        index.map(|x| RAM_BASE_GIB + IDX_SHARE * x),
        Tag::I,
        "operator-guide 6.2: build budget + 2 GB + lanternfish.idx",
        "the index ratio",
        None,
    );

    let mut top: Vec<TopRepo> = repos
        .iter()
        .filter_map(|r| {
            r.size.map(|s| TopRepo {
                full_name: r.full_name.clone(),
                size_gib: s as f64 / GIB,
            })
        })
        .collect();
    top.sort_by(|a, b| b.size_gib.total_cmp(&a.size_gib));
    top.truncate(i.top);

    let size_fine = sweep_size
        .as_ref()
        .is_some_and(|z| z.band == SweepBand::Fine);
    let gate = Gate::of(pass_outcome, sweep_fits, size_fine);
    Ok(Report {
        host: h.id.clone(),
        inputs,
        lines: lines.0,
        accounts,
        verdicts,
        defaults,
        disclosures,
        top,
        sweep_size,
        content: None,
        footer: FOOTER.to_vec(),
        gate,
    })
}

// ------------------------------------------- content, from the mirrors

/// The index's content, measured from fetched mirrors: the second
/// estimate, once a mirror exists. [`estimate`] above works from a
/// listing before any fetch and stays as it is.
///
/// It counts what `content.bin` will hold: every unique blob of the kept
/// refs' tip trees that the content rules index, at its logical size.
/// Blobs only in history, symlinks, submodules, unsupported modes,
/// non-UTF-8 paths, files over the cap, binaries (a NUL byte in the first
/// 8 KiB), LFS pointers and files excluded by the operator's globs add
/// nothing. `lanternfish.idx` (the postings and catalog) is not included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MirrorContent {
    pub repos: u64,
    /// Kept refs walked.
    pub refs: u64,
    /// Files listed in those refs' tip trees (an occurrence per ref).
    pub files: u64,
    /// Unique blobs whose content is indexed.
    pub unique_blobs: u64,
    /// Their logical bytes: the predicted size of `content.bin`.
    pub content_bytes: u64,
    /// The content cap the rules apply.
    pub max_content_bytes: u64,
    /// The binary probe: a NUL byte in this many leading bytes.
    pub binary_probe_len: usize,
    /// Operator globs (`always_index_content`, `never_index_content`) apply.
    pub globs: bool,
    /// Files not content-indexed, by reason (per occurrence).
    pub skipped: BTreeMap<&'static str, u64>,
}

impl MirrorContent {
    /// The estimate as text, saying what it counts.
    pub fn text(&self) -> String {
        let mut o = String::new();
        let _ = writeln!(
            o,
            "index content (content.bin): {} bytes ({:.3} GiB) [M], {} unique blobs",
            self.content_bytes,
            self.content_bytes as f64 / GIB,
            self.unique_blobs
        );
        let _ = writeln!(
            o,
            "  counts: unique blobs of the kept refs' tip trees ({} refs in {} repos, {} files), \
             regular files only, at most {} bytes each, without a NUL byte in the first {} \
             bytes, LFS pointers left out{}",
            self.refs,
            self.repos,
            self.files,
            self.max_content_bytes,
            self.binary_probe_len,
            if self.globs {
                ", the operator's content globs applied"
            } else {
                ""
            }
        );
        let _ = writeln!(
            o,
            "  not counted: blobs only in history, lanternfish.idx (postings and catalog), the \
             mirrors, the compaction reserve"
        );
        if !self.skipped.is_empty() {
            let parts: Vec<String> = self
                .skipped
                .iter()
                .map(|(r, n)| format!("{r} {n}"))
                .collect();
            let _ = writeln!(o, "  files left out: {}", parts.join(", "));
        }
        o
    }
}

/// [`MirrorContent`] of `manifest` (the kept refs, their mirrors) under
/// `rules` (the configured content rules). Reads the mirrors with
/// read-only git and writes nothing. A missing blob or unreadable mirror
/// is an error, never a smaller figure.
pub fn mirror_content(
    manifest: &lanternfish_core::Manifest,
    rules: &lanternfish_core::SkipRules,
) -> Result<MirrorContent> {
    // The walk the index build itself runs (`lanternfish_index` builds on
    // `walk_manifest_with_trees`, whose entries and stats are these): the
    // same occurrences, the same verdicts, each indexed blob's content
    // counted once. So the figure is `content.bin` by construction, not a
    // copy of the rules that could drift from them.
    let stats = lanternfish_core::walk_manifest(manifest, rules, |_| Ok(()))
        .context("walking the kept refs' tip trees in the mirrors")?;
    let spec = rules.spec();
    Ok(MirrorContent {
        repos: stats.repos,
        refs: stats.refs,
        files: stats.occurrences,
        unique_blobs: stats.unique_blobs,
        content_bytes: stats.content_bytes,
        max_content_bytes: spec.max_content_bytes,
        binary_probe_len: spec.binary_probe_len,
        globs: rules.has_globs(),
        skipped: stats
            .skipped
            .into_iter()
            .map(|(r, n)| (r.as_str(), n))
            .collect(),
    })
}

#[cfg(test)]
mod perm_size_tests {
    use super::*;

    /// Pages 1..=n of `per` values each (`pagelen` 100), page n without a
    /// `next`, each with `size` when given, as JSON text.
    fn pages(n: u64, per: usize, size: Option<&str>) -> String {
        let all: Vec<String> = (1..=n)
            .map(|pg| {
                let mut p = format!(
                    "\"pagelen\": 100, \"page\": {pg}, \"values\": {:?}",
                    vec![0; per]
                );
                if let Some(s) = size {
                    p.push_str(&format!(", \"size\": {s}"));
                }
                if pg < n {
                    p.push_str(&format!(", \"next\": \"https://x.test/?page={}\"", pg + 1));
                }
                format!("{{{p}}}")
            })
            .collect();
        format!("[{}]", all.join(", "))
    }

    /// The acceptance rule (`parse_perm_size`'s doc comment, estimator.md
    /// "--perm-size acceptance") as a table: each file, and what workspace
    /// `acme` gets: `Ok(rows)` exact, or `Err(lower)` supplied but not
    /// exact, with that lower bound.
    #[test]
    fn the_acceptance_rule() {
        let p1 = |size: &str| {
            format!(
                "{{\"pagelen\": 1, \"page\": 1, \"values\": [0], \"size\": {size}, \"next\": \"https://x.test/?page=2\"}}"
            )
        };
        let table: Vec<(&str, String, std::result::Result<u64, u64>)> = vec![
            // Exact.
            ("size", format!("{{\"acme\": {}}}", p1("40200")), Ok(40_200)),
            ("size alone", r#"{"acme": {"size": 40200}}"#.into(), Ok(40_200)),
            ("complete, no size", format!("{{\"acme\": {}}}", pages(3, 100, None)), Ok(300)),
            ("complete, size agrees", format!("{{\"acme\": {}}}", pages(3, 100, Some("300"))), Ok(300)),
            ("previous is a link", r#"{"acme": {"size": 5, "previous": null, "page": 1, "values": [0], "next": "n"}}"#.into(), Ok(5)),
            // N1: keys.
            ("repeated key", format!("{{\"acme\": {}, \"acme\": {}}}", p1("100000"), p1("40200")), Err(40_200)),
            ("repeated key, other order", format!("{{\"acme\": {}, \"acme\": {}}}", p1("40200"), p1("100000")), Err(40_200)),
            ("keys differing in case", format!("{{\"acme\": {}, \"ACME\": {}}}", p1("40200"), p1("100000")), Err(40_200)),
            ("a page repeats size", r#"{"acme": {"page": 1, "values": [0], "size": 100000, "size": 40200, "next": "n"}}"#.into(), Err(40_200)),
            ("a value repeats a key", r#"{"acme": {"page": 1, "values": [{"a": 1, "a": 2}], "size": 9, "next": "n"}}"#.into(), Err(9)),
            // N2: size refuted by the pages.
            ("rows above size", format!("{{\"acme\": {}}}", pages(5, 100, Some("300"))), Err(500)),
            ("complete count below size", format!("{{\"acme\": {}}}", pages(3, 100, Some("400"))), Err(400)),
            ("one value, size 0", r#"{"acme": {"page": 1, "values": [0], "size": 0}}"#.into(), Err(1)),
            // L1: wrong types, even on a complete listing.
            ("float size", format!("{{\"acme\": {}}}", pages(3, 100, Some("300.0"))), Err(300)),
            ("string size", format!("{{\"acme\": {}}}", pages(3, 100, Some("\"300\""))), Err(300)),
            ("negative size", format!("{{\"acme\": {}}}", pages(3, 100, Some("-1"))), Err(300)),
            ("null size", format!("{{\"acme\": {}}}", pages(3, 100, Some("null"))), Err(300)),
            ("page number 0", r#"{"acme": {"page": 0, "values": [], "size": 5}}"#.into(), Err(5)),
            ("page number a string", r#"{"acme": {"page": "1", "values": [], "size": 5}}"#.into(), Err(5)),
            ("values not an array", r#"{"acme": {"page": 1, "values": 7, "size": 5}}"#.into(), Err(5)),
            ("next not a link", r#"{"acme": {"page": 1, "values": [], "size": 5, "next": 2}}"#.into(), Err(5)),
            ("more values than pagelen", r#"{"acme": {"pagelen": 1, "page": 1, "values": [0, 0], "size": 5}}"#.into(), Err(5)),
            // Unknown fields: not exact (decision: only a listing page's own fields).
            ("unknown field Size", r#"{"acme": {"page": 1, "values": [0], "Size": 100000}}"#.into(), Err(1)),
            // Other shapes.
            ("sizes disagree", r#"{"acme": [{"page": 1, "values": [], "size": 5, "next": "n"}, {"page": 2, "values": [], "size": 7}]}"#.into(), Err(5)),
            ("a page twice", r#"{"acme": [{"page": 1, "values": [0], "size": 1}, {"page": 1, "values": [0], "size": 1}]}"#.into(), Err(1)),
            ("no size, short", format!("{{\"acme\": {}}}", p1("null").replace(", \"size\": null", "")), Err(1)),
            ("no page", r#"{"acme": []}"#.into(), Err(0)),
            ("a number", r#"{"acme": 40200}"#.into(), Err(0)),
            ("null", r#"{"acme": null}"#.into(), Err(0)),
            ("nested array", format!("{{\"acme\": [[{}]]}}", p1("40200")), Err(0)),
            // Re-read 5 MEDIUM A: an array of several pages numbers every page.
            ("one unnumbered page in an array", r#"{"acme": [{"values": [0], "size": 5}]}"#.into(), Ok(5)),
            ("two unnumbered pages", r#"{"acme": [{"values": [0], "size": 5, "next": "n"}, {"values": [0], "size": 5}]}"#.into(), Err(5)),
            ("page 1, then an unnumbered page", r#"{"acme": [{"page": 1, "values": [0], "size": 5, "next": "n"}, {"values": [0], "size": 5}]}"#.into(), Err(5)),
            ("unnumbered pages above size", r#"{"acme": [{"values": [0, 0], "size": 3, "next": "n"}, {"values": [0, 0], "size": 3}]}"#.into(), Err(3)),
            // Re-read 5 LOW-2: a page with a next is a full page.
            ("a short middle page", format!("{{\"acme\": {}}}", pages(3, 100, None).replacen(&format!("\"page\": 2, \"values\": {:?}", vec![0; 100]), "\"page\": 2, \"values\": [0]", 1)), Err(201)),
            ("a short middle page, size agrees", format!("{{\"acme\": {}}}", pages(3, 100, Some("201")).replacen(&format!("\"page\": 2, \"values\": {:?}", vec![0; 100]), "\"page\": 2, \"values\": [0]", 1)), Err(201)),
            // Re-read 6 MEDIUM B: in an array of several pages every page has one
            // pagelen, and every page but the last holds exactly that many values.
            ("a short middle page without pagelen", format!("{{\"acme\": {}}}", pages(3, 100, None).replacen(&format!("\"pagelen\": 100, \"page\": 2, \"values\": {:?}", vec![0; 100]), "\"page\": 2, \"values\": [0]", 1)), Err(201)),
            ("a short middle page at its own pagelen", format!("{{\"acme\": {}}}", pages(3, 100, None).replacen(&format!("\"pagelen\": 100, \"page\": 2, \"values\": {:?}", vec![0; 100]), "\"pagelen\": 1, \"page\": 2, \"values\": [0]", 1)), Err(201)),
            ("no page has pagelen, a short middle page", format!("{{\"acme\": {}}}", pages(3, 100, None).replace("\"pagelen\": 100, ", "").replacen(&format!("\"page\": 2, \"values\": {:?}", vec![0; 100]), "\"page\": 2, \"values\": [0]", 1)), Err(201)),
            ("no page has pagelen, every page full", format!("{{\"acme\": {}}}", pages(3, 100, None).replace("\"pagelen\": 100, ", "")), Err(300)),
            ("one page lacks pagelen", format!("{{\"acme\": {}}}", pages(3, 100, None).replacen("\"pagelen\": 100, \"page\": 3", "\"page\": 3", 1)), Err(300)),
            ("pages disagree on pagelen", format!("{{\"acme\": {}}}", pages(3, 100, None).replacen("\"pagelen\": 100, \"page\": 3", "\"pagelen\": 200, \"page\": 3", 1)), Err(300)),
            ("pagelen 0", r#"{"acme": [{"pagelen": 0, "page": 1, "values": [], "next": "n"}, {"pagelen": 0, "page": 2, "values": []}]}"#.into(), Err(0)),
            ("a short middle page without a next", format!("{{\"acme\": {}}}", pages(3, 100, Some("201")).replacen(&format!("\"page\": 2, \"values\": {:?}", vec![0; 100]), "\"page\": 2, \"values\": [0]", 1).replacen(", \"next\": \"https://x.test/?page=3\"", "", 1)), Err(201)),
            ("a single short page with a size", r#"{"acme": [{"pagelen": 100, "page": 1, "values": [0], "size": 40200, "next": "n"}]}"#.into(), Err(40_200)),
            ("pages 1 and 2 of many, full, with a size", r#"{"acme": [{"pagelen": 1, "page": 1, "values": [0], "size": 9, "next": "n"}, {"pagelen": 1, "page": 2, "values": [0], "size": 9, "next": "n"}]}"#.into(), Ok(9)),
        ];
        let mut bad = Vec::new();
        for (tag, file, want) in &table {
            let (ws, _, inexact, _) =
                parse_perm_size(file.as_bytes(), &["acme".to_string()], 100).unwrap();
            let got = match (ws[0].rows, inexact.get("acme")) {
                (Some(r), None) => Ok(r),
                (None, Some(x)) => Err(x.lower),
                other => panic!("{tag}: rows and inexact both or neither: {other:?}"),
            };
            if got != *want {
                bad.push(format!("{tag}: got {got:?}, want {want:?}"));
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }

    /// Not an object, or not JSON, is refused; trailing bytes too.
    #[test]
    fn the_file_must_be_one_object() {
        for f in ["[]", "7", "{", "{\"acme\": {}} x"] {
            assert!(
                parse_perm_size(f.as_bytes(), &["acme".into()], 100).is_err(),
                "{f}"
            );
        }
    }
}

/// R152 re-read 5 and 6: the plain-within rule checked against generated
/// ground truth. Each case draws the true readers of every repository of
/// one to three workspaces, derives the inputs from them (facts, the
/// inventory and a `--perm-size` file), corrupts some of them, and runs
/// the estimator. The oracle prices the true pass with its own arithmetic,
/// written from estimator.md (`sweep_pass`, the `sweep_size` room) with
/// the documented constants spelled out; it calls nothing of the code
/// under test but `estimate` itself (the imports below are the whole of
/// what it uses).
///
/// The corruptions, every class the reviews found:
/// - facts that understate repositories, that are stale (high for some,
///   possibly low for others), or that name a repository the inventory
///   does not list (a real one it omits, or a deleted one); means,
///   missing figures and `members`;
/// - a `size` that agrees with understating facts beside every page, a
///   short middle page that counts them (its `pagelen` kept, dropped,
///   lowered to its count, or every page's dropped), and pages that
///   disagree on `size` on a partial listing;
/// - sizes and `pagelen`s of the wrong type (float, string, null,
///   negative, bool), wrong sizes, pages with and without numbers,
///   duplicated, reordered or partial pages, a page's `pagelen` dropped;
/// - repeated, case-variant and look-alike keys, carrying a tiny page or a
///   whole entry;
/// - partial inventories, raised rates, and accounts shared with the
///   inventory.
///
/// A `size` that lies is given beside every page of the true listing, or
/// beside pages that contradict it: a lone first page carries the
/// server's count, which the rule trusts by design (the operator owns an
/// edited file that is consistent with itself, estimator.md).
#[cfg(test)]
mod pass_generative_tests {
    use super::{BTreeMap, Config, Inputs, UnixMillis, Value, estimate};

    // The documented figures (estimator.md, operator-guide.md), written
    // out: the oracle does not read them from the code under test.
    /// Bitbucket Cloud's documented limit an hour.
    const DOC_LIMIT: f64 = 1000.0;
    /// The share of a limit the budget meters.
    const DOC_TARGET: f64 = 0.8;
    /// The round's wait W and the inventory interval L.
    const DOC_W_S: f64 = 600.0;
    const DOC_L_S: f64 = 900.0;
    /// Targeted syncs a round (twice that on a shared bucket).
    const DOC_TARGETED: u64 = 32;
    /// The reserves an account shared with the inventory keeps from the
    /// sweep for certain: Meta listings 10 % and warm/cold polls 10 % (the
    /// inventory always lists and polls; hot polls only with active
    /// repositories).
    const DOC_SURE_RESERVES: f64 = 0.1 + 0.1;

    /// One listing of `rows` rows at `p` a page: P = ceil(rows / p)
    /// pages, every page but the last read again, 2P - 1, and the first
    /// page always read: max(1, 2 ceil(rows / p) - 1).
    fn doc_listing(rows: u64, p: u64) -> u64 {
        (2 * rows.div_ceil(p)).saturating_sub(1).max(1)
    }

    /// xorshift64, seeded: the same cases on every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
        fn one_in(&mut self, n: u64) -> bool {
            self.below(n) == 0
        }
        fn pick<T: Clone>(&mut self, xs: &[T]) -> T {
            xs[self.below(xs.len() as u64) as usize].clone()
        }
    }

    const NAMES: [&str; 3] = ["acme", "beta", "gamma"];
    const CASES: u64 = 10_000;

    /// The config; `shared`: one token for the perms role and the
    /// inventory (no inventory identity), so they share an account.
    fn base_config(dir: &std::path::Path, shared: bool) -> Config {
        let file = |name: &str, body: &str| {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            let mode =
                <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600);
            std::fs::set_permissions(&p, mode).unwrap();
            p.display().to_string()
        };
        let inv = if shared {
            String::new()
        } else {
            format!(
                "[host.bbc.inventory_identity]\ncred_kind = \"access_token\"\nsecret = \"file:{}\"\n",
                file("inv", "gen-inv\n")
            )
        };
        let text = format!(
            r#"
data_dir = "{data}"
roles = ["sync"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

[perms]
repo_sweep_interval_s = 300

[[host]]
id = "bbc"
kind = "bbc"
base_url = "https://api.bbc.example.test"

[host.sync_identity]
cred_kind = "api_token"
secret = "file:{perms}"

[host.bbc]
workspaces = ["acme"]
git_base = "https://api.bbc.example.test"

{inv}

[[host.bbc.user_token]]
account = "{{a1000000-0000-4000-8000-0000000000a1}}"
secret = "file:{user}"

[[principal]]
id = "alice"
links = {{ bbc = {{ id = "{{a1000000-0000-4000-8000-0000000000a1}}" }} }}
"#,
            data = dir.join("data").display(),
            tokens = file("tokens.json", "{\"tokens\":[]}"),
            perms = file("perms", "gen-perms\n"),
            user = file("user", "gen-user\n"),
        );
        let c = Config::parse(&text).unwrap();
        c.validate().unwrap();
        c
    }

    /// One workspace's ground truth and how its inputs were derived.
    struct Ws {
        name: &'static str,
        /// The true readers of each repository the inventory lists.
        readers: Vec<u32>,
        /// What the facts say of each (`None`: no figure).
        facts: Vec<Option<u32>>,
        /// A real repository the inventory omits (its true readers), and
        /// what the facts say of it.
        hidden: Option<(u32, u32)>,
        /// The facts name a repository that no longer exists.
        deleted: Option<u32>,
        /// The first repository's index, for unique names and uuids.
        start: usize,
    }

    impl Ws {
        fn true_rows(&self) -> u64 {
            self.readers.iter().map(|r| u64::from(*r)).sum::<u64>()
                + self.hidden.map_or(0, |(h, _)| u64::from(h))
        }
        fn true_repos(&self) -> u64 {
            self.readers.len() as u64 + u64::from(self.hidden.is_some())
        }
    }

    /// One page of a permission listing, as JSON text; each field's text
    /// as given, so it can be of any type.
    fn perm_page(
        values: usize,
        pagelen: Option<&str>,
        page: Option<u64>,
        size: Option<&str>,
        next: bool,
    ) -> String {
        let mut f = vec![format!("\"values\": {:?}", vec![0; values])];
        if let Some(l) = pagelen {
            f.push(format!("\"pagelen\": {l}"));
        }
        if let Some(n) = page {
            f.push(format!("\"page\": {n}"));
        }
        if let Some(s) = size {
            f.push(format!("\"size\": {s}"));
        }
        if next {
            f.push("\"next\": \"https://api.bbc.example.test/next\"".into());
        }
        format!("{{{}}}", f.join(", "))
    }

    /// What one `--perm-size` entry was made of.
    #[derive(Default)]
    struct Made {
        text: String,
        /// Its `size` is the server's true count, or absent, and every
        /// page shown is a true page, whole.
        honest: bool,
        tags: Vec<&'static str>,
    }

    /// A `--perm-size` entry for `rows` true rows; `claimed`, when given,
    /// is what the facts (which say otherwise) sum to, which a lying entry
    /// agrees with. `focus`: no noise, and a lie (when there is a claim)
    /// of that kind (0 a short middle page, 1 sizes that disagree, 2 a
    /// size that agrees).
    fn entry(rng: &mut Rng, rows: u64, claimed: Option<u64>, focus: Option<u64>) -> Made {
        let noise = focus.is_none();
        let mut m = Made {
            honest: true,
            ..Made::default()
        };
        let l = rng.pick(&[1usize, 2, 3, 5, 10]);
        let pages_n = (rows as usize).div_ceil(l).max(1);
        let mut per: Vec<usize> = (0..pages_n)
            .map(|i| {
                if i + 1 < pages_n {
                    l
                } else {
                    rows as usize - l * (pages_n - 1)
                }
            })
            .collect();
        // Each page's `pagelen` and `size`, as JSON text.
        let mut pls: Vec<Option<String>> = vec![Some(l.to_string()); pages_n];
        let lie = claimed.filter(|c| *c != rows && (!noise || rng.below(3) > 0));
        let mut size: Option<String> = (!rng.one_in(12)).then(|| rows.to_string());
        let mut sizes: Option<Vec<Option<String>>> = None;
        let mut every_page = rng.below(3) > 0;
        let mut keep: Option<usize> = None;
        if let Some(c) = lie {
            m.honest = false;
            every_page = true;
            let gap = rows.saturating_sub(c) as usize;
            // Full pages that fit in the claimed rows.
            let fit = c as usize / l;
            match focus.unwrap_or_else(|| rng.below(3)) {
                // A short middle page that counts the claimed rows, its
                // own `pagelen` kept, dropped or lowered, or every
                // page's dropped (re-read 6 MEDIUM B).
                0 if c < rows && pages_n >= 3 && gap <= (pages_n - 2) * l => {
                    let mut left = gap;
                    let how = rng.below(4);
                    for (p, pl) in per.iter_mut().zip(pls.iter_mut()).take(pages_n - 1).skip(1) {
                        let cut = left.min(*p);
                        *p -= cut;
                        left -= cut;
                        if cut > 0 {
                            match how {
                                1 => *pl = None,
                                2 if *p > 0 => *pl = Some(p.to_string()),
                                2 => *pl = None,
                                _ => {}
                            }
                        }
                    }
                    if how == 3 {
                        pls.iter_mut().for_each(|x| *x = None);
                    }
                    size = None;
                    m.tags.push(match how {
                        0 => "short middle page",
                        1 => "short middle page, its pagelen dropped",
                        2 => "short middle page, its pagelen lowered",
                        _ => "short middle page, no pagelen",
                    });
                }
                // Pages that disagree on `size` (re-read 3 LOW-1): the
                // first pages, full, each with a next, one saying the
                // claimed rows and another the true ones.
                1 if c < rows && fit >= 2 && pages_n > fit => {
                    let n = 2 + rng.below(fit as u64 - 1) as usize;
                    keep = Some(n);
                    every_page = false;
                    let low = rng.below(n as u64) as usize;
                    sizes = Some(
                        (0..pages_n)
                            .map(|i| Some(if i == low { c } else { rows }.to_string()))
                            .collect(),
                    );
                    m.tags.push("pages disagree on size");
                }
                _ => {
                    size = Some(c.to_string());
                    m.tags.push(if c < rows {
                        "size agrees with understating facts"
                    } else {
                        "size agrees with stale-high facts"
                    });
                }
            }
        } else if noise && claimed.is_none() && rng.one_in(12) {
            // A wrong size beside every page.
            m.honest = false;
            every_page = true;
            size = Some((rows + 1 + rng.below(50)).to_string());
            m.tags.push("wrong size");
        }
        // A size of the wrong type (the figure it carries is the one the
        // entry would have given).
        if noise && rng.one_in(8) {
            let n = size.clone().unwrap_or_else(|| rows.to_string());
            size = Some(rng.pick(&[
                format!("{n}.0"),
                format!("{n}.5"),
                format!("\"{n}\""),
                "null".to_string(),
                format!("-{n}"),
                "-1".to_string(),
                "true".to_string(),
                "false".to_string(),
            ]));
            m.tags.push("size of a wrong type");
        }
        // A page's `pagelen` dropped, or of the wrong type: the server's
        // pages always carry it, so the page was edited.
        if noise && rng.one_in(8) {
            let i = rng.below(pages_n as u64) as usize;
            pls[i] = rng.pick(&[
                None,
                Some(format!("\"{l}\"")),
                Some("null".into()),
                Some(format!("{l}.0")),
                Some("-1".into()),
                Some("true".into()),
                Some((l + 1).to_string()),
            ]);
            m.honest = false;
            m.tags
                .push("a page's pagelen dropped, changed or of a wrong type");
        }
        let numbering = if noise { rng.below(5) } else { 0 };
        let mut pages: Vec<String> = per
            .iter()
            .enumerate()
            .take(keep.unwrap_or(pages_n))
            .map(|(i, v)| {
                let number = match numbering {
                    0..=2 => Some(i as u64 + 1),
                    3 => None,
                    _ => (i == 0).then_some(1),
                };
                // `size` on every page, or on the first only.
                let s = match &sizes {
                    Some(s) => s[i].clone(),
                    None => (i == 0 || rng.below(4) > 0).then(|| size.clone()).flatten(),
                };
                perm_page(*v, pls[i].as_deref(), number, s.as_deref(), i + 1 < pages_n)
            })
            .collect();
        match numbering {
            3 if pages.len() > 1 => m.tags.push("unnumbered pages"),
            4 if pages.len() > 1 => m.tags.push("pages after the first unnumbered"),
            _ => {}
        }
        if !every_page && keep.is_none() {
            let keep = 1 + rng.below(pages_n as u64) as usize;
            if rng.one_in(2) {
                pages.truncate(keep);
            } else {
                for _ in 0..pages_n - keep {
                    let i = rng.below(pages.len() as u64) as usize;
                    pages.remove(i);
                }
            }
            if pages.len() < pages_n {
                m.tags.push("partial pages");
            }
        }
        if noise && rng.one_in(8) {
            let i = rng.below(pages.len() as u64) as usize;
            let p = pages[i].clone();
            pages.push(p);
            m.tags.push("a page repeated");
        }
        if rng.one_in(4) {
            pages.reverse();
        }
        m.text = if pages.len() == 1 && rng.one_in(2) {
            pages.remove(0)
        } else {
            format!("[{}]", pages.join(", "))
        };
        m
    }

    /// The property: a plain within is true of the ground truth, and the
    /// pass is judged whenever the true sweep may outgrow a round.
    #[test]
    fn a_plain_within_holds_on_generated_ground_truth() {
        let dir = tempfile::tempdir().unwrap();
        let (own_dir, shared_dir) = (dir.path().join("own"), dir.path().join("shared"));
        std::fs::create_dir_all(&own_dir).unwrap();
        std::fs::create_dir_all(&shared_dir).unwrap();
        let own = base_config(&own_dir, false);
        let shared_c = base_config(&shared_dir, true);
        let mut rng = Rng(0x5eed_0152_0005_u64);
        let mut failures: Vec<String> = Vec::new();
        let mut plain = 0;
        let mut plain_shared = 0;
        let mut printed = 0;
        // Per class: cases drawn, and those read plain within.
        let mut by_tag: BTreeMap<&'static str, (usize, usize)> = BTreeMap::new();
        let started = std::time::Instant::now();
        for case in 0..CASES {
            // Half the cases are focused: one corruption and no noise, so
            // each class reaches a plain within often enough to be tested.
            // 0 honest; 1 to 3 understating facts, with a --perm-size
            // entry that agrees with them through a short middle page,
            // sizes that disagree or a size; 4 stale facts beside an
            // honest measurement; 5 a repository the inventory omits.
            let focus: Option<u64> = (!rng.one_in(2)).then(|| rng.below(6));
            let noise = focus.is_none();
            let shared = rng.one_in(4);
            let mut c = if shared {
                shared_c.clone()
            } else {
                own.clone()
            };
            let n_ws = 1 + (rng.below(5) / 2) as usize; // 1 most often
            let page_len = rng.pick(&[2u32, 3, 5]);
            let p = u64::from(page_len);
            let rate = rng.pick(&[None, Some(500.0), Some(1000.0), Some(10_000.0)]);
            let interval = rng.pick(&[60u64, 300, 900]);
            let mut tags: Vec<&'static str> = Vec::new();
            if shared {
                tags.push("shared account");
            }
            // The ground truth.
            let mut all: Vec<Ws> = Vec::new();
            let mut start = 0;
            for name in NAMES.iter().take(n_ws) {
                // An empty workspace now and then, never all of them (an
                // inventory with no repository is refused).
                let n = if start > 0 && rng.one_in(20) {
                    0
                } else {
                    1 + rng.below(12) as usize
                };
                let readers: Vec<u32> = (0..n)
                    .map(|_| {
                        let top = p * rng.pick(&[1u64, 2, 5]);
                        rng.below(top + 1) as u32
                    })
                    .collect();
                all.push(Ws {
                    name,
                    facts: readers.iter().map(|r| Some(*r)).collect(),
                    readers,
                    hidden: None,
                    deleted: None,
                    start,
                });
                start += n + 2;
            }
            // The facts: truthful, understating some repositories, missing
            // some figures, or stale (high for some, low for others).
            let facts_kind = match focus {
                None => rng.below(5),
                Some(1..=3) => 1,
                Some(4) => 3,
                Some(5) => 4,
                Some(_) => 0,
            };
            for w in &mut all {
                // Focused stale facts, re-read 2's shape: one repository
                // well above a page said to hold a page, the others (below
                // a page) raised to a page, so the facts sum above the rows while the
                // pass's calls fall short.
                let shaped = focus == Some(4) && w.readers.len() >= 3;
                if shaped {
                    for r in &mut w.readers {
                        *r = rng.below(p) as u32;
                    }
                    w.readers[0] = page_len * (2 + rng.below(3) as u32) + 1;
                    w.facts = vec![Some(page_len); w.readers.len()];
                }
                for (f, r) in w.facts.iter_mut().zip(&w.readers).filter(|_| !shaped) {
                    match facts_kind {
                        1 if rng.one_in(2) && *r > 0 => {
                            *f = Some(rng.below(u64::from(*r)) as u32);
                        }
                        2 if rng.one_in(3) => *f = None,
                        // Stale: some figures high, some low. Raising a
                        // repository to a page costs no call, lowering one
                        // above a page saves several (re-read 2: the facts'
                        // sum above the rows, the pass's calls below).
                        3 => match rng.below(5) {
                            0 => *f = Some(*r + 1 + rng.below(2 * p) as u32),
                            1 if *r > 0 => *f = Some(rng.below(u64::from(*r)) as u32),
                            2 => *f = Some((*r).max(page_len)),
                            3 if u64::from(*r) > p => *f = Some(rng.below(p + 1) as u32),
                            _ => {}
                        },
                        _ => {}
                    }
                }
                // Equal rows in another layout cannot be seen (estimator.md,
                // the premise of per-repository facts): stale facts here
                // always sum to other than the rows.
                let said: u64 = w.facts.iter().flatten().map(|f| u64::from(*f)).sum();
                if facts_kind == 3
                    && w.facts.iter().all(Option::is_some)
                    && said == w.readers.iter().map(|r| u64::from(*r)).sum::<u64>()
                    && let Some(f) = w.facts.first_mut().and_then(Option::as_mut)
                {
                    *f += 1;
                }
                if facts_kind == 1
                    && !noise
                    && w.facts.iter().zip(&w.readers).all(|(f, r)| *f == Some(*r))
                    && let Some(i) = w.readers.iter().position(|r| *r > 0)
                {
                    w.facts[i] = Some(rng.below(u64::from(w.readers[i])) as u32);
                }
                // A real repository the inventory omits, its readers
                // moved in the facts onto a listed one, so the rows
                // still sum (re-read 3 e, g).
                let hide = match focus {
                    None => matches!(facts_kind, 0 | 4) && rng.one_in(6),
                    Some(f) => f == 5,
                };
                if hide && !w.readers.is_empty() {
                    let h = 1 + rng.below(3 * p) as u32;
                    w.facts[0] = Some(w.readers[0] + h);
                    let said = if rng.one_in(2) {
                        h
                    } else {
                        rng.below(3 * p) as u32
                    };
                    w.hidden = Some((h, said));
                    tags.push("facts name a repository the inventory omits");
                } else if noise && rng.one_in(20) {
                    w.deleted = Some(rng.below(3 * p) as u32);
                    tags.push("facts name a deleted repository");
                }
            }
            if facts_kind == 3 {
                tags.push("stale facts");
            }
            let lied = all.iter().any(|w| {
                w.hidden.is_some()
                    || w.deleted.is_some()
                    || w.facts
                        .iter()
                        .zip(&w.readers)
                        .any(|(f, r)| f.is_some_and(|f| f != *r))
            });
            if lied {
                tags.push("facts wrong");
            }
            let mut facts = String::new();
            let max_true = all
                .iter()
                .flat_map(|w| w.readers.iter().copied().chain(w.hidden.map(|h| h.0)))
                .max()
                .unwrap_or(0);
            let max_fact = all
                .iter()
                .flat_map(|w| {
                    w.facts
                        .iter()
                        .flatten()
                        .copied()
                        .chain(w.hidden.map(|h| h.1))
                        .chain(w.deleted)
                })
                .max()
                .unwrap_or(0);
            let members_truthful = match rng.below(if noise { 3 } else { 2 }) {
                0 => {
                    facts.push_str(&format!("members = {}\n", max_true + rng.below(3) as u32));
                    true
                }
                1 if noise => {
                    facts.push_str(&format!("members = {}\n", max_fact.max(1)));
                    max_fact >= max_true
                }
                _ => true,
            };
            let total: u64 = all.iter().map(Ws::true_rows).sum();
            let repos_n: u64 = all.iter().map(Ws::true_repos).sum();
            if noise && rng.one_in(3) && repos_n > 0 {
                facts.push_str(&format!(
                    "readers_per_repo = {:.3}\n",
                    total as f64 / repos_n as f64 * rng.pick(&[1.0, 1.0, 0.5])
                ));
                tags.push("mean");
            }
            for w in &all {
                let n = w.readers.len();
                let named = w
                    .facts
                    .iter()
                    .enumerate()
                    .filter_map(|(i, f)| f.map(|f| (w.start + i, f)))
                    .chain(w.hidden.map(|(_, s)| (w.start + n, s)))
                    .chain(w.deleted.map(|s| (w.start + n + 1, s)));
                for (i, f) in named {
                    facts.push_str(&format!("[repo.\"{}/r{i}\"]\nreaders = {f}\n", w.name));
                }
            }
            // The inventory: every listed repository, or a listing that
            // says there is one more. Updated long ago, so the
            // inventory's polls are known (a shared account's room).
            let partial = noise && rng.one_in(10);
            if partial {
                tags.push("partial inventory");
            }
            let inventory: Vec<Value> = all
                .iter()
                .enumerate()
                .map(|(k, w)| {
                    let values: Vec<Value> = (w.start..w.start + w.readers.len())
                        .map(|i| {
                            serde_json::json!({
                                "type": "repository",
                                "uuid": format!("{{c0000000-0000-4000-8000-{i:012x}}}"),
                                "full_name": format!("{}/r{i}", w.name),
                                "is_private": true,
                                "size": 1u64 << 30,
                                "updated_on": "2025-01-01T00:00:00+00:00",
                            })
                        })
                        .collect();
                    let n = w.readers.len() + usize::from(partial && k == 0);
                    serde_json::json!({"pagelen": 100, "page": 1, "size": n, "values": values})
                })
                .collect();
            let inventory = Value::Array(inventory).to_string();
            // The --perm-size file, keys in a JSON text (so a key can
            // repeat).
            let mut keys: Vec<String> = Vec::new();
            let mut perm_honest = true;
            let mut perm_all = true;
            let with_perm = !noise || rng.below(5) > 0;
            for w in &all {
                if !with_perm || (noise && rng.one_in(10)) {
                    perm_all = false;
                    continue;
                }
                let rows = w.true_rows();
                let claimed = w
                    .facts
                    .iter()
                    .all(Option::is_some)
                    .then(|| w.facts.iter().flatten().map(|f| u64::from(*f)).sum::<u64>())
                    .filter(|c| *c != rows);
                let m = match focus {
                    None => entry(&mut rng, rows, claimed, None),
                    Some(f @ 1..=3) => entry(&mut rng, rows, claimed, Some(f - 1)),
                    Some(_) => entry(&mut rng, rows, None, Some(2)),
                };
                perm_honest &= m.honest;
                tags.extend(m.tags);
                keys.push(format!("\"{}\": {}", w.name, m.text));
            }
            if noise && with_perm && rng.one_in(6) {
                let lookalike = rng.pick(&[
                    "acme ",
                    "\\ufeffacme",
                    "a\\u0441me",
                    "\\uff21CME",
                    "acme\\u0000",
                    "zeta",
                    "ACME",
                    "acme",
                    "Beta",
                    "beta",
                ]);
                let text = if rng.one_in(2) {
                    let big = rng.below(500);
                    perm_page(1, Some("1"), Some(1), Some(&big.to_string()), big > 1)
                } else {
                    // A whole entry, of some workspace's true rows.
                    let w = &all[rng.below(all.len() as u64) as usize];
                    entry(&mut rng, w.true_rows(), None, None).text
                };
                keys.push(format!("\"{lookalike}\": {text}"));
                tags.push("an extra key");
            }
            if keys.len() > 1 && rng.one_in(5) {
                keys.reverse();
            }
            let perm = format!("{{{}}}", keys.join(", "));

            // ---- the oracle: the true pass, from the documented formulas.
            // A pass costs max(1, 2 ceil(r / p) - 1) a repository plus each
            // workspace's discovery listing, max(1, 2 ceil(N / p) - 1),
            // over every repository that exists (the omitted one too).
            let truth_calls: u64 = all
                .iter()
                .map(|w| {
                    w.readers
                        .iter()
                        .copied()
                        .chain(w.hidden.map(|h| h.0))
                        .map(|r| doc_listing(u64::from(r), p))
                        .sum::<u64>()
                        + doc_listing(w.true_repos(), p)
                })
                .sum();
            // The room an hour: 80 % of the limit, never above the
            // documented 1,000/h; on a shared account less at least the
            // reserves it always keeps, so the room is an upper bound and
            // the bound below a lower one: a "truly over" is real.
            let bucket = DOC_TARGET * rate.unwrap_or(DOC_LIMIT).min(DOC_LIMIT);
            let room = if shared {
                bucket * (1.0 - DOC_SURE_RESERVES)
            } else {
                bucket
            };
            let fixed = interval as f64 + DOC_W_S + DOC_L_S;
            let truth_bound = truth_calls as f64 * 3600.0 / room + fixed;
            // max_staleness_s from half to 1.3 times the true pass's
            // calls' worth (the fixed I + W + L would swamp a factor); to
            // 2.5 times on a shared account, whose code room also keeps
            // the inventory's demand and the hot polls' reserve. Half the
            // focused cases on an account of its own sit just around the
            // truth (0.85 to 1.05 times), where a pass priced a few calls
            // low reads within.
            let factor = if !noise && !shared && rng.one_in(2) {
                0.85 + rng.below(20) as f64 / 100.0
            } else {
                0.5 + rng.below(if shared { 200 } else { 80 }) as f64 / 100.0
            };
            let staleness = (fixed + truth_calls as f64 * factor * 3600.0 / room).ceil() as u64;
            // One round's true sweep: Σ(2 ceil(rows / p) - 1).
            let round: u64 = all.iter().map(|w| doc_listing(w.true_rows(), p)).sum();
            let margin = DOC_TARGETED * if shared { 2 } else { 1 };
            c.perms.repo_sweep_interval_s = interval;
            c.perms.max_staleness_s = staleness;
            let b = c.hosts[0].bbc.as_mut().unwrap();
            b.workspaces = all.iter().map(|w| w.name.to_string()).collect();
            b.page_len = Some(page_len);
            b.perms_rest_per_hour = rate;
            if rate.is_some_and(|r| r > DOC_LIMIT) {
                tags.push("raised rate");
            }
            let report = estimate(&Inputs {
                config: &c,
                host: None,
                inventory: inventory.as_bytes(),
                facts: Some(&facts),
                perm_size: with_perm.then_some(perm.as_bytes()),
                now: UnixMillis(1_764_547_200_000),
                top: 0,
            });
            let report = match report {
                Ok(r) => r,
                Err(e) => {
                    failures.push(format!("case {case}: refused: {e:#}\n{perm}"));
                    continue;
                }
            };
            let pass = report.verdict("sweep_pass");
            printed += usize::from(pass.is_some());
            let is_plain = pass.is_some_and(|v| v.starts_with("pass: within the bound: "));
            for t in tags.iter().collect::<std::collections::BTreeSet<_>>() {
                let e = by_tag.entry(t).or_default();
                e.0 += 1;
                e.1 += usize::from(is_plain);
            }
            let layout = || {
                format!(
                    "case {case} [{}]: page_len {page_len}, rate {rate:?}, interval {interval}, \
                     staleness {staleness}, readers {:?}, facts {:?}, hidden {:?}; true pass \
                     {truth_calls} calls, bound {truth_bound:.0} s; sweep_pass {pass:?}\n\
                     perm-size: {perm}",
                    tags.join(", "),
                    all.iter().map(|w| &w.readers).collect::<Vec<_>>(),
                    all.iter().map(|w| &w.facts).collect::<Vec<_>>(),
                    all.iter().map(|w| w.hidden).collect::<Vec<_>>(),
                )
            };
            // A plain within is true of the ground truth.
            if let Some(v) = pass
                && v.starts_with("pass: within the bound: ")
            {
                plain += 1;
                plain_shared += usize::from(shared);
                if truth_bound > staleness as f64 {
                    failures.push(format!("plain within, truly over: {}", layout()));
                }
            }
            // The pass is judged whenever the true sweep may outgrow a
            // round at the documented rate, when the inputs tell the truth
            // (exact truthful facts, or an honest measurement of every
            // workspace); a raised rate never hides it (re-read 5 LOW-3).
            // From the facts, on a shared account it is always judged; from
            // the measurement alone, when the round outgrows the room's
            // upper bound above.
            let facts_exact = !lied
                && members_truthful
                && !tags.contains(&"mean")
                && all.iter().all(|w| w.facts.iter().all(Option::is_some));
            let measured = with_perm && perm_all && perm_honest;
            let per_hour = |calls: u64| calls as f64 * 3600.0 / interval as f64;
            let outgrows_facts = shared || per_hour(round) > room;
            let outgrows_band = round as f64 > room || per_hour(round + margin) > room;
            if pass.is_none() && ((facts_exact && outgrows_facts) || (measured && outgrows_band)) {
                failures.push(format!(
                    "no sweep_pass, but the true sweep may outgrow a round at the documented \
                     rate ({round} calls a round, {room}/h): {}",
                    layout()
                ));
            }
        }
        let took = started.elapsed();
        for (t, (n, w)) in &by_tag {
            eprintln!("{n:6} cases, {w:4} plain within: {t}");
        }
        // Each kind of failure (its first line up to the layout), counted,
        // and its first case in full.
        let mut kinds: BTreeMap<String, (usize, &String)> = BTreeMap::new();
        for f in &failures {
            let kind = f.split(": case").next().unwrap_or(f).to_string();
            let tags = f
                .split('[')
                .nth(1)
                .and_then(|t| t.split(']').next())
                .unwrap_or("");
            kinds.entry(format!("{kind} [{tags}]")).or_insert((0, f)).0 += 1;
        }
        assert!(
            failures.is_empty(),
            "{} of {CASES} cases fail ({plain} plain within, {plain_shared} of them shared, \
             {printed} with sweep_pass):\n{}\n\nfirst of each:\n{}",
            failures.len(),
            kinds
                .iter()
                .map(|(k, (n, _))| format!("{n:5} {k}"))
                .collect::<Vec<_>>()
                .join("\n"),
            kinds
                .iter()
                .filter(|(k, _)| k.starts_with("plain"))
                .chain(kinds.iter().filter(|(k, _)| !k.starts_with("plain")))
                .map(|(_, (_, f))| f.as_str())
                .take(12)
                .collect::<Vec<_>>()
                .join("\n\n")
        );
        // Enough of each kind for the property to mean something.
        assert!(
            plain > 20 && plain_shared > 5 && printed > 1000,
            "plain {plain}, shared {plain_shared}, printed {printed}"
        );
        eprintln!(
            "{CASES} cases, {plain} plain within ({plain_shared} shared), {printed} with \
             sweep_pass, {took:?}"
        );
    }
}

//! Ranked order, phases R1 and R2 (docs/design/ranking.md; D50, D53).
//!
//! `search_code` answers in canonical `(repo, ref, path)` order unless a
//! request asks for `order: "rank"`. A ranked answer orders the same
//! groups by `(score desc, canonical key asc)` (§3.4). Ranking reorders;
//! it never drops a row (the engine scores every visible candidate, phase
//! A of §4.2, in `core.rs`).
//!
//! This module holds the pieces of the score (§3), all integer fixed
//! point, no floating point (§3.3):
//!
//! - the weight tables [`R1`] and [`R2`] (every value [T]); which one a
//!   request is scored with is a function of the arm ([`Weights::for_arm`]):
//!   the default arm has `r2`, every other arm (`search_ranked1` and the
//!   web UI's ranked calls on a frozen arm) keeps `r1` byte for byte;
//! - `S(d)`, the blob-intrinsic static score ([`intrinsic_noise`]);
//! - the match-quality terms `M(g)`: BM25 ([`bm25`], [`bm25_with`]), whole
//!   word and case-exact over the match spans ([`Spans`]), the definition
//!   term ([`Spans::in_defs`], R2), and the filename / path term;
//! - the occurrence prior `Pr(g)`: path category ([`category`]), default
//!   branch, depth ([`depth_term`]);
//! - the `open`-only terms of R2: corpus idf ([`idf`]) and `avgdl`
//!   ([`LiveStats::avgdl`]) over the generation's live docs, and the
//!   duplicate count over every live ref ([`dup_term`]);
//! - the `log2` fraction table ([`log2_q8`]).
//!
//! **Which terms read what.** Every `r1` term is legal under `strict` (a
//! function of the group's own visible path and ref, the doc's content
//! and the query), so `r1` scores the same in both profiles. `r2` adds the
//! definition term, also legal under `strict` (the `nav.lfnav` record of
//! the doc under the grammar of the group's own path; availability is
//! generation-wide, nav.md §6.5), and two `open`-only inputs, read only
//! when the answer's profile is `open` **and** the table turns them on
//! (`w_dup`, `open_corpus`), so `search_ranked1` under `open` is `r1`
//! exactly. Under `strict` they are never computed: no live-doc
//! statistic, no candidate count, no occurrence outside the request's
//! refs is read. Ref recency (R3) is in the table with weight 0.
//!
//! Choices the design leaves open, fixed here and pinned by the score
//! goldens (`tests/rank_exact.rs`):
//!
//! - **Spans** are the matches `regex::bytes::Regex::find_iter` reports for
//!   the atom's effective regex (the verifier's per-line regex) on one
//!   line: leftmost-first, non-overlapping. An empty span is never a whole
//!   word, and never inside a definition.
//! - **The first 64 matched lines** are the group's matched lines (the
//!   union over positive atoms) in ascending line order. The whole-word,
//!   case and definition terms all look at the spans of these lines only.
//! - **The filename term** asks every positive atom, whether or not it
//!   matched this doc's content. "Elsewhere in the path" is a match on the
//!   whole path that is not a match on the basename.
//! - **A segment** of the category rules is a directory component (every
//!   `/`-separated component but the last); basename rules are separate.
//! - **Depth** counts every `/`-separated component, the basename included
//!   (`a/b.go` has depth 2).
//! - **`dl`** is the line count of contracts §3 (`split_lines`): 0 for an
//!   empty doc, a final `\n` ends the last line rather than starting one.
//! - **A generated marker** counts when it lies wholly within the first
//!   1,024 bytes.
//! - **A span lies within a definition** (R2) when its bytes `[s, e)`,
//!   as offsets in the doc, lie inside the `@name` capture
//!   `[start, start + len)` of one `defs` entry of the doc's nav record for
//!   `grammar_of(path)`. Any lookup other than a record (nav unavailable,
//!   a missing or invalid record) gives 0, never a guess.
//! - **`open` idf** (R2) is `log2((2N + 2) / (2 df + 1))`, which is
//!   `log2(1 + (N − df + 0.5) / (df + 0.5))` with the halves cleared,
//!   evaluated as one truncating division scaled by 2^16, then [`log2_q8`]
//!   less 16, shifted left by 2 to [`SCALE`], floored at [`ONE`] ([`idf`]).
//! - **`open` `avgdl`** (R2) is the mean of the capped `dl` (at
//!   [`DL_CAP`]) over the live docs, rounded down, floored at 1 line.
//! - **The duplicate term** (R2) is `W_DUP × SCALE / (SCALE + 4 ×
//!   log2_q8(repos))` (`log2` in units of 1/256, so `4 ×` is [`SCALE`]):
//!   one repo gives `W_DUP`, two give half.

use std::collections::BTreeMap;
use std::ops::Range;

use regex::bytes::{Regex, RegexBuilder};
use serde::Serialize;

use crate::program::Program;

/// The fixed-point scale of every ratio, `K1` and `B` (§3.3).
pub const SCALE: u64 = 1024;

/// `ONE` of §3.2: the fixed-point value 1 (an idf of 1.0).
pub const ONE: u64 = SCALE;

/// The weight table of one version of the scoring function (§3.1). Every
/// value is [T]; a change is a new version, so a judged result or an
/// agent run names the exact function it measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Weights {
    /// The version string returned as `rank.version`.
    pub version: &'static str,
    /// `S(d)` when the doc is not intrinsic noise.
    pub w_intr: u64,
    /// The BM25 content term's maximum.
    pub w_bm25: u64,
    /// Some span of a positive atom is a whole word.
    pub w_word: u64,
    /// Some span of a case-insensitive literal equals the pattern.
    pub w_case: u64,
    /// A span inside a symbol definition (nav; R2, 0 in `r1`).
    pub w_def: u64,
    /// A positive atom matches the basename.
    pub w_file: u64,
    /// A positive atom matches the path elsewhere.
    pub w_path: u64,
    /// Category `source`.
    pub w_src: u64,
    /// Category `test`.
    pub w_test: u64,
    /// Category `docs`.
    pub w_docs: u64,
    /// The group's ref is its repo's default branch.
    pub w_defref: u64,
    /// The depth term's maximum.
    pub w_depth: u64,
    /// Ref tip recency (R3, 0 in `r1`).
    pub w_rec: u64,
    /// BM25 `K1`, scaled by [`SCALE`].
    pub k1: u64,
    /// BM25 `B`, scaled by [`SCALE`].
    pub b: u64,
    /// `strict`'s fixed average doc length, in lines.
    pub avgdl: u64,
    /// `dl` is capped at this many lines.
    pub dl_cap: u64,
    /// Depths at or past this get no depth term.
    pub depth_cap: u64,
    /// Spans are looked for in this many matched lines per group.
    pub span_lines: usize,
    /// A doc with a longer line is intrinsic noise (bytes).
    pub long_line: usize,
    /// Generated markers count within this many leading bytes.
    pub marker_window: usize,
    /// The duplicate term's maximum (`open` only; R2, 0 in `r1`). Not
    /// serialized when 0, so `r1`'s table reads as it always did.
    #[serde(skip_serializing_if = "is_zero")]
    pub w_dup: u64,
    /// Under `open`, BM25 reads the corpus idf and `avgdl` over the
    /// generation's live docs (R2; `false` in `r1`, whose BM25 is the
    /// `strict` one in both profiles). Not serialized when `false`.
    #[serde(skip_serializing_if = "is_false")]
    pub open_corpus: bool,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// `dl` is capped at this many lines (§3.2), in both tables; the live-doc
/// `avgdl` averages the capped counts.
pub const DL_CAP: u64 = 100_000;

/// The `r1` table (design §3.2, R1 row of §9). Every value is [T].
pub const R1: Weights = Weights {
    version: "r1",
    w_intr: 200,
    w_bm25: 400,
    w_word: 300,
    w_case: 100,
    // The definition term is built in R2 (400 in `r2`); `r1` stays as it
    // was measured.
    w_def: 0,
    w_file: 250,
    w_path: 80,
    w_src: 300,
    w_test: 150,
    w_docs: 150,
    w_defref: 100,
    w_depth: 50,
    // TODO(ranking R3): ref tip recency (§3.2) needs the committer time of
    // each live ref; 50 [T] once built, with a new weight version.
    w_rec: 0,
    // 1.2 × 1024 = 1228.8, rounded toward zero (§3.3).
    k1: 1228,
    // 0.75 × 1024.
    b: 768,
    avgdl: 200,
    dl_cap: DL_CAP,
    depth_cap: 16,
    span_lines: 64,
    long_line: 1000,
    marker_window: 1024,
    w_dup: 0,
    open_corpus: false,
};

/// The `r2` table (design §3.2, R2 row of §9): `r1` plus the definition
/// term (both profiles, where nav is available), and under `open` the
/// duplicate term and the corpus idf and `avgdl` over live docs. Every
/// value is [T].
pub const R2: Weights = Weights {
    version: "r2",
    w_def: 400,
    w_dup: 100,
    open_corpus: true,
    ..R1
};

impl Weights {
    /// The default arm's table (the newest version).
    pub const fn current() -> Weights {
        R2
    }

    /// The table `search_code` scores with on `arm`: the default arm's is
    /// [`Weights::current`]; every other arm keeps `r1`, so what a frozen
    /// arm serves (`search_ranked1`, and the web UI's ranked calls on any
    /// non-default arm) never changes (D44 item 2).
    pub fn for_arm(arm: crate::toolset::Arm) -> Weights {
        if arm.offers_order() {
            Self::current()
        } else {
            R1
        }
    }

    /// Whether the table has an `open`-only input (R2 on): a ranked answer
    /// under `open` then depends on the generation beyond the visible
    /// groups (duplicates, corpus statistics).
    pub fn has_open_terms(&self) -> bool {
        self.w_dup > 0 || self.open_corpus
    }

    /// Every weight 0 (the structural constants kept): ranked order then
    /// equals canonical order (§3.4, a test).
    pub const fn all_zero() -> Weights {
        Weights {
            version: "zero",
            w_intr: 0,
            w_bm25: 0,
            w_word: 0,
            w_case: 0,
            w_def: 0,
            w_file: 0,
            w_path: 0,
            w_src: 0,
            w_test: 0,
            w_docs: 0,
            w_defref: 0,
            w_depth: 0,
            w_rec: 0,
            w_dup: 0,
            ..R2
        }
    }

    /// `M_max` of §3.2.
    pub fn m_max(&self) -> u64 {
        self.w_bm25 + self.w_word + self.w_case + self.w_def + self.w_file.max(self.w_path)
    }

    /// `Pr_max` of §3.2.
    pub fn pr_max(&self) -> u64 {
        self.w_src.max(self.w_test).max(self.w_docs) + self.w_defref + self.w_depth + self.w_rec
    }

    /// `O_max` of §3.2 (R2: the duplicate term only).
    pub fn o_max(&self) -> u64 {
        self.w_dup
    }

    /// `D_max` under `profile`: `M_max + Pr_max`, plus `O_max` under
    /// `open`.
    pub fn d_max(&self, profile: Profile) -> u64 {
        let o = match profile {
            Profile::Open => self.o_max(),
            Profile::Strict => 0,
        };
        self.m_max() + self.pr_max() + o
    }
}

/// The request's order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    /// `(repo, ref, path)` byte order (P5 §5.3).
    #[default]
    Canonical,
    /// Ranked (§3.4).
    Rank,
}

impl Order {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Order::Canonical => crate::meta::ORDER_CANONICAL,
            Order::Rank => crate::meta::ORDER_RANK,
        }
    }
}

impl std::str::FromStr for Order {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "canonical" => Ok(Order::Canonical),
            "rank" => Ok(Order::Rank),
            o => Err(format!("unknown order {o:?} (canonical, rank)")),
        }
    }
}

/// The profile that orders a ranked answer (§2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    /// Every signal over the generation's live refs.
    Open,
    /// Visible data only.
    Strict,
}

impl Profile {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Open => "open",
            Profile::Strict => "strict",
        }
    }
}

/// `[serve.rank] profile` (§4.7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileSetting {
    /// Per request: `open` when the caller's view is every live ref of the
    /// pinned generation with no shortfall, else `strict` (§5.1).
    #[default]
    Auto,
    /// Never `open`.
    Strict,
    /// The D50 operator opt-in: `open` for every caller (§5.5).
    Open,
}

impl ProfileSetting {
    /// The configuration name.
    pub fn as_str(self) -> &'static str {
        match self {
            ProfileSetting::Auto => "auto",
            ProfileSetting::Strict => "strict",
            ProfileSetting::Open => "open",
        }
    }

    /// The profile of one request, given whether the caller's whole view
    /// is every live ref with no shortfall (`Some(true)`), not
    /// (`Some(false)`), or unknown (`None`, fails closed to `strict`).
    pub fn resolve(self, full_view: Option<bool>) -> Profile {
        match self {
            ProfileSetting::Strict => Profile::Strict,
            ProfileSetting::Open => Profile::Open,
            ProfileSetting::Auto => {
                if full_view == Some(true) {
                    Profile::Open
                } else {
                    Profile::Strict
                }
            }
        }
    }
}

impl std::str::FromStr for ProfileSetting {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(ProfileSetting::Auto),
            "strict" => Ok(ProfileSetting::Strict),
            "open" => Ok(ProfileSetting::Open),
            o => Err(format!("unknown rank profile {o:?} (auto, strict, open)")),
        }
    }
}

/// `[serve.rank]` as the server core reads it (§4.7). A change needs a
/// restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankConfig {
    /// Whether `order: "rank"` is accepted (D53 item 5: default true).
    pub enabled: bool,
    /// The order of a request that names none (default arm only, §8.6).
    pub default_order: Order,
    /// How the profile is chosen.
    pub profile: ProfileSetting,
    /// Who accepted the exposure of `profile = "open"` (§5.5).
    pub open_note: Option<String>,
    /// Whether `search_code` accepts `rank_eval`, the evaluation variants
    /// of §7.5 and §2.2 ([`EvalVariant`]): off by default, an operator's
    /// evaluation facility, never an agent feature.
    pub eval_variants: bool,
}

impl Default for RankConfig {
    fn default() -> Self {
        RankConfig {
            enabled: true,
            default_order: Order::Canonical,
            profile: ProfileSetting::Auto,
            open_note: None,
            eval_variants: false,
        }
    }
}

impl RankConfig {
    /// Refuse an inconsistent configuration (§4.7, §5.5): `default_order =
    /// "rank"` needs `enabled`; `profile = "open"` needs a non-blank
    /// `open_note`, and a note (blank or not) is refused with any other
    /// profile, so a note set means the opt-in is on.
    pub fn validate(&self) -> Result<(), String> {
        if self.default_order == Order::Rank && !self.enabled {
            return Err("rank default_order = \"rank\" needs rank enabled = true".into());
        }
        if self.eval_variants && !self.enabled {
            return Err("rank eval_variants = true needs rank enabled = true".into());
        }
        let blank = self
            .open_note
            .as_deref()
            .is_none_or(|n| n.trim().is_empty());
        match (self.profile, blank) {
            (ProfileSetting::Open, true) => Err(
                "rank profile = \"open\" needs open_note: who decided to accept the exposure \
                 (operator guide, ranked order)"
                    .into(),
            ),
            (ProfileSetting::Open, false) => Ok(()),
            _ if self.open_note.is_some() => {
                Err("rank open_note is only read with profile = \"open\"".into())
            }
            _ => Ok(()),
        }
    }
}

/// What a ranked run needs from the request ([`crate::core::RunOpts`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RankOpts {
    /// The weight table.
    pub weights: Weights,
    /// The profile that orders the answer. A table without `open` terms
    /// (`r1`) scores the same in both.
    pub profile: Profile,
    /// Record the verified documents ([`crate::core::SearchOutcome::verified`];
    /// a test hook, §7.4).
    pub trace: bool,
    /// The evaluation variant the request selected (`None`: the product's
    /// ranked order).
    pub eval: Option<EvalVariant>,
}

impl RankOpts {
    /// The default arm's table under `profile`.
    pub fn new(profile: Profile) -> Self {
        Self::with_weights(Weights::current(), profile)
    }

    /// `weights` under `profile`.
    pub fn with_weights(weights: Weights, profile: Profile) -> Self {
        RankOpts {
            weights,
            profile,
            trace: false,
            eval: None,
        }
    }

    /// Whether this run reads the `open`-only inputs: the profile is
    /// `open` and the table has `open` terms.
    pub fn reads_open(&self) -> bool {
        self.profile == Profile::Open && self.weights.has_open_terms()
    }

    /// The evaluation variant's table under `profile` (already resolved
    /// by [`EvalVariant::profile`]): its base table ([`EvalVariant::base`]:
    /// the default arm's, the only arm that serves evaluation variants,
    /// unless `weights` names a version, which may be the current one)
    /// changed by its score
    /// variant.
    pub fn with_eval(profile: Profile, eval: EvalVariant) -> Self {
        RankOpts {
            weights: eval.score.weights(eval.base()),
            profile,
            trace: false,
            eval: Some(eval),
        }
    }
}

/// The envelope's `rank` field (§4.6), present only when `order` is
/// `rank`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RankInfo {
    /// The profile that ordered this answer.
    pub profile: Profile,
    /// The weight table's version (the base table's, also under an
    /// evaluation variant).
    pub version: &'static str,
    /// The evaluation variant that ordered this answer, as requested;
    /// absent on every other ranked answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eval: Option<EvalVariant>,
}

// ------------------------------------------------------ evaluation variants

/// The score of an evaluation variant (design §7.5 "BM25 alone", §2.2's
/// per-signal ablation). Each changes only the weight table: the same
/// inputs, the same fixed-point arithmetic, the same tie-break (§3.4).
///
/// An ablation zeroes **one term** of §3.2, which is one weight except for
/// two terms with a weight per outcome: the filename / path term
/// (`w_file` and `w_path`) and the category term (`w_src`, `w_test`,
/// `w_docs`; `vendored` and `generated` already score 0). Zeroing one of
/// those weights alone would not remove the signal but invert part of it
/// (a path match outranking a basename match, tests outranking source).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreVariant {
    /// The full table.
    #[default]
    Full,
    /// `M_bm25` alone: every weight 0 but `w_bm25` (`K1`, `B`, `avgdl` and
    /// the caps kept).
    Bm25,
    /// `S(d)` zeroed (`w_intr`).
    NoIntrinsic,
    /// The BM25 content term zeroed (`w_bm25`).
    NoBm25,
    /// Whole word zeroed (`w_word`).
    NoWord,
    /// Case-exact zeroed (`w_case`).
    NoCase,
    /// Definition zeroed (`w_def`, both profiles). It moves only a group
    /// the term scores: on a nav-available generation, a path with a
    /// grammar, and a non-empty match of a positive atom in the group's
    /// first `span_lines` matching lines that lies inside the name span of
    /// a definition in the doc's nav record ([`Spans::in_defs`]). On an
    /// index built without nav it equals the full table. (Variants are
    /// taken over the table `rank_eval.weights` names, by default the
    /// default arm's, `r2`; over `r1`, whose `w_def` is 0, it equals the
    /// full table.)
    NoDefinition,
    /// The filename / path term zeroed (`w_file` and `w_path`).
    NoFilename,
    /// The category term zeroed (`w_src`, `w_test`, `w_docs`).
    NoCategory,
    /// Default branch zeroed (`w_defref`).
    NoDefaultBranch,
    /// Depth zeroed (`w_depth`).
    NoDepth,
    /// Ref recency zeroed (`w_rec`; 0 in `r1` and `r2`, so identical to
    /// the full table until R3 builds the term).
    NoRecency,
    /// The duplicate term zeroed (`w_dup`; `open` only, so identical to
    /// the full table under `strict`).
    NoDuplicates,
    /// The corpus statistics off (`open_corpus`): under `open`, BM25 with
    /// idf 1 and the fixed `avgdl`, as under `strict`. idf and `avgdl` are
    /// one signal of §2.2 ("BM25 corpus statistics"), so one ablation.
    /// Identical to the full table under `strict`.
    NoCorpusStats,
}

impl ScoreVariant {
    /// Every variant, in declaration order.
    pub const ALL: [ScoreVariant; 14] = [
        ScoreVariant::Full,
        ScoreVariant::Bm25,
        ScoreVariant::NoIntrinsic,
        ScoreVariant::NoBm25,
        ScoreVariant::NoWord,
        ScoreVariant::NoCase,
        ScoreVariant::NoDefinition,
        ScoreVariant::NoFilename,
        ScoreVariant::NoCategory,
        ScoreVariant::NoDefaultBranch,
        ScoreVariant::NoDepth,
        ScoreVariant::NoRecency,
        ScoreVariant::NoDuplicates,
        ScoreVariant::NoCorpusStats,
    ];

    fn is_full(&self) -> bool {
        *self == ScoreVariant::Full
    }

    /// `base` with this variant's terms zeroed. The version string stays
    /// `base`'s: the envelope names the variant beside it ([`RankInfo`]).
    ///
    /// R1 and R2 run phase A only (§4.2: no bound, no early stop), so
    /// every variant is exact by exhaustion. `bm25` keeps `open_corpus`:
    /// under `open` it is BM25 with the corpus idf and `avgdl`, under
    /// `strict` BM25 with idf 1 and the fixed `avgdl`.
    // TODO(ranking R4): phase B's `ub` (§4.3) must be built from the
    // variant's own table (its `M_max`, `Pr_max`, `D_max`), or the variant
    // must fall back to phase A and say so; never the full table's bound.
    pub fn weights(self, base: Weights) -> Weights {
        let mut w = base;
        match self {
            ScoreVariant::Full => {}
            ScoreVariant::Bm25 => {
                w = Weights {
                    w_intr: 0,
                    w_word: 0,
                    w_case: 0,
                    w_def: 0,
                    w_file: 0,
                    w_path: 0,
                    w_src: 0,
                    w_test: 0,
                    w_docs: 0,
                    w_defref: 0,
                    w_depth: 0,
                    w_rec: 0,
                    w_dup: 0,
                    ..base
                };
            }
            ScoreVariant::NoIntrinsic => w.w_intr = 0,
            ScoreVariant::NoBm25 => w.w_bm25 = 0,
            ScoreVariant::NoWord => w.w_word = 0,
            ScoreVariant::NoCase => w.w_case = 0,
            ScoreVariant::NoDefinition => w.w_def = 0,
            ScoreVariant::NoFilename => {
                w.w_file = 0;
                w.w_path = 0;
            }
            ScoreVariant::NoCategory => {
                w.w_src = 0;
                w.w_test = 0;
                w.w_docs = 0;
            }
            ScoreVariant::NoDefaultBranch => w.w_defref = 0,
            ScoreVariant::NoDepth => w.w_depth = 0,
            ScoreVariant::NoRecency => w.w_rec = 0,
            ScoreVariant::NoDuplicates => w.w_dup = 0,
            ScoreVariant::NoCorpusStats => w.open_corpus = false,
        }
        w
    }
}

/// A whole weight table named by version, asked for by `rank_eval`'s
/// `weights` (design §7.8; backlog R36 for `r1`, R38 for naming the
/// current one). Every version the server has is named, the current one
/// ([`Weights::current`]) included: an absent `weights` means "whatever
/// table is current", a named one means that table, so a pinned request
/// keeps its meaning (or is refused) when a newer table ships. A version
/// added to the server is added here too (`rank_eval.rs` refuses a
/// current table that cannot be named).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeightVersion {
    /// [`R1`], byte for byte the table `search_ranked1` serves. It has no
    /// `open`-only input (no duplicate count, no corpus statistic) and no
    /// definition term (`w_def` 0), so under it `strict` and `open` score
    /// identically and an `open` cursor binds no generation.
    R1,
    /// [`R2`], the default arm's table today: the answer is the one a
    /// request without `rank_eval` gets (rows, order, counts, truncation,
    /// `rank.version`, the generation an `open` cursor binds), except that
    /// `rank.eval` echoes the selection and the cursor binds it.
    R2,
}

impl WeightVersion {
    /// Every version, oldest first.
    pub const ALL: [WeightVersion; 2] = [WeightVersion::R1, WeightVersion::R2];

    /// The table. Each version names its own constant, never
    /// [`Weights::current`], so `r2` stays `r2` after `r3` ships.
    pub fn table(self) -> Weights {
        match self {
            WeightVersion::R1 => R1,
            WeightVersion::R2 => R2,
        }
    }
}

/// `search_code`'s `rank_eval` argument: an evaluation system of design
/// §7.5 and §2.2, served only with `[serve.rank] eval_variants = true`,
/// on the default arm, to agent transports (`/v1`, MCP); everywhere else
/// the argument is the unknown field it always was (`tools.rs`). It never
/// appears in a schema, the instructions or a golden.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalVariant {
    /// The whole base table (default: the default arm's,
    /// [`Weights::current`], unnamed; naming the current version gives
    /// the same table, pinned). Composes with `score` (the variant is taken
    /// over this table: `bm25` under `r1` keeps `r1`'s fixed `avgdl` and
    /// idf 1 in both profiles, since `r1` has no `open_corpus`) and with
    /// `profile`. The answer's `rank.version` names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weights: Option<WeightVersion>,
    /// The score variant (default: the full table).
    #[serde(default, skip_serializing_if = "ScoreVariant::is_full")]
    pub score: ScoreVariant,
    /// A forced profile (default: resolved as for any ranked request,
    /// §5.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<Profile>,
}

/// Why a forced `open` profile was refused ([`EvalVariant::profile`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForcedOpenRefused {
    /// `[serve.rank] profile` is not `auto`: refused for every caller, so
    /// the refusal says nothing about anyone's view.
    Setting,
    /// Under `auto`, the caller's view is not every live ref with no
    /// shortfall (or is unknown): the bit `rank.profile` already carries
    /// under `auto` (§5.2), and nothing more.
    View,
}

impl EvalVariant {
    /// Whether the variant selects anything (an empty `rank_eval` is
    /// refused).
    pub fn is_empty(&self) -> bool {
        self.weights.is_none() && self.score == ScoreVariant::Full && self.profile.is_none()
    }

    /// The table the score variant is taken over: `weights`'s, or the
    /// default arm's when it names none.
    pub fn base(&self) -> Weights {
        self.weights
            .map_or(Weights::current(), WeightVersion::table)
    }

    /// The profile that orders the answer: the forced one, or `setting`'s
    /// resolution (§5.1). A forced `strict` is always served. A forced
    /// `open` is served only under `profile = "auto"` to a caller whose
    /// whole view is every live ref with no shortfall (`full_view ==
    /// Some(true)`, D53's per-caller rule), so statistics of hidden
    /// repositories never shape what a restricted caller sees. Under
    /// `strict` or the `open` opt-in it is refused for everyone: there the
    /// profile name is constant, and a refusal that depended on the view
    /// would hand back the bit the setting removes.
    pub fn profile(
        &self,
        setting: ProfileSetting,
        full_view: Option<bool>,
    ) -> Result<Profile, ForcedOpenRefused> {
        match self.profile {
            None => Ok(setting.resolve(full_view)),
            Some(Profile::Strict) => Ok(Profile::Strict),
            Some(Profile::Open) => match setting {
                ProfileSetting::Auto if full_view == Some(true) => Ok(Profile::Open),
                ProfileSetting::Auto => Err(ForcedOpenRefused::View),
                ProfileSetting::Strict | ProfileSetting::Open => Err(ForcedOpenRefused::Setting),
            },
        }
    }
}

// ------------------------------------------------------------------ S(d)

/// The generated markers of §3.2 [T], matched case-sensitively as bytes.
pub const GENERATED_MARKERS: [&str; 5] = [
    "Code generated",
    "DO NOT EDIT",
    "@generated",
    "autogenerated",
    "auto-generated",
];

/// `noise_int(d)` (§3.2): the longest line exceeds `w.long_line` bytes, or
/// a generated marker lies within the first `w.marker_window` bytes.
pub fn intrinsic_noise(w: &Weights, content: &[u8]) -> bool {
    let head = &content[..content.len().min(w.marker_window)];
    if GENERATED_MARKERS
        .iter()
        .any(|m| memchr::memmem::find(head, m.as_bytes()).is_some())
    {
        return true;
    }
    lanternfish_core::split_lines(content).any(|(_, l)| l.len() > w.long_line)
}

/// `S(d) = W_INTR × (1 − noise_int(d))`.
pub fn static_score(w: &Weights, noise: bool) -> u64 {
    if noise { 0 } else { w.w_intr }
}

/// `dl`: the doc's line count (contracts §3), capped.
pub fn doc_lines(w: &Weights, content: &[u8]) -> u64 {
    (lanternfish_core::split_lines(content).count() as u64).min(w.dl_cap)
}

// ------------------------------------------------------------------ BM25

/// `M_bm25` of §3.2 under `strict`: `idf = ONE` for every positive atom
/// and `avgdl = w.avgdl`. `tfs` holds one matching-line count per
/// positive atom (0 for an atom that does not match the doc); `dl` is the
/// capped line count. `0` when there is no positive atom.
pub fn bm25(w: &Weights, tfs: &[u64], dl: u64) -> u64 {
    bm25_with(w, &vec![ONE; tfs.len()], tfs, dl, w.avgdl)
}

/// `M_bm25` with explicit idfs (scaled by [`SCALE`], each at least
/// [`ONE`]) and `avgdl` (lines, at least 1). `open` passes the corpus
/// values here (R2: [`idf`], [`LiveStats::avgdl`]). The sums are exact and the numerator is multiplied
/// out before the one truncating division (§3.2 evaluation order).
pub fn bm25_with(w: &Weights, idfs: &[u64], tfs: &[u64], dl: u64, avgdl: u64) -> u64 {
    debug_assert_eq!(idfs.len(), tfs.len());
    if tfs.is_empty() {
        return 0;
    }
    let avgdl = avgdl.max(1);
    // 1 − B + B × dl / avgdl, scaled.
    let ratio = dl * SCALE / avgdl;
    let norm = SCALE - w.b + w.b * ratio / SCALE;
    let mut num: u128 = 0;
    let mut den: u128 = 0;
    for (&idf, &tf) in idfs.iter().zip(tfs) {
        let idf = idf.max(ONE);
        // tfn = tf × (K1 + 1) / (tf + K1 × norm), scaled.
        let d = tf * SCALE + w.k1 * norm / SCALE;
        let tfn = (tf * SCALE * (w.k1 + SCALE)).checked_div(d).unwrap_or(0);
        num += u128::from(idf) * u128::from(tfn);
        den += u128::from(idf) * u128::from(w.k1 + SCALE);
    }
    (u128::from(w.w_bm25) * num / den) as u64
}

/// `floor(256 × log2(1 + i / 256))` for `i` in 0..256, generated once
/// and committed (§3.3) so `log2` is identical on every platform.
pub const LOG2_FRAC: [u8; 256] = [
    0, 1, 2, 4, 5, 7, 8, 9, 11, 12, 14, 15, 16, 18, 19, 21, //
    22, 23, 25, 26, 27, 29, 30, 31, 33, 34, 35, 37, 38, 39, 40, 42, //
    43, 44, 46, 47, 48, 49, 51, 52, 53, 54, 56, 57, 58, 59, 61, 62, //
    63, 64, 65, 67, 68, 69, 70, 71, 73, 74, 75, 76, 77, 78, 80, 81, //
    82, 83, 84, 85, 87, 88, 89, 90, 91, 92, 93, 94, 96, 97, 98, 99, //
    100, 101, 102, 103, 104, 105, 106, 108, 109, 110, 111, 112, 113, 114, 115, 116, //
    117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128, 129, 131, 132, 133, //
    134, 135, 136, 137, 138, 139, 140, 140, 141, 142, 143, 144, 145, 146, 147, 148, //
    149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 162, 162, 163, //
    164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 173, 174, 175, 176, 177, 178, //
    179, 180, 181, 181, 182, 183, 184, 185, 186, 187, 188, 188, 189, 190, 191, 192, //
    193, 194, 194, 195, 196, 197, 198, 199, 200, 200, 201, 202, 203, 204, 205, 205, //
    206, 207, 208, 209, 209, 210, 211, 212, 213, 214, 214, 215, 216, 217, 218, 218, //
    219, 220, 221, 222, 222, 223, 224, 225, 225, 226, 227, 228, 229, 229, 230, 231, //
    232, 232, 233, 234, 235, 235, 236, 237, 238, 239, 239, 240, 241, 242, 242, 243, //
    244, 245, 245, 246, 247, 247, 248, 249, 250, 250, 251, 252, 253, 253, 254, 255, //
];

/// `log2(x)` in units of 1/256 for `x >= 1` (`ilog2` plus the 8-bit
/// fraction of [`LOG2_FRAC`], §3.3); `0` for `x = 0`. Shift left by 2 for
/// the [`SCALE`] of an idf. Read by `open`'s idf and duplicate term (R2);
/// no `strict` term reads it.
pub fn log2_q8(x: u64) -> u64 {
    if x == 0 {
        return 0;
    }
    let e = x.ilog2();
    // The 8 bits after the leading one.
    let frac = if e >= 8 {
        (x >> (e - 8)) & 0xff
    } else {
        (x << (8 - e)) & 0xff
    };
    u64::from(e) * 256 + u64::from(LOG2_FRAC[frac as usize])
}

// ------------------------------------------------------- open-only (R2)

/// `idf_i` under `open` (§3.2), scaled by [`SCALE`]: `max(ONE, log2(1 +
/// (N − df + 0.5) / (df + 0.5)))` with `N` the generation's live docs and
/// `df` the atom's candidates among them (`N` for a full scan). The
/// argument is `(2N + 2) / (2 df + 1)`, at least 1 because `df <= N`; it is
/// taken as one truncating division scaled by 2^16, so the `log2` has 16
/// bits of fraction to read before the 8-bit table. `df` above `N` is
/// read as `N`.
pub fn idf(n: u64, df: u64) -> u64 {
    let df = df.min(n);
    let num = (u128::from(n) * 2 + 2) << 16;
    let x = (num / (u128::from(df) * 2 + 1)) as u64;
    let raw = (log2_q8(x) - 16 * 256) << 2;
    raw.max(ONE)
}

/// The duplicate term under `open` (§3.2): `W_DUP × 1 / (1 +
/// log2(repos))`, with `repos` the distinct repos among every live
/// occurrence of the doc (at least 1).
pub fn dup_term(w: &Weights, repos: u64) -> u64 {
    w.w_dup * SCALE / (SCALE + (log2_q8(repos.max(1)) << 2))
}

/// The generation's live docs and their total capped line count (§2.4,
/// §3.2): the docs with an occurrence on a live ref, so never a doc that
/// sits only on a deleted ref or a tombstoned path until the next merge.
/// A function of the generation; `open` only.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveStats {
    /// The live docs (`Generation::docs_of_refs` over every live ref).
    pub docs: std::sync::Arc<roaring::RoaringBitmap>,
    /// Σ min(`dl`, [`DL_CAP`]) over them.
    pub lines: u64,
}

impl LiveStats {
    /// `N`.
    pub fn n(&self) -> u64 {
        self.docs.len()
    }

    /// `avgdl`: the mean capped line count, rounded down, at least 1.
    pub fn avgdl(&self) -> u64 {
        self.lines.checked_div(self.n()).unwrap_or(0).max(1)
    }

    /// `df` of an atom: its pre-ACL candidates among the live docs, or
    /// `N` for a full scan (`None`).
    pub fn df(&self, cands: Option<&roaring::RoaringBitmap>) -> u64 {
        match cands {
            Some(c) => c.intersection_len(&self.docs),
            None => self.n(),
        }
    }
}

/// The `open` BM25 inputs of one request (R2): one idf per positive atom
/// and the live `avgdl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCorpus {
    /// `idf_i` per positive atom, in atom order.
    pub idfs: Vec<u64>,
    /// `avgdl` over the live docs.
    pub avgdl: u64,
}

// ----------------------------------------------------------------- spans

/// The bytes of an ASCII identifier (`[A-Za-z0-9_]`, nav.md §3.2).
fn ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Is `line[s..e]` a whole word (nav.md §3.2)? Where the span's first
/// (last) byte is an identifier byte, the byte before (after) it must not
/// be one; the line's edges are boundaries. An empty span never is.
pub fn whole_word(line: &[u8], s: usize, e: usize) -> bool {
    if s >= e {
        return false;
    }
    let start = !ident(line[s]) || s == 0 || !ident(line[s - 1]);
    let end = !ident(line[e - 1]) || e == line.len() || !ident(line[e]);
    start && end
}

/// One positive atom's span finder.
#[derive(Debug, Clone)]
struct AtomSpans {
    re: Regex,
    /// The pattern's bytes, for a case-insensitive literal (the case term).
    ci_literal: Option<Vec<u8>>,
}

/// The positive atoms of a program, compiled for spans and path matches.
#[derive(Debug, Clone)]
pub struct Spans {
    atoms: Vec<AtomSpans>,
}

/// The doc-level match flags of §3.2.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpanFlags {
    /// Some span is a whole word.
    pub word: bool,
    /// Some span of a case-insensitive literal equals its pattern.
    pub case: bool,
}

impl Spans {
    /// Compile `prog`'s positive atoms. The regex is the verifier's
    /// per-line regex (`effective_regex`, the same size limits), so an
    /// admitted pattern compiles here too.
    pub fn new(prog: &Program) -> anyhow::Result<Self> {
        let mut atoms = Vec::new();
        for (i, q) in prog.atoms().iter().enumerate() {
            if !prog.is_positive(i) {
                continue;
            }
            let re = RegexBuilder::new(&q.effective_regex())
                .size_limit(lanternfish_index::search::VERIFIER_SIZE_LIMIT)
                .dfa_size_limit(lanternfish_index::search::VERIFIER_DFA_SIZE_LIMIT)
                .build()?;
            let ci_literal = (!q.is_regex && !q.case_sensitive).then(|| q.pattern.clone().into());
            atoms.push(AtomSpans { re, ci_literal });
        }
        Ok(Spans { atoms })
    }

    /// The whole-word and case-exact flags over the first `w.span_lines`
    /// of `lines` (the group's matched lines, ascending, as byte ranges of
    /// `content`).
    pub fn flags(
        &self,
        w: &Weights,
        content: &[u8],
        lines: &BTreeMap<u64, Range<usize>>,
    ) -> SpanFlags {
        let mut f = SpanFlags::default();
        for r in lines.values().take(w.span_lines) {
            let line = &content[r.clone()];
            for a in &self.atoms {
                for m in a.re.find_iter(line) {
                    if !f.word && whole_word(line, m.start(), m.end()) {
                        f.word = true;
                    }
                    if !f.case && a.ci_literal.as_deref() == Some(m.as_bytes()) {
                        f.case = true;
                    }
                    if f.word && (f.case || a.ci_literal.is_none()) {
                        break;
                    }
                }
            }
            if f.word && f.case {
                break;
            }
        }
        f
    }

    /// The definition term's test (R2, §3.2): does some non-empty span of
    /// a positive atom, in the first `w.span_lines` of `lines`, lie inside
    /// the name span of one of `defs` (byte ranges of `content`)?
    pub fn in_defs(
        &self,
        w: &Weights,
        content: &[u8],
        lines: &BTreeMap<u64, Range<usize>>,
        defs: &[Range<usize>],
    ) -> bool {
        if defs.is_empty() {
            return false;
        }
        for r in lines.values().take(w.span_lines) {
            let line = &content[r.clone()];
            for a in &self.atoms {
                for m in a.re.find_iter(line) {
                    if m.start() == m.end() {
                        continue;
                    }
                    let (s, e) = (r.start + m.start(), r.start + m.end());
                    if defs.iter().any(|d| d.start <= s && e <= d.end) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// The filename / path term: `w_file` if a positive atom matches the
    /// basename of `path`, else `w_path` if one matches the path.
    pub fn path_term(&self, w: &Weights, path: &str) -> u64 {
        let base = path.rsplit('/').next().unwrap_or(path).as_bytes();
        if self.atoms.iter().any(|a| a.re.is_match(base)) {
            w.w_file
        } else if self.atoms.iter().any(|a| a.re.is_match(path.as_bytes())) {
            w.w_path
        } else {
            0
        }
    }
}

/// The doc-level content part of `M(g)`: BM25 (with `open`'s corpus
/// inputs when given, R2) plus whole word and case-exact. The definition
/// term is per group ([`Spans::in_defs`]): it depends on the grammar of
/// the group's path.
pub fn content_term(
    w: &Weights,
    tfs: &[u64],
    dl: u64,
    corpus: Option<&OpenCorpus>,
    f: SpanFlags,
) -> u64 {
    let bm = match corpus {
        Some(c) => bm25_with(w, &c.idfs, tfs, dl, c.avgdl),
        None => bm25(w, tfs, dl),
    };
    bm + if f.word { w.w_word } else { 0 } + if f.case { w.w_case } else { 0 }
}

// ------------------------------------------------------------------ Pr(g)

/// The path category of §3.2 (D42 item 4), first match wins. A row label
/// on ranked rows of the default arm (§4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// Vendored code.
    Vendored,
    /// Generated or built output.
    Generated,
    /// Tests and test data.
    Test,
    /// Documentation.
    Docs,
    /// Everything else.
    Source,
}

impl Category {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Category::Vendored => "vendored",
            Category::Generated => "generated",
            Category::Test => "test",
            Category::Docs => "docs",
            Category::Source => "source",
        }
    }

    /// The category's weight.
    pub fn weight(self, w: &Weights) -> u64 {
        match self {
            Category::Vendored | Category::Generated => 0,
            Category::Test => w.w_test,
            Category::Docs => w.w_docs,
            Category::Source => w.w_src,
        }
    }
}

const VENDORED_DIRS: [&str; 7] = [
    "vendor",
    "third_party",
    "third-party",
    "node_modules",
    "bower_components",
    "pods",
    "external",
];
const GENERATED_DIRS: [&str; 6] = ["dist", "build", "out", "target", "gen", "generated"];
const GENERATED_SUFFIXES: [&str; 7] = [
    ".pb.go",
    "_pb2.py",
    ".g.dart",
    ".designer.cs",
    ".min.js",
    ".min.css",
    ".map",
];
const TEST_DIRS: [&str; 6] = ["test", "tests", "__tests__", "spec", "testdata", "fixtures"];
const DOCS_DIRS: [&str; 2] = ["docs", "doc"];
const DOCS_SUFFIXES: [&str; 4] = [".md", ".rst", ".adoc", ".txt"];

/// The category of `path` (§3.2): ASCII lower-case comparison, directory
/// components for the segment rules, the last component for the basename
/// rules. The rules are taken as written: `*Test.java`, compared lower
/// case, also matches `Latest.java`.
pub fn category(path: &str) -> Category {
    let lower = path.to_ascii_lowercase();
    let (dirs, base) = match lower.rsplit_once('/') {
        Some((d, b)) => (d, b),
        None => ("", lower.as_str()),
    };
    let dir = |set: &[&str]| !dirs.is_empty() && dirs.split('/').any(|s| set.contains(&s));
    let ends = |set: &[&str]| set.iter().any(|s| base.ends_with(s));
    if dir(&VENDORED_DIRS) {
        return Category::Vendored;
    }
    if ends(&GENERATED_SUFFIXES)
        || base.contains("_generated.")
        || base.contains(".generated.")
        || dir(&GENERATED_DIRS)
    {
        return Category::Generated;
    }
    if dir(&TEST_DIRS)
        || base.contains("_test.")
        || (base.starts_with("test_") && base.ends_with(".py"))
        || base.contains(".test.")
        || base.contains(".spec.")
        || base.ends_with("test.java")
        || base.ends_with("tests.cs")
    {
        return Category::Test;
    }
    if dir(&DOCS_DIRS) || ends(&DOCS_SUFFIXES) {
        return Category::Docs;
    }
    Category::Source
}

/// `W_DEPTH × max(0, DEPTH_CAP − segments(p)) / DEPTH_CAP`.
pub fn depth_term(w: &Weights, path: &str) -> u64 {
    let segs = path.split('/').count() as u64;
    w.w_depth * w.depth_cap.saturating_sub(segs) / w.depth_cap.max(1)
}

/// `Pr(g)` of R1: category, default branch and depth.
pub fn prior(w: &Weights, path: &str, default_branch: bool) -> u64 {
    category(path).weight(w) + if default_branch { w.w_defref } else { 0 } + depth_term(w, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log2_table_matches_its_definition() {
        for (i, &v) in LOG2_FRAC.iter().enumerate() {
            let want = (256.0 * (1.0 + i as f64 / 256.0).log2()).floor() as u8;
            assert_eq!(v, want, "{i}");
        }
        assert_eq!(log2_q8(1), 0);
        assert_eq!(log2_q8(2), 256);
        assert_eq!(log2_q8(1024), 10 * 256);
        assert_eq!(log2_q8(3), 256 + u64::from(LOG2_FRAC[128]));
        assert_eq!(log2_q8(0), 0);
        // Monotone.
        let mut prev = 0;
        for x in 1..100_000u64 {
            let v = log2_q8(x);
            assert!(v >= prev, "{x}");
            prev = v;
        }
    }

    #[test]
    fn bm25_is_bounded_and_defined_in_the_degenerate_cases() {
        let w = R1;
        // n = 0: no positive content atom.
        assert_eq!(bm25(&w, &[], 10), 0);
        // tf 0 and dl 0 (an empty doc).
        assert_eq!(bm25(&w, &[0], 0), 0);
        // One line, one match.
        let one = bm25(&w, &[1], 1);
        assert!(one > 0 && one < w.w_bm25, "{one}");
        // More matches never score less; longer docs never score more.
        assert!(bm25(&w, &[5], 100) >= bm25(&w, &[1], 100));
        assert!(bm25(&w, &[5], 100) >= bm25(&w, &[5], 1000));
        // The cap holds at the extremes.
        assert!(bm25(&w, &[w.dl_cap], w.dl_cap) < w.w_bm25);
        assert!(bm25(&w, &[w.dl_cap, w.dl_cap, 0], 1) < w.w_bm25);
        // Idfs that would truncate to 0 are floored at ONE: defined.
        assert_eq!(bm25_with(&w, &[0, 0], &[3, 0], 50, 0), {
            bm25_with(&w, &[ONE, ONE], &[3, 0], 50, 1)
        });
    }

    #[test]
    fn categories_follow_the_rule_table() {
        for (p, c) in [
            ("src/main.go", Category::Source),
            ("vendor/x/y.go", Category::Vendored),
            ("a/Pods/b.m", Category::Vendored),
            ("node_modules/test/x.js", Category::Vendored),
            ("api/x.pb.go", Category::Generated),
            ("web/app.min.js", Category::Generated),
            ("build/out.c", Category::Generated),
            ("x/foo_generated.go", Category::Generated),
            ("src/foo_test.go", Category::Test),
            ("tests/a.rs", Category::Test),
            ("test_x.py", Category::Test),
            ("a/FooTest.java", Category::Test),
            ("a/Latest.java", Category::Test),
            ("a/b.spec.ts", Category::Test),
            ("README.md", Category::Docs),
            ("docs/a.go", Category::Docs),
            ("notes.TXT", Category::Docs),
            // A basename equal to a directory name is not a segment.
            ("vendor", Category::Source),
            ("src/test", Category::Source),
        ] {
            assert_eq!(category(p), c, "{p}");
        }
    }

    #[test]
    fn whole_word_boundaries() {
        let l = b"foo fooBar _foo x.foo";
        assert!(whole_word(l, 0, 3));
        assert!(!whole_word(l, 4, 7));
        assert!(!whole_word(l, 12, 15));
        assert!(whole_word(l, 18, 21));
        assert!(!whole_word(l, 3, 3));
        // A non-identifier edge byte is a boundary itself.
        assert!(whole_word(b"a.b", 1, 2));
    }

    #[test]
    fn depth_and_noise() {
        let w = R1;
        assert_eq!(depth_term(&w, "a.go"), 50 * 15 / 16);
        assert_eq!(depth_term(&w, "a/b.go"), 50 * 14 / 16);
        assert_eq!(depth_term(&w, &"a/".repeat(20)), 0);
        assert!(!intrinsic_noise(&w, b"fn main() {}\n"));
        assert!(intrinsic_noise(
            &w,
            b"// Code generated by x. DO NOT EDIT.\n"
        ));
        assert!(intrinsic_noise(&w, &[b'x'; 1001]));
        assert!(!intrinsic_noise(&w, &[b'x'; 1000]));
        let mut late = vec![b'\n'; 1020];
        late.extend_from_slice(b"@generated\n");
        assert!(!intrinsic_noise(&w, &late), "marker past the window");
        assert_eq!(doc_lines(&w, b""), 0);
        assert_eq!(doc_lines(&w, b"a\nb\n"), 2);
        assert_eq!(doc_lines(&w, b"a\nb"), 2);
    }

    #[test]
    fn r1_is_unchanged_and_r2_extends_it() {
        // `r1` as measured (rank-r1); its serialized table has no R2 key.
        let j = serde_json::to_value(R1).unwrap();
        assert!(j.get("w_dup").is_none() && j.get("open_corpus").is_none());
        assert!(!R1.has_open_terms());
        assert_eq!((R1.w_def, R1.w_rec, R1.w_dup), (0, 0, 0));
        let r2 = Weights {
            version: "r1",
            w_def: 0,
            w_dup: 0,
            open_corpus: false,
            ..R2
        };
        assert_eq!(r2, R1, "r2 differs from r1 only in the R2 terms");
        assert!(R2.has_open_terms());
        let j = serde_json::to_value(R2).unwrap();
        assert_eq!(j["w_dup"], 100);
        assert_eq!(j["open_corpus"], true);
    }

    #[test]
    fn idf_and_duplicates_by_hand() {
        // N = 10, df = 1: (2·10 + 2) / (2·1 + 1) = 22/3 = 7.33;
        // log2 7.33 = 2.874: x = 22·65536/3 = 480597 (truncated);
        // ilog2 = 18, the 8 bits after the leading one are
        // (480597 >> 10) & 255 = 469 & 255 = 213, LOG2_FRAC[213] = 223:
        // log2_q8 = 18·256 + 223 = 4831; less 16·256 = 735; × 4 = 2940
        // (2.871 in units of 1024).
        assert_eq!(idf(10, 1), 2940);
        // A full-scan atom (df = N) and every atom at or above about N/2
        // floor at ONE; so does N = 0.
        assert_eq!(idf(10, 10), ONE);
        assert_eq!(idf(10, 5), ONE);
        assert_eq!(idf(0, 0), ONE);
        assert_eq!(idf(1, 1), ONE);
        // df above N reads as N.
        assert_eq!(idf(10, 99), ONE);
        // Rarer atoms weigh more; the largest N stays in range.
        assert!(idf(1000, 1) > idf(1000, 10));
        assert!(idf(u64::from(u32::MAX), 0) > idf(1000, 0));
        // Duplicates: 1 repo W_DUP, 2 repos half, 4 a third.
        assert_eq!(dup_term(&R2, 1), 100);
        assert_eq!(dup_term(&R2, 0), 100);
        assert_eq!(dup_term(&R2, 2), 50);
        assert_eq!(dup_term(&R2, 4), 33);
        // 3 repos: log2_q8(3) = 256 + 149 = 405; 100·1024 / (1024 + 1620).
        assert_eq!(dup_term(&R2, 3), 100 * 1024 / (1024 + 1620));
        assert_eq!(dup_term(&R1, 3), 0);
    }

    #[test]
    fn live_stats_and_df() {
        let docs: roaring::RoaringBitmap = [1u32, 3, 5, 7].into_iter().collect();
        let st = LiveStats {
            docs: std::sync::Arc::new(docs),
            lines: 10,
        };
        assert_eq!(st.n(), 4);
        assert_eq!(st.avgdl(), 2);
        let c: roaring::RoaringBitmap = [0u32, 1, 2, 3].into_iter().collect();
        assert_eq!(st.df(Some(&c)), 2);
        assert_eq!(st.df(None), 4);
        let empty = LiveStats {
            docs: Default::default(),
            lines: 0,
        };
        assert_eq!(empty.avgdl(), 1);
        let short = LiveStats { lines: 1, ..st };
        assert_eq!(short.avgdl(), 1, "floored at one line");
    }

    #[test]
    fn config_validation() {
        let mut c = RankConfig::default();
        assert!(c.validate().is_ok());
        c.profile = ProfileSetting::Open;
        assert!(c.validate().is_err());
        c.open_note = Some("  ".into());
        assert!(c.validate().is_err());
        c.open_note = Some("ops, ticket 12".into());
        assert!(c.validate().is_ok());
        c.profile = ProfileSetting::Strict;
        assert!(c.validate().is_err());
        // A blank note is refused too: a note set means the opt-in is on.
        c.open_note = Some("  ".into());
        assert!(c.validate().is_err());
        c.profile = ProfileSetting::Auto;
        assert!(c.validate().is_err());
        let c = RankConfig {
            enabled: false,
            default_order: Order::Rank,
            ..RankConfig::default()
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn auto_fails_closed() {
        use ProfileSetting::*;
        assert_eq!(Auto.resolve(Some(true)), Profile::Open);
        assert_eq!(Auto.resolve(Some(false)), Profile::Strict);
        assert_eq!(Auto.resolve(None), Profile::Strict);
        assert_eq!(Strict.resolve(Some(true)), Profile::Strict);
        assert_eq!(Open.resolve(None), Profile::Open);
    }

    #[test]
    fn d_max_is_the_sum_of_the_maxima() {
        assert_eq!(R1.m_max(), 400 + 300 + 100 + 250);
        assert_eq!(R1.pr_max(), 300 + 100 + 50);
        assert_eq!(Weights::all_zero().d_max(Profile::Open), 0);
        assert_eq!(R1.d_max(Profile::Open), R1.d_max(Profile::Strict));
        assert_eq!(R2.m_max(), 400 + 300 + 100 + 400 + 250);
        assert_eq!(R2.d_max(Profile::Strict), R2.m_max() + R2.pr_max());
        assert_eq!(R2.d_max(Profile::Open), R2.m_max() + R2.pr_max() + 100);
    }
}

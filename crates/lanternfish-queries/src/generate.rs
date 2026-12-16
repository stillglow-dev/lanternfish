//! Seeded, deterministic generators for query classes C1–C10.
//!
//! Generation is propose → validate → measure → accept, in rounds:
//!
//! 1. **Propose.** Each class proposes `oversample ×` the queries it still
//!    needs, from pass-1 statistics ([`crate::corpus::sample`]): identifier
//!    df, qualified names and a reservoir of lines. Every proposal has a
//!    dedup key, so dev and held-out never share a query and nothing is
//!    proposed twice.
//! 2. **Validate.** Proposals must pass [`crate::dialect`] with no errors and
//!    no semantic issues.
//! 3. **Measure.** One pass ([`crate::corpus::measure`]) computes the exact
//!    df and occurrence count of every proposal. Token df only guides
//!    proposals: a literal also matches inside longer tokens
//!    (`Handler` in `healthHandler`), so placement uses measured numbers.
//! 4. **Accept.** Each class accepts proposals whose measurement fits its
//!    band, in proposal order, until it has `dev + heldout` queries.
//!
//! A class that cannot fill after `max_rounds` returns what it has and
//! reports the shortfall. Accepted queries are shuffled and split into dev
//! and held-out; `k` alternates between `Some(k)` (top-k) and `None`
//! (exhaustive) within each split.
//!
//! Every random choice draws from a ChaCha8 stream derived from
//! `(seed, set, class, purpose, round)`, so resizing one class never changes
//! another, and the same inputs always produce byte-identical files.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use lanternfish_core::{
    DataLayout, Filters, Manifest, Query, QueryClass, query::write_queries_jsonl,
};
use rand::seq::{IndexedRandom, SliceRandom};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde::Serialize;

use crate::corpus::{self, CorpusStats, Measure, SampleConfig, literal_token_ok};
use crate::dialect::{self, Severity};
use crate::ident;

/// Inclusive df range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DfRange {
    /// Lower bound.
    pub lo: u64,
    /// Upper bound.
    pub hi: u64,
}

impl DfRange {
    /// `lo..=hi`.
    pub const fn new(lo: u64, hi: u64) -> Self {
        DfRange { lo, hi }
    }

    /// Whether `df` is inside the range.
    pub fn contains(self, df: u64) -> bool {
        (self.lo..=self.hi).contains(&df)
    }
}

impl std::str::FromStr for DfRange {
    type Err = anyhow::Error;

    /// `"lo:hi"` or `"lo..hi"` (both inclusive).
    fn from_str(s: &str) -> Result<Self> {
        let (a, b) = s
            .split_once(':')
            .or_else(|| s.split_once(".."))
            .with_context(|| format!("df range {s:?}: expected lo:hi"))?;
        let r = DfRange::new(a.trim().parse()?, b.trim().parse()?);
        if r.lo > r.hi {
            bail!("df range {s:?}: lo > hi");
        }
        Ok(r)
    }
}

/// Default C3 df cap. Calibrated on T0 (153,473 unique blobs, ~4.4
/// occurrences per blob) with rg truth for 40 sampled C3 dev queries: every
/// query with df ≤ 50,000 had at most 1.02M truth hits, under the harness's
/// default 2,000,000-hit budget; df 61k–113k reached 1.1–5.6M.
pub const DEFAULT_C3_MAX_DF: u64 = 50_000;
/// Default C7 df cap. Same calibration on 40 C7 dev queries: df ≤ 20,000
/// stayed at or below 1.0M hits; df 25k–31k already reached 2.2–2.8M and
/// df 117k–141k 18–33M.
pub const DEFAULT_C7_MAX_DF: u64 = 20_000;

/// df bands that place queries in classes (strategy §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bands {
    /// C1 rare identifier.
    pub c1: DfRange,
    /// C1 minimum identifier length.
    pub c1_min_len: usize,
    /// C2 medium literal.
    pub c2: DfRange,
    /// C3 "common": df at least this.
    pub c3_min_df: u64,
    /// C3 "short": patterns up to this many bytes …
    pub c3_short_max_len: usize,
    /// … with df at least this.
    pub c3_short_min_df: u64,
    /// C3 maximum df ([`DEFAULT_C3_MAX_DF`]; `None` = open-ended, as in
    /// the strategy). Keeps near-universal literals, whose exhaustive truth
    /// runs to millions of lines, out of generated sets.
    pub c3_max_df: Option<u64>,
    /// C7 maximum df ([`DEFAULT_C7_MAX_DF`]; `None` = open-ended). On T0
    /// some "no usable literal" shapes match 142k of 153k blobs (15-38M
    /// lines).
    pub c7_max_df: Option<u64>,
    /// C10 base-literal df range (before filtering).
    pub c10: DfRange,
}

impl Default for Bands {
    /// The strategy's bands: C1 df 1–10, C2 df 10²–10⁴, C3 df ≥ 10⁴ or
    /// ≤ 3 bytes with df ≥ 100; plus the C3 and C7 df caps that keep most
    /// generated exhaustive truth under the harness's hit budget.
    fn default() -> Self {
        Bands {
            c1: DfRange::new(1, 10),
            c1_min_len: 8,
            c2: DfRange::new(100, 10_000),
            c3_min_df: 10_000,
            c3_short_max_len: 3,
            c3_short_min_df: 100,
            c3_max_df: Some(DEFAULT_C3_MAX_DF),
            c7_max_df: Some(DEFAULT_C7_MAX_DF),
            c10: DfRange::new(2, 100_000),
        }
    }
}

/// Generator configuration.
#[derive(Debug, Clone, Serialize)]
pub struct GenConfig {
    /// Query-set name, by convention the tier (`queries/<set>/…`).
    pub set: String,
    /// Master seed.
    pub seed: u64,
    /// Dev queries per class.
    pub dev: usize,
    /// Held-out queries per class.
    pub heldout: usize,
    /// Classes to generate.
    pub classes: Vec<QueryClass>,
    /// The k used by top-k queries.
    pub k: usize,
    /// Class bands.
    pub bands: Bands,
    /// Proposals per missing query per round.
    pub oversample: usize,
    /// Measurement rounds (each is one full corpus pass).
    pub max_rounds: usize,
    /// Pass-1 line reservoir size.
    pub reservoir: usize,
}

impl GenConfig {
    /// Defaults for a set: 150 dev + 150 held-out per active class, top-20.
    pub fn new(set: impl Into<String>) -> Self {
        GenConfig {
            set: set.into(),
            seed: 1,
            dev: 150,
            heldout: 150,
            classes: QueryClass::ACTIVE.to_vec(),
            k: 20,
            bands: Bands::default(),
            oversample: 4,
            max_rounds: 3,
            reservoir: 100_000,
        }
    }

    fn need(&self) -> usize {
        self.dev + self.heldout
    }
}

/// Measured numbers recorded for each generated query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueryMeasure {
    /// df (matching unique blobs passing the filters). For C10 queries
    /// filtered to several repos this is the sum of per-repo blob counts, an
    /// upper bound when a blob occurs in more than one of those repos; see
    /// `blobs_exact`.
    pub blobs: u64,
    /// Whether `blobs` is exact.
    pub blobs_exact: bool,
    /// Matching `(repo, ref, path)` groups passing the filters (exact).
    pub occurrences: u64,
    /// Repos with at least one matching occurrence passing the filters.
    pub repos_with_hits: u64,
}

/// Per-class generation summary.
#[derive(Debug, Clone, Serialize)]
pub struct ClassReport {
    /// Class.
    pub class: QueryClass,
    /// Requested dev queries.
    pub requested_dev: usize,
    /// Requested held-out queries.
    pub requested_heldout: usize,
    /// Produced dev queries.
    pub dev: usize,
    /// Produced held-out queries.
    pub heldout: usize,
    /// Missing queries (requested − produced).
    pub shortfall: usize,
    /// Proposals made.
    pub proposed: usize,
    /// Proposals rejected by the dialect validator.
    pub rejected_dialect: usize,
    /// Proposals measured but outside the class band.
    pub rejected_band: usize,
    /// Rounds that proposed something for this class.
    pub rounds: usize,
    /// Smallest df among produced queries.
    pub df_min: Option<u64>,
    /// Median df among produced queries.
    pub df_median: Option<u64>,
    /// Largest df among produced queries.
    pub df_max: Option<u64>,
}

/// Whole-run summary, written as `report.json` next to the query files.
#[derive(Debug, Clone, Serialize)]
pub struct GenReport {
    /// The configuration used.
    pub config: GenConfig,
    /// Manifest tier.
    pub tier: String,
    /// Repos in the manifest.
    pub repos: u64,
    /// Refs in the manifest.
    pub refs: u64,
    /// Occurrences walked.
    pub occurrences: u64,
    /// Unique `Index` blobs (documents).
    pub unique_blobs: u64,
    /// Bytes of those blobs.
    pub content_bytes: u64,
    /// Distinct identifier tokens seen.
    pub distinct_tokens: u64,
    /// Lines in the reservoir.
    pub reservoir_lines: u64,
    /// Per-class summaries, in class order.
    pub classes: Vec<ClassReport>,
    /// Measurements by query id.
    pub queries: BTreeMap<String, QueryMeasure>,
}

/// Generated query sets.
#[derive(Debug, Clone)]
pub struct Generated {
    /// Dev queries by class.
    pub dev: BTreeMap<QueryClass, Vec<Query>>,
    /// Held-out queries by class.
    pub heldout: BTreeMap<QueryClass, Vec<Query>>,
    /// Summary.
    pub report: GenReport,
}

/// A proposal before measurement.
#[derive(Debug, Clone)]
struct Proposal {
    class: QueryClass,
    pattern: String,
    is_regex: bool,
    case_sensitive: bool,
}

impl Proposal {
    fn literal(class: QueryClass, pattern: impl Into<String>, case_sensitive: bool) -> Self {
        Proposal {
            class,
            pattern: pattern.into(),
            is_regex: false,
            case_sensitive,
        }
    }

    fn regex(class: QueryClass, pattern: impl Into<String>) -> Self {
        Proposal {
            class,
            pattern: pattern.into(),
            is_regex: true,
            case_sensitive: true,
        }
    }

    /// Dedup key: case-insensitive queries compare lowercased, and C9
    /// alternations compare as a sorted set of alternatives (each one is an
    /// escaped identifier, so splitting on `|` is exact).
    fn key(&self) -> String {
        let p = if self.class == QueryClass::C9 {
            let mut alts: Vec<&str> = self.pattern.split('|').collect();
            alts.sort_unstable();
            alts.join("|")
        } else if self.case_sensitive {
            self.pattern.clone()
        } else {
            self.pattern.to_ascii_lowercase()
        };
        format!("{}|{}|{p}", self.is_regex, self.case_sensitive)
    }

    fn to_query(&self, id: String) -> Query {
        Query {
            id,
            class: self.class,
            pattern: self.pattern.clone(),
            is_regex: self.is_regex,
            case_sensitive: self.case_sensitive,
            filters: Filters::default(),
            k: None,
        }
    }
}

#[derive(Debug, Clone)]
struct Accepted {
    query: Query,
    measure: QueryMeasure,
}

#[derive(Debug, Default)]
struct ClassState {
    accepted: Vec<Accepted>,
    seen: HashSet<String>,
    proposed: usize,
    rejected_dialect: usize,
    rejected_band: usize,
    rounds: usize,
}

/// FNV-1a over the stream's identity, mixed with the seed.
fn rng_for(seed: u64, set: &str, class: QueryClass, purpose: &str, round: usize) -> ChaCha8Rng {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in [set, class.as_str(), purpose, &round.to_string()] {
        for &b in part.as_bytes().iter().chain(b"\x1f") {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    ChaCha8Rng::seed_from_u64(h ^ seed.rotate_left(17))
}

/// Run pass 1, then generate.
pub fn generate(manifest: &Manifest, cfg: &GenConfig) -> Result<Generated> {
    let sample = SampleConfig {
        seed: cfg.seed,
        reservoir: cfg.reservoir,
        ..SampleConfig::default()
    };
    let stats = corpus::sample(manifest, &sample)?;
    generate_from_stats(manifest, &stats, cfg)
}

/// Generate from existing pass-1 statistics (they must come from `manifest`).
pub fn generate_from_stats(
    manifest: &Manifest,
    stats: &CorpusStats,
    cfg: &GenConfig,
) -> Result<Generated> {
    let mut classes: Vec<QueryClass> = cfg.classes.clone();
    classes.sort();
    classes.dedup();
    let mut state: BTreeMap<QueryClass, ClassState> = classes
        .iter()
        .map(|&c| (c, ClassState::default()))
        .collect();
    let pools = Pools::new(stats, &cfg.bands);

    for round in 0..cfg.max_rounds {
        let mut props: Vec<Proposal> = Vec::new();
        for (&class, st) in state.iter_mut() {
            let missing = cfg.need().saturating_sub(st.accepted.len());
            if missing == 0 {
                continue;
            }
            let want = missing * cfg.oversample.max(1);
            let mut rng = rng_for(cfg.seed, &cfg.set, class, "propose", round);
            let mut fresh = 0;
            for p in propose(class, &pools, stats, want, &mut rng) {
                if !st.seen.insert(p.key()) {
                    continue;
                }
                st.proposed += 1;
                fresh += 1;
                let probe = p.to_query("probe".into());
                if dialect::validate(&probe, Severity::Semantic).is_err() {
                    st.rejected_dialect += 1;
                    continue;
                }
                props.push(p);
            }
            if fresh > 0 {
                st.rounds += 1;
            }
        }
        if props.is_empty() {
            break;
        }
        let queries: Vec<Query> = props
            .iter()
            .enumerate()
            .map(|(i, p)| p.to_query(format!("probe-{i}")))
            .collect();
        let measures = corpus::measure(manifest, stats, &queries)?;
        let mut accept_rng: HashMap<QueryClass, ChaCha8Rng> = HashMap::new();
        for (p, m) in props.iter().zip(&measures) {
            let st = state
                .get_mut(&p.class)
                .context("proposal for an unrequested class")?;
            if st.accepted.len() >= cfg.need() {
                continue;
            }
            if !in_band(p, m, &cfg.bands) {
                st.rejected_band += 1;
                continue;
            }
            let rng = accept_rng
                .entry(p.class)
                .or_insert_with(|| rng_for(cfg.seed, &cfg.set, p.class, "accept", round));
            let variant = st.accepted.len();
            st.accepted
                .push(finish(p, m, stats, variant, rng).context("building accepted query")?);
        }
        if state.values().all(|s| s.accepted.len() >= cfg.need()) {
            break;
        }
    }

    let mut dev = BTreeMap::new();
    let mut heldout = BTreeMap::new();
    let mut reports = Vec::new();
    let mut measures = BTreeMap::new();
    for (class, mut st) in state {
        let mut rng = rng_for(cfg.seed, &cfg.set, class, "split", 0);
        st.accepted.shuffle(&mut rng);
        let total = st.accepted.len();
        let n_dev = if total >= cfg.need() {
            cfg.dev
        } else {
            (total * cfg.dev).div_ceil(cfg.need().max(1))
        };
        let mut dv = Vec::new();
        let mut hv = Vec::new();
        let mut dfs: Vec<u64> = Vec::new();
        for (i, a) in st.accepted.into_iter().enumerate() {
            let (split, idx, out) = if i < n_dev {
                ("dev", i, &mut dv)
            } else {
                ("heldout", i - n_dev, &mut hv)
            };
            let mut q = a.query;
            q.id = format!("{class}-{split}-{:06}", idx + 1);
            q.k = (idx % 2 == 0).then_some(cfg.k);
            dfs.push(a.measure.blobs);
            measures.insert(q.id.clone(), a.measure);
            out.push(q);
        }
        dfs.sort_unstable();
        reports.push(ClassReport {
            class,
            requested_dev: cfg.dev,
            requested_heldout: cfg.heldout,
            dev: dv.len(),
            heldout: hv.len(),
            shortfall: cfg.need() - total,
            proposed: st.proposed,
            rejected_dialect: st.rejected_dialect,
            rejected_band: st.rejected_band,
            rounds: st.rounds,
            df_min: dfs.first().copied(),
            df_median: dfs.get(dfs.len() / 2).copied(),
            df_max: dfs.last().copied(),
        });
        dev.insert(class, dv);
        heldout.insert(class, hv);
    }

    let report = GenReport {
        config: cfg.clone(),
        tier: manifest.tier.clone(),
        repos: stats.walk.repos,
        refs: stats.walk.refs,
        occurrences: stats.walk.occurrences,
        unique_blobs: stats.walk.unique_blobs,
        content_bytes: stats.walk.content_bytes,
        distinct_tokens: stats.tokens.len() as u64,
        reservoir_lines: stats.lines.len() as u64,
        classes: reports,
        queries: measures,
    };
    Ok(Generated {
        dev,
        heldout,
        report,
    })
}

fn in_band(p: &Proposal, m: &Measure, b: &Bands) -> bool {
    let df = m.blobs;
    match p.class {
        QueryClass::C1 => b.c1.contains(df),
        QueryClass::C2 => b.c2.contains(df),
        QueryClass::C3 => {
            (df >= b.c3_min_df
                || (p.pattern.len() <= b.c3_short_max_len && df >= b.c3_short_min_df))
                && b.c3_max_df.is_none_or(|max| df <= max)
        }
        QueryClass::C7 => df >= 1 && b.c7_max_df.is_none_or(|max| df <= max),
        QueryClass::C8 => df == 0,
        QueryClass::C10 => b.c10.contains(df),
        _ => df >= 1,
    }
}

fn summarize(m: &Measure) -> QueryMeasure {
    QueryMeasure {
        blobs: m.blobs,
        blobs_exact: true,
        occurrences: m.occurrences,
        repos_with_hits: m.per_repo.values().filter(|r| r.occurrences > 0).count() as u64,
    }
}

/// Turn an accepted proposal into a query. C10 gets its repo filter here,
/// cycling through 1 repo, ~1%, ~10% and 100% of repos; every filter includes
/// at least one repo where the literal occurs, so filtered queries hit.
fn finish(
    p: &Proposal,
    m: &Measure,
    stats: &CorpusStats,
    variant: usize,
    rng: &mut ChaCha8Rng,
) -> Result<Accepted> {
    let mut query = p.to_query(String::new());
    if p.class != QueryClass::C10 {
        return Ok(Accepted {
            query,
            measure: summarize(m),
        });
    }
    let n_repos = stats.repos.len();
    let hit_repos: Vec<u32> = m.per_repo.keys().copied().collect();
    let anchor = *hit_repos
        .choose(rng)
        .context("C10 literal with no hit repo")?;
    let want = match variant % 4 {
        0 => 1,
        1 => n_repos.div_ceil(100),
        2 => n_repos.div_ceil(10),
        _ => n_repos,
    }
    .clamp(1, n_repos);
    let mut chosen: Vec<u32> = vec![anchor];
    let mut others: Vec<u32> = (0..n_repos as u32).filter(|&r| r != anchor).collect();
    others.shuffle(rng);
    chosen.extend(others.into_iter().take(want - 1));
    chosen.sort_unstable();

    let mut fm = QueryMeasure {
        blobs: 0,
        blobs_exact: chosen.len() == 1 || chosen.len() == n_repos,
        occurrences: 0,
        repos_with_hits: 0,
    };
    if chosen.len() == n_repos {
        fm = summarize(m);
    } else {
        for r in &chosen {
            if let Some(rc) = m.per_repo.get(r) {
                fm.blobs += rc.blobs;
                fm.occurrences += rc.occurrences;
                fm.repos_with_hits += u64::from(rc.occurrences > 0);
            }
        }
    }
    let mut names: Vec<String> = chosen
        .iter()
        .map(|&r| stats.repos[r as usize].clone())
        .collect();
    names.sort();
    query.filters.repo = Some(names);
    Ok(Accepted { query, measure: fm })
}

/// Class-independent candidate pools, built once from pass-1 statistics.
#[derive(Debug)]
struct Pools<'a> {
    c1: Vec<&'a str>,
    c2_tokens: Vec<&'a str>,
    c2_qualified: Vec<&'a str>,
    c3: Vec<&'a str>,
    c5_multi: Vec<&'a str>,
    c5_single: Vec<&'a str>,
    c7: Vec<&'a str>,
    c8: Vec<&'a str>,
    c9: Vec<&'a str>,
    c10: Vec<&'a str>,
}

impl<'a> Pools<'a> {
    fn new(stats: &'a CorpusStats, b: &Bands) -> Self {
        let toks = &stats.tokens;
        let pick = |f: &dyn Fn(&str, u64) -> bool| -> Vec<&'a str> {
            toks.iter()
                .filter(|(t, df)| f(t, u64::from(*df)))
                .map(|(t, _)| t.as_str())
                .collect()
        };
        let mut variants: HashMap<String, u32> = HashMap::new();
        for (t, _) in toks.iter().filter(|(t, _)| t.len() >= 5) {
            *variants.entry(t.to_ascii_lowercase()).or_default() += 1;
        }
        let c5_ok = |t: &str| t.len() >= 5 && literal_token_ok(t);
        Pools {
            c1: pick(&|t, df| t.len() >= b.c1_min_len && b.c1.contains(df) && literal_token_ok(t)),
            c2_tokens: pick(&|t, df| t.len() >= 6 && b.c2.contains(df) && literal_token_ok(t)),
            c2_qualified: stats
                .qualified
                .iter()
                .filter(|(t, df)| b.c2.contains(u64::from(*df)) && literal_token_ok(t))
                .map(|(t, _)| t.as_str())
                .collect(),
            c3: pick(&|t, df| {
                ((t.len() <= b.c3_short_max_len && df >= b.c3_short_min_df)
                    || (t.len() <= 8 && df >= b.c3_min_df))
                    && b.c3_max_df.is_none_or(|max| df <= max)
            }),
            c5_multi: pick(&|t, _| {
                c5_ok(t)
                    && variants
                        .get(&t.to_ascii_lowercase())
                        .is_some_and(|&n| n >= 2)
            }),
            c5_single: pick(&|t, _| c5_ok(t)),
            c7: pick(&|t, _| (4..=24).contains(&t.len())),
            c8: pick(&|t, _| t.len() >= 8 && literal_token_ok(t)),
            c9: pick(&|t, _| {
                let w = ident::split_words(t);
                w.len() >= 2 && w.iter().all(|w| w.len() >= 2) && literal_token_ok(t)
            }),
            c10: pick(&|t, df| t.len() >= 5 && b.c10.contains(df) && literal_token_ok(t)),
        }
    }
}

/// Up to `n` distinct items of `pool` in random order.
fn sample_pool<'a>(pool: &[&'a str], n: usize, rng: &mut ChaCha8Rng) -> Vec<&'a str> {
    pool.choose_multiple(rng, n.min(pool.len()))
        .copied()
        .collect()
}

fn propose(
    class: QueryClass,
    pools: &Pools<'_>,
    stats: &CorpusStats,
    want: usize,
    rng: &mut ChaCha8Rng,
) -> Vec<Proposal> {
    use QueryClass as C;
    match class {
        C::C1 => sample_pool(&pools.c1, want, rng)
            .into_iter()
            .map(|t| Proposal::literal(class, t, true))
            .collect(),
        C::C2 => {
            let half = want / 2;
            let mut v = sample_pool(&pools.c2_qualified, half, rng);
            let rest = want - v.len();
            v.extend(sample_pool(&pools.c2_tokens, rest, rng));
            v.shuffle(rng);
            v.into_iter()
                .map(|t| Proposal::literal(class, t, true))
                .collect()
        }
        C::C3 => sample_pool(&pools.c3, want, rng)
            .into_iter()
            .map(|t| {
                let pat = match rng.random_range(0..8u8) {
                    0 => format!("{t}."),
                    1 => format!("{t}("),
                    _ => t.to_string(),
                };
                Proposal::literal(class, pat, true)
            })
            .collect(),
        C::C4 => from_lines(stats, want, rng, |line, rng| {
            punct_snippet(line, rng).map(|s| Proposal::literal(class, s, true))
        }),
        C::C5 => {
            let mut v = sample_pool(&pools.c5_multi, want.div_ceil(2), rng);
            let rest = want - v.len().min(want);
            v.extend(sample_pool(&pools.c5_single, rest, rng));
            v.shuffle(rng);
            v.into_iter()
                .map(|t| {
                    let pat = match rng.random_range(0..4u8) {
                        0 | 1 => t.to_ascii_lowercase(),
                        2 => t.to_ascii_uppercase(),
                        _ => t.to_string(),
                    };
                    Proposal::literal(class, pat, false)
                })
                .collect()
        }
        C::C6 => from_lines(stats, want, rng, |line, rng| {
            anchored_regex(line, rng).map(|s| Proposal::regex(class, s))
        }),
        C::C7 => {
            let mut out = Vec::new();
            for t in sample_pool(&pools.c7, want * 4, rng) {
                if out.len() >= want {
                    break;
                }
                if let Some(r) = ident::shape_regex(t, rng)
                    && no_usable_literal(&r)
                {
                    out.push(Proposal::regex(class, r));
                }
            }
            out
        }
        C::C8 => {
            let mut out = Vec::new();
            for t in sample_pool(&pools.c8, want * 2, rng) {
                if out.len() >= want {
                    break;
                }
                if let Some(p) = ident::perturb(t, rng) {
                    let cs = !rng.random_bool(0.2);
                    out.push(Proposal::literal(class, p, cs));
                }
            }
            out
        }
        C::C9 => sample_pool(&pools.c9, want, rng)
            .into_iter()
            .filter_map(|t| {
                let mut vars = ident::case_variants(&ident::split_words(t));
                vars.retain(|v| v != t);
                vars.shuffle(rng);
                let extra = rng.random_range(1..=3usize).min(vars.len());
                let mut alts: Vec<String> = vec![t.to_string()];
                alts.extend(vars.into_iter().take(extra));
                if alts.len() < 2 {
                    return None;
                }
                alts.shuffle(rng);
                let pat = alts
                    .iter()
                    .map(|a| regex_syntax::escape(a))
                    .collect::<Vec<_>>()
                    .join("|");
                Some(Proposal::regex(class, pat))
            })
            .collect(),
        C::C10 => sample_pool(&pools.c10, want, rng)
            .into_iter()
            .map(|t| Proposal::literal(class, t, true))
            .collect(),
        // Reserved classes have no generator in this phase.
        _ => Vec::new(),
    }
}

/// Draw random reservoir lines and keep what `f` makes of them.
fn from_lines(
    stats: &CorpusStats,
    want: usize,
    rng: &mut ChaCha8Rng,
    mut f: impl FnMut(&str, &mut ChaCha8Rng) -> Option<Proposal>,
) -> Vec<Proposal> {
    let mut out = Vec::new();
    if stats.lines.is_empty() {
        return out;
    }
    for _ in 0..want.saturating_mul(20) {
        if out.len() >= want {
            break;
        }
        let line = &stats.lines[rng.random_range(0..stats.lines.len())];
        if let Some(p) = f(line, rng) {
            out.push(p);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Piece {
    Word,
    Space,
    Punct,
}

fn piece_of(b: u8) -> Piece {
    if ident::is_ident_byte(b) {
        Piece::Word
    } else if b == b' ' || b == b'\t' {
        Piece::Space
    } else {
        Piece::Punct
    }
}

/// A short code snippet rich in punctuation, e.g. `!= nil {` or `::new(`:
/// 2–5 adjacent pieces (word / space / punctuation runs), 3–24 bytes, with
/// at least one word byte and at least two punctuation bytes.
fn punct_snippet(line: &str, rng: &mut ChaCha8Rng) -> Option<String> {
    let b = line.as_bytes();
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let k = piece_of(b[i]);
        let s = i;
        while i < b.len() && piece_of(b[i]) == k {
            i += 1;
        }
        pieces.push((s, i));
    }
    if pieces.len() < 2 {
        return None;
    }
    let start = rng.random_range(0..pieces.len());
    let len = rng.random_range(2..=5usize);
    let end = (start + len).min(pieces.len());
    let text = line[pieces[start].0..pieces[end - 1].1].trim_matches(' ');
    let tb = text.as_bytes();
    let punct = tb.iter().filter(|&&c| piece_of(c) == Piece::Punct).count();
    let word = tb.iter().filter(|&&c| piece_of(c) == Piece::Word).count();
    let ok = (3..=24).contains(&tb.len())
        && !tb.contains(&b'\t')
        && !tb.contains(&b'\\')
        && punct >= 2
        && word >= 1
        && ident::is_printable_ascii(tb);
    ok.then(|| text.to_string())
}

/// An anchored regex derived from a line that starts with 1–3 lowercase
/// keywords and an identifier, e.g. `func healthHandler(` →
/// `^func [A-Za-z0-9_]+Handler\(`, `^func health[A-Za-z0-9_]*\(` or
/// `^func [A-Za-z_][A-Za-z0-9_]*\(`.
fn anchored_regex(line: &str, rng: &mut ChaCha8Rng) -> Option<String> {
    let b = line.as_bytes();
    let ws_len = b.iter().take_while(|&&c| c == b' ' || c == b'\t').count();
    let mut pos = ws_len;
    let mut kws: Vec<&str> = Vec::new();
    loop {
        let s = pos;
        while pos < b.len() && b[pos].is_ascii_lowercase() {
            pos += 1;
        }
        let w = pos - s;
        if !(2..=12).contains(&w) || b.get(pos) != Some(&b' ') {
            pos = s;
            break;
        }
        kws.push(&line[s..pos]);
        pos += 1;
        if kws.len() == 3 {
            break;
        }
    }
    if kws.is_empty() || !b.get(pos).copied().is_some_and(ident::is_ident_start) {
        return None;
    }
    let s = pos;
    while pos < b.len() && ident::is_ident_byte(b[pos]) {
        pos += 1;
    }
    let ident_str = &line[s..pos];
    if ident_str.len() < 3 {
        return None;
    }
    let after = match b.get(pos) {
        Some(&c) if b"({:<[=".contains(&c) => regex_syntax::escape(&line[pos..pos + 1]),
        _ => String::new(),
    };
    let ws = if ws_len > 0 {
        "[ \\t]+"
    } else if rng.random_bool(0.3) {
        "[ \\t]*"
    } else {
        ""
    };
    let words = ident::split_words(ident_str);
    let name = match (words.len() >= 2, rng.random_range(0..3u8)) {
        (true, 0) => {
            let suffix = words.last()?;
            format!("[A-Za-z0-9_]+{}", regex_syntax::escape(suffix))
        }
        (true, 1) => format!("{}[A-Za-z0-9_]*", regex_syntax::escape(&words[0])),
        _ => "[A-Za-z_][A-Za-z0-9_]*".to_string(),
    };
    let kw: Vec<String> = kws.iter().map(|k| regex_syntax::escape(k)).collect();
    Some(format!("^{ws}{} {name}{after}", kw.join(" ")))
}

/// C7's defining property: no required literal of 3+ bytes, every class
/// wide (≥ 10 members), and a minimum match length of at least 3.
fn no_usable_literal(pattern: &str) -> bool {
    let probe = Query {
        id: "probe".into(),
        class: QueryClass::C7,
        pattern: pattern.into(),
        is_regex: true,
        case_sensitive: true,
        filters: Filters::default(),
        k: None,
    };
    let Ok(hir) = probe.hir() else {
        return false;
    };
    dialect::longest_literal_run(&hir) < 3
        && dialect::classes_are_wide(&hir, 10)
        && hir.properties().minimum_len().is_some_and(|n| n >= 3)
}

/// Where [`write_outputs`] put things.
#[derive(Debug, Clone, Default)]
pub struct Written {
    /// Every file written.
    pub files: Vec<PathBuf>,
}

/// Write the query sets under `layout`:
/// - per class: `queries/<set>/<class>.dev.jsonl` and `<class>.heldout.jsonl`;
/// - combined: `queries/<set>/dev.jsonl` and `heldout.jsonl` (the
///   `DataLayout::queries(set, split)` files the harness reads);
/// - `queries/<set>/report.json`.
///
// TODO: seal the held-out split (encrypt at rest, outside every builder
// worktree, decrypted only by the verifier harness; strategy P0.3). For the
// dev-machine phase it is just a separate file.
pub fn write_outputs(layout: &DataLayout, g: &Generated) -> Result<Written> {
    let set = &g.report.config.set;
    let dir = layout
        .queries(set, "dev")
        .parent()
        .map(PathBuf::from)
        .context("query path has no parent")?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut w = Written::default();
    for (split, sets) in [("dev", &g.dev), ("heldout", &g.heldout)] {
        let mut all = Vec::new();
        for (class, qs) in sets {
            let p = layout.queries(set, &format!("{class}.{split}"));
            write_queries_jsonl(&p, qs)?;
            w.files.push(p);
            all.extend(qs.iter().cloned());
        }
        let p = layout.queries(set, split);
        write_queries_jsonl(&p, &all)?;
        w.files.push(p);
    }
    let rp = dir.join("report.json");
    let mut json = serde_json::to_string_pretty(&g.report)?;
    json.push('\n');
    std::fs::write(&rp, json).with_context(|| format!("writing {}", rp.display()))?;
    w.files.push(rp);
    Ok(w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c3_and_c7_are_capped_by_default() {
        let b = Bands::default();
        assert_eq!(b.c3_max_df, Some(DEFAULT_C3_MAX_DF));
        assert_eq!(b.c7_max_df, Some(DEFAULT_C7_MAX_DF));
        assert!(
            DEFAULT_C3_MAX_DF > b.c3_min_df,
            "the common-literal band would be empty"
        );
        let m = |blobs| Measure {
            blobs,
            occurrences: blobs,
            per_repo: BTreeMap::new(),
        };
        let p = |class, pattern: &str| Proposal {
            class,
            pattern: pattern.into(),
            is_regex: class == QueryClass::C7,
            case_sensitive: true,
        };
        let c3 = p(QueryClass::C3, "common_literal");
        assert!(in_band(&c3, &m(DEFAULT_C3_MAX_DF), &b));
        assert!(!in_band(&c3, &m(DEFAULT_C3_MAX_DF + 1), &b));
        let c7 = p(QueryClass::C7, "[A-Z]{3}[0-9]+");
        assert!(in_band(&c7, &m(DEFAULT_C7_MAX_DF), &b));
        assert!(!in_band(&c7, &m(142_043), &b));
        let open = Bands {
            c3_max_df: None,
            c7_max_df: None,
            ..b
        };
        assert!(in_band(&c7, &m(142_043), &open));
        assert!(in_band(&c3, &m(127_541), &open));
    }

    #[test]
    fn df_range_parse() {
        assert_eq!("1:10".parse::<DfRange>().unwrap(), DfRange::new(1, 10));
        assert_eq!("2..5".parse::<DfRange>().unwrap(), DfRange::new(2, 5));
        assert!("5:2".parse::<DfRange>().is_err());
        assert!("x".parse::<DfRange>().is_err());
    }

    #[test]
    fn snippet_and_anchor_shapes() {
        let mut rng = ChaCha8Rng::seed_from_u64(3);
        let mut seen = HashSet::new();
        for _ in 0..500 {
            if let Some(s) = punct_snippet("\tif err != nil {", &mut rng) {
                assert!(s.len() >= 3 && !s.starts_with(' '), "{s:?}");
                seen.insert(s);
            }
        }
        assert!(seen.contains("!= nil {"), "{seen:?}");
        let mut pats = HashSet::new();
        for _ in 0..200 {
            if let Some(p) = anchored_regex("func healthHandler(w http.ResponseWriter) {", &mut rng)
            {
                let re = regex::Regex::new(&p).unwrap();
                assert!(re.is_match("func healthHandler(w http.ResponseWriter) {"));
                pats.insert(p);
            }
        }
        assert!(pats.contains(r"^func [A-Za-z0-9_]+Handler\("), "{pats:?}");
        assert!(anchored_regex("x = 1", &mut rng).is_none());
    }

    #[test]
    fn c7_property() {
        assert!(no_usable_literal("[A-Z]{3}[0-9]+"));
        assert!(!no_usable_literal("abc[0-9]+"));
        assert!(!no_usable_literal("[ab]{3}"));
    }
}

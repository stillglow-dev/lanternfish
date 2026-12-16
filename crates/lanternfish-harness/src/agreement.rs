//! Oracle agreement (strategy P0.2), run before any engine is judged.
//!
//! Truth comes from one oracle (rg by default). Two independent checks run
//! against it on a deterministic sample:
//!
//! 1. **Second oracle.** The other external oracle (GNU `grep -P`, or rg
//!    when grep is the truth) answers [`AgreementConfig::per_class`]
//!    queries of every class exhaustively. It shares no matching code with
//!    the truth oracle.
//! 2. **git grep.** [`AgreementConfig::git_grep_pairs`] random
//!    (query, repo, ref) pairs are answered by `git grep` on the pinned
//!    commit ([`lanternfish_oracle::gitgrep`]), which does not use the manifest
//!    walk, the `ls-tree` parser or the reverse index that every other path
//!    shares. This is the P0.2 "1,000/1,000 agreement with git grep"
//!    criterion (pass `--agree-git-grep-pairs 1000`). The sample is
//!    stratified: [`GIT_GREP_NONEMPTY_SHARE_PCT`] percent of the pairs come
//!    from scopes where truth has hits (spread round-robin over queries),
//!    the rest from empty scopes, because on a real corpus most
//!    (query, repo, ref) triples are empty and empty-vs-empty says little
//!    about the walk or the expansion. At least
//!    [`AgreementConfig::min_nonempty_pct`] percent of the git grep checks
//!    must be conclusive *and* non-empty (or every non-empty scope the
//!    corpus offers, if it has fewer), or the run stops.
//!
//! Any difference is [`Verdict::Critical`] and stops the run before engines
//! are judged: truth that two oracles disagree on cannot judge anything.
//! Equal canonical digests ([`lanternfish_oracle::truth`]) are agreement
//! without a diff; only a mismatch merges the answers to name examples.
//!
//! Every check is bounded by [`AgreementConfig::timeout_secs`]: the second
//! oracle's tools and git grep are killed at the deadline. A check that
//! cannot finish (a killed PCRE2 stall, a PCRE2 resource limit, a tool
//! error) is [`Verdict::Inconclusive`] with its reason: never a
//! disagreement and never an agreement. Inconclusive checks still block the
//! run when too many of them pile up: fewer than
//! [`AgreementConfig::min_conclusive_pct`] percent of all checks, or fewer
//! than [`AgreementConfig::min_conclusive_per_class`] in any sampled class,
//! reaching a verdict stops the run like a critical check. The report gives
//! the inconclusive rate per class.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use anyhow::Context;
use lanternfish_core::{HitKey, Lease, Manifest, Query, QueryClass};
use lanternfish_oracle::gitgrep::{self, GitGrepOutcome};
use lanternfish_oracle::{ExternalOracle, Tool};
use serde::{Deserialize, Serialize};

use crate::judge::{self, Answer, Merge};
use crate::runner::{RunConfig, Truth};

/// How much agreement checking a run does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgreementConfig {
    /// Queries per class answered by the second oracle (0 = off;
    /// `usize::MAX` = all).
    pub per_class: usize,
    /// (query, repo, ref) pairs answered by `git grep` (0 = off).
    pub git_grep_pairs: usize,
    /// At least this percentage of all checks must reach a verdict (agree
    /// or critical), or the run stops.
    pub min_conclusive_pct: u32,
    /// Every class with checks needs at least this many conclusive ones (or
    /// all of its checks, if it has fewer), or the run stops.
    pub min_conclusive_per_class: usize,
    /// Per-check deadline in seconds for the second oracle and git grep.
    pub timeout_secs: u64,
    /// At least this percentage of the git grep checks must be conclusive
    /// with non-empty truth in scope (capped by the non-empty scopes that
    /// exist), or the run stops.
    #[serde(default)]
    pub min_nonempty_pct: u32,
}

/// Share (percent) of the git grep sample drawn from scopes where truth has
/// hits; raised to [`AgreementConfig::min_nonempty_pct`] when that is higher.
pub const GIT_GREP_NONEMPTY_SHARE_PCT: u32 = 80;

impl Default for AgreementConfig {
    fn default() -> Self {
        AgreementConfig {
            per_class: 2,
            git_grep_pairs: 20,
            min_conclusive_pct: 90,
            min_conclusive_per_class: 1,
            timeout_secs: 120,
            min_nonempty_pct: 50,
        }
    }
}

impl AgreementConfig {
    /// No checks.
    pub const OFF: AgreementConfig = AgreementConfig {
        per_class: 0,
        git_grep_pairs: 0,
        min_conclusive_pct: 0,
        min_conclusive_per_class: 0,
        timeout_secs: 120,
        min_nonempty_pct: 0,
    };

    /// Whether any check runs.
    pub fn enabled(&self) -> bool {
        self.per_class > 0 || self.git_grep_pairs > 0
    }
}

/// The verdict of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Identical answers.
    Agree,
    /// The answers differ. Blocks the run until root-caused.
    Critical,
    /// The independent check did not finish (timeout or tool error).
    Inconclusive,
}

/// One agreement check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Check {
    /// Query id.
    pub query_id: String,
    /// Query class.
    pub class: QueryClass,
    /// The independent oracle (`grep`, `rg` or `git-grep`).
    pub against: String,
    /// `repo@ref` for git grep checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Verdict.
    pub verdict: Verdict,
    /// Whether truth has hits in the check's scope (known before the check
    /// runs, so also set for inconclusive checks).
    #[serde(default)]
    pub nonempty: bool,
    /// Truth lines in scope.
    pub truth_hits: usize,
    /// Lines the independent oracle returned.
    pub other_hits: usize,
    /// In truth, not in the other answer.
    pub missing: usize,
    /// In the other answer, not in truth.
    pub extra: usize,
    /// Up to 5 missing keys.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_missing: Vec<HitKey>,
    /// Up to 5 extra keys.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_extra: Vec<HitKey>,
    /// Why it is inconclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Wall time of the independent answer, µs (non-gating).
    pub latency_us: u64,
}

/// Per-class verdict counts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClassAgreement {
    /// Checks run.
    pub checks: usize,
    /// Agreed.
    pub agree: usize,
    /// Disagreed.
    pub critical: usize,
    /// Could not finish.
    pub inconclusive: usize,
    /// Checks with non-empty truth in scope.
    #[serde(default)]
    pub nonempty: usize,
    /// Conclusive checks with non-empty truth in scope.
    #[serde(default)]
    pub nonempty_conclusive: usize,
    /// `inconclusive / checks` (0 when there are no checks).
    pub inconclusive_rate: f64,
}

/// Every agreement check of a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgreementReport {
    /// Always [`crate::NON_GATING_LABEL`].
    pub label: String,
    /// Tier.
    pub tier: String,
    /// Query set.
    pub query_set: String,
    /// The truth being checked.
    pub truth_source: String,
    /// The sampling in force.
    pub config: AgreementConfig,
    /// Checks that agreed.
    pub agree: usize,
    /// Checks that disagreed.
    pub critical: usize,
    /// Checks that could not finish.
    pub inconclusive: usize,
    /// Verdicts per class.
    #[serde(default)]
    pub per_class: BTreeMap<QueryClass, ClassAgreement>,
    /// Why too few checks reached a verdict (empty = enough did). A
    /// non-empty list stops the run like a critical check.
    #[serde(default)]
    pub not_enough_conclusive: Vec<String>,
    /// Every check.
    pub checks: Vec<Check>,
}

impl AgreementReport {
    /// Whether the run must stop: a disagreement, or too few verdicts.
    pub fn blocks(&self) -> bool {
        self.critical > 0 || !self.not_enough_conclusive.is_empty()
    }
}

/// The per-class table and the reasons, if any, why too few checks
/// reached a verdict under `ac`.
fn conclusive_summary(
    ac: &AgreementConfig,
    checks: &[Check],
) -> (BTreeMap<QueryClass, ClassAgreement>, Vec<String>) {
    let mut per_class: BTreeMap<QueryClass, ClassAgreement> = BTreeMap::new();
    for c in checks {
        let e = per_class.entry(c.class).or_default();
        e.checks += 1;
        if c.nonempty {
            e.nonempty += 1;
            if c.verdict != Verdict::Inconclusive {
                e.nonempty_conclusive += 1;
            }
        }
        match c.verdict {
            Verdict::Agree => e.agree += 1,
            Verdict::Critical => e.critical += 1,
            Verdict::Inconclusive => e.inconclusive += 1,
        }
    }
    let mut why = Vec::new();
    for (class, e) in &mut per_class {
        e.inconclusive_rate = e.inconclusive as f64 / e.checks as f64;
        let conclusive = e.agree + e.critical;
        let need = ac.min_conclusive_per_class.min(e.checks);
        if conclusive < need {
            why.push(format!(
                "{class}: {conclusive} of {} checks conclusive, below --agree-min-conclusive-per-class {}",
                e.checks, ac.min_conclusive_per_class
            ));
        }
    }
    let total = checks.len();
    let conclusive = checks
        .iter()
        .filter(|c| c.verdict != Verdict::Inconclusive)
        .count();
    if total > 0 && conclusive * 100 < ac.min_conclusive_pct as usize * total {
        why.insert(
            0,
            format!(
                "{conclusive} of {total} checks conclusive ({:.1}%), below --agree-min-conclusive-pct {}",
                100.0 * conclusive as f64 / total as f64,
                ac.min_conclusive_pct
            ),
        );
    }
    let git: Vec<&Check> = checks.iter().filter(|c| c.against == GIT_GREP).collect();
    if !git.is_empty() {
        let sampled = git.iter().filter(|c| c.nonempty).count();
        let good = git
            .iter()
            .filter(|c| c.nonempty && c.verdict != Verdict::Inconclusive)
            .count();
        // The sampler draws at least this share from non-empty scopes when
        // the corpus has them, so `sampled` caps the demand only when it
        // does not.
        let need = (ac.min_nonempty_pct as usize * git.len()).div_ceil(100);
        if good < need.min(sampled) {
            why.push(format!(
                "git grep: {good} of {} checks conclusive with non-empty truth in scope, below \
                 --agree-min-nonempty-pct {} ({} non-empty sampled)",
                git.len(),
                ac.min_nonempty_pct,
                sampled
            ));
        }
    }
    (per_class, why)
}

/// `Check::against` of git grep checks.
const GIT_GREP: &str = "git-grep";

/// FNV-1a, for a sample that is stable across runs and machines.
fn fnv(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for &b in p.as_bytes().iter().chain([0xffu8].iter()) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// The second-oracle sample: `per_class` queries of each class, chosen by
/// hash of their id.
fn sample_queries(queries: &[Query], per_class: usize) -> Vec<&Query> {
    let mut by_class: BTreeMap<QueryClass, Vec<&Query>> = BTreeMap::new();
    for q in queries {
        by_class.entry(q.class).or_default().push(q);
    }
    let mut out = Vec::new();
    for (_, mut qs) in by_class {
        qs.sort_by_key(|q| (fnv(&[&q.id]), q.id.clone()));
        out.extend(qs.into_iter().take(per_class));
    }
    out
}

/// `(hash, repo index, ref index)` of one candidate git grep scope.
type Triple = (u64, usize, usize);

/// One sampled git grep scope.
#[derive(Debug, Clone, Copy)]
struct Pair<'a> {
    query: &'a Query,
    repo: usize,
    rf: usize,
    /// Truth has hits in this (repo, ref).
    nonempty: bool,
}

/// The (repo, ref) scopes where `id`'s truth has hits (streams it once;
/// nothing for a query without hits).
fn nonempty_scopes(truth: &Truth, id: &str) -> anyhow::Result<BTreeSet<(String, String)>> {
    let mut out = BTreeSet::new();
    if truth.summary(id)?.hits == 0 {
        return Ok(out);
    }
    for g in truth.groups(id)? {
        let (g, _) = g?;
        if out
            .last()
            .is_none_or(|(r, f): &(String, String)| *r != g.repo || *f != g.ref_name)
        {
            out.insert((g.repo, g.ref_name));
        }
    }
    Ok(out)
}

/// The git grep sample: `n` (query, repo, ref) triples among the refs each
/// query's repo filter allows, chosen by hash, stratified by truth.
///
/// `max(GIT_GREP_NONEMPTY_SHARE_PCT, min_nonempty_pct)` percent come from
/// non-empty scopes, round-robin over queries in hash order (each query's
/// lowest-hash non-empty triple first), so a few huge queries cannot fill
/// the sample; the rest are empty scopes in hash order. Either stratum
/// short of its share is topped up from the other.
fn sample_pairs<'a>(
    queries: &'a [Query],
    manifest: &Manifest,
    truth: &Truth,
    n: usize,
    min_nonempty_pct: u32,
) -> anyhow::Result<Vec<Pair<'a>>> {
    // Every triple, per query, in hash order.
    let mut per_query: Vec<(u64, usize, Vec<Triple>)> = queries
        .iter()
        .enumerate()
        .map(|(qi, q)| {
            let mut ts = Vec::new();
            for (ri, repo) in manifest.repos.iter().enumerate() {
                if !q.filters.matches_repo(&repo.repo_id) {
                    continue;
                }
                for (fi, rf) in repo.refs.iter().enumerate() {
                    ts.push((fnv(&[&q.id, &repo.repo_id, &rf.name]), ri, fi));
                }
            }
            ts.sort_unstable();
            (fnv(&[&q.id]), qi, ts)
        })
        .collect();
    per_query.sort_by(|a, b| (a.0, &queries[a.1].id).cmp(&(b.0, &queries[b.1].id)));
    let total: usize = per_query.iter().map(|(_, _, ts)| ts.len()).sum();
    let n = n.min(total);
    let share = GIT_GREP_NONEMPTY_SHARE_PCT.max(min_nonempty_pct).min(100) as usize;
    let quota = (n * share).div_ceil(100).min(n);

    let mut scopes: Vec<Option<BTreeSet<(String, String)>>> = vec![None; queries.len()];
    let mut is_nonempty = |qi: usize, ri: usize, fi: usize| -> anyhow::Result<bool> {
        if scopes[qi].is_none() {
            scopes[qi] = Some(nonempty_scopes(truth, &queries[qi].id)?);
        }
        let repo = &manifest.repos[ri];
        let key = (repo.repo_id.clone(), repo.refs[fi].name.clone());
        Ok(scopes[qi].as_ref().is_some_and(|s| s.contains(&key)))
    };
    let mut taken: BTreeSet<(usize, usize, usize)> = BTreeSet::new();
    let mut out: Vec<Pair<'a>> = Vec::with_capacity(n);
    let pair = |qi: usize, ri: usize, fi: usize, nonempty: bool| Pair {
        query: &queries[qi],
        repo: ri,
        rf: fi,
        nonempty,
    };

    // Non-empty stratum, round-robin: one triple per query per round.
    let mut cursor = vec![0usize; per_query.len()];
    let mut nonempty_taken = 0;
    while nonempty_taken < quota {
        let mut progressed = false;
        for (slot, (_, qi, ts)) in per_query.iter().enumerate() {
            if nonempty_taken >= quota {
                break;
            }
            while cursor[slot] < ts.len() {
                let (_, ri, fi) = ts[cursor[slot]];
                cursor[slot] += 1;
                if is_nonempty(*qi, ri, fi)? {
                    taken.insert((*qi, ri, fi));
                    out.push(pair(*qi, ri, fi, true));
                    nonempty_taken += 1;
                    progressed = true;
                    break;
                }
            }
        }
        if !progressed {
            break;
        }
    }

    // Empty stratum (and any top-up), over every triple in hash order.
    let mut all: Vec<(u64, usize, usize, usize)> = per_query
        .iter()
        .flat_map(|(_, qi, ts)| ts.iter().map(move |&(h, ri, fi)| (h, *qi, ri, fi)))
        .collect();
    all.sort_by(|a, b| (a.0, &queries[a.1].id, a.2, a.3).cmp(&(b.0, &queries[b.1].id, b.2, b.3)));
    for want_nonempty in [false, true] {
        for &(_, qi, ri, fi) in &all {
            if out.len() >= n {
                break;
            }
            if taken.contains(&(qi, ri, fi)) {
                continue;
            }
            let ne = is_nonempty(qi, ri, fi)?;
            if ne == want_nonempty {
                taken.insert((qi, ri, fi));
                out.push(pair(qi, ri, fi, ne));
            }
        }
    }
    Ok(out)
}

fn check_from(
    q: &Query,
    against: &str,
    scope: Option<String>,
    nonempty: bool,
    m: Result<Merge, String>,
    latency: Duration,
) -> Check {
    let latency_us = u64::try_from(latency.as_micros()).unwrap_or(u64::MAX);
    match m {
        Ok(m) => Check {
            query_id: q.id.clone(),
            class: q.class,
            against: against.into(),
            scope,
            nonempty,
            verdict: if m.missing == 0 && m.extra == 0 {
                Verdict::Agree
            } else {
                Verdict::Critical
            },
            truth_hits: m.truth_hits,
            other_hits: m.returned_hits,
            missing: m.missing,
            extra: m.extra,
            sample_missing: m.sample_missing,
            sample_extra: m.sample_extra,
            detail: m.lower_bound.then(|| {
                format!(
                    "oversized truth: counts are lower bounds; groups differing: {:?}",
                    m.sample_groups_differ
                )
            }),
            latency_us,
        },
        Err(why) => Check {
            query_id: q.id.clone(),
            class: q.class,
            against: against.into(),
            scope,
            nonempty,
            verdict: Verdict::Inconclusive,
            truth_hits: 0,
            other_hits: 0,
            missing: 0,
            extra: 0,
            sample_missing: Vec::new(),
            sample_extra: Vec::new(),
            detail: Some(why),
            latency_us,
        },
    }
}

/// Run the agreement checks of `cfg.agreement` on `truth`.
pub fn run_agreement(
    cfg: &RunConfig,
    manifest: &Manifest,
    queries: &[Query],
    truth: &Truth,
) -> anyhow::Result<AgreementReport> {
    let ac = cfg.agreement;
    let timeout = Duration::from_secs(ac.timeout_secs);
    let mut checks = Vec::new();
    let mut guard = cfg.disk_guard();

    if ac.per_class > 0 {
        let tool = if truth.source == "grep" {
            Tool::Rg
        } else {
            Tool::Grep
        };
        let name = tool.name();
        let mut oracle = ExternalOracle::new(tool, crate::EVAL_RULES);
        let index_dir = cfg.data.index_dir(name, &cfg.tier);
        // Share disk blocks with the truth oracle's store (the same blobs),
        // read under a shared lease so nobody rebuilds it meanwhile.
        let truth_dir = cfg.data.index_dir(&truth.source, &cfg.tier);
        let _source_lease = if matches!(truth.source.as_str(), "rg" | "grep")
            && truth_dir.is_dir()
            && !(cfg.reuse_index && index_dir.is_dir())
        {
            let l = Lease::shared(
                &truth_dir,
                "lanternfish-bench: linking agreement oracle store",
            )?;
            oracle.link_store_from(&truth_dir);
            Some(l)
        } else {
            None
        };
        guard.check_now(&format!("before indexing agreement oracle {name}"))?;
        let _lease =
            crate::runner::prepare_external(&mut oracle, manifest, &index_dir, cfg.reuse_index)
                .with_context(|| format!("indexing agreement oracle {name}"))?;
        for q in sample_queries(queries, ac.per_class) {
            guard.check(&format!("agreement: before {}", q.id))?;
            let started = Instant::now();
            let r = oracle.search_grouped(q, Some(timeout));
            let latency = started.elapsed();
            let want = truth.summary(&q.id)?;
            let m = match r {
                Err(e) => Err(format!("{name} failed: {e:#}")),
                Ok(g) if !g.complete => Err(format!(
                    "{name} did not finish within the {}s agreement timeout (killed)",
                    ac.timeout_secs
                )),
                // Equal digests are agreement: no diff is materialized.
                Ok(g) if g.summary()? == want => Ok(Merge {
                    truth_hits: want.hits as usize,
                    truth_groups: want.groups as usize,
                    returned_hits: g.hits() as usize,
                    returned_groups: g.group_count(),
                    ..Merge::default()
                }),
                Ok(g) => {
                    let answer = Answer::from_sorted_groups(g.groups());
                    Ok(judge::merge(truth.groups(&q.id)?, &answer)?)
                }
            };
            checks.push(check_from(q, name, None, want.hits > 0, m, latency));
        }
    }

    let pairs = sample_pairs(
        queries,
        manifest,
        truth,
        ac.git_grep_pairs,
        ac.min_nonempty_pct,
    )?;
    for Pair {
        query: q,
        repo: ri,
        rf: fi,
        nonempty,
    } in pairs
    {
        guard.check(&format!("agreement: before git grep on {}", q.id))?;
        let repo = &manifest.repos[ri];
        let rf = &repo.refs[fi];
        let scope = format!("{}@{}", repo.repo_id, rf.name);
        let started = Instant::now();
        let r = gitgrep::search_ref(repo, rf, &crate::EVAL_RULES, q, started + timeout);
        let latency = started.elapsed();
        let m = match r {
            Err(e) => Err(format!("git grep failed: {e:#}")),
            Ok(GitGrepOutcome::TimedOut) => Err(format!(
                "git grep did not finish within the {}s agreement timeout (killed)",
                ac.timeout_secs
            )),
            Ok(GitGrepOutcome::Inconclusive(why)) => Err(why),
            Ok(GitGrepOutcome::Done(keys)) => {
                let answer = Answer::from_keys(keys);
                // Oversized truth groups are compared by count and digest.
                let in_scope = truth.groups(&q.id)?.filter(|g| {
                    g.as_ref().map_or(true, |(g, _)| {
                        g.repo == repo.repo_id && g.ref_name == rf.name
                    })
                });
                Ok(judge::merge(in_scope, &answer)?)
            }
        };
        checks.push(check_from(q, GIT_GREP, Some(scope), nonempty, m, latency));
    }

    let count = |v: Verdict| checks.iter().filter(|c| c.verdict == v).count();
    let (per_class, not_enough_conclusive) = conclusive_summary(&ac, &checks);
    Ok(AgreementReport {
        label: crate::NON_GATING_LABEL.into(),
        tier: cfg.tier.clone(),
        query_set: cfg.queries.set_name(),
        truth_source: truth.source.clone(),
        config: ac,
        agree: count(Verdict::Agree),
        critical: count(Verdict::Critical),
        inconclusive: count(Verdict::Inconclusive),
        per_class,
        not_enough_conclusive,
        checks,
    })
}

/// Render an agreement report as Markdown.
pub fn markdown(r: &AgreementReport) -> String {
    let mut s = String::new();
    let verdict = if r.critical > 0 {
        "CRITICAL"
    } else if !r.not_enough_conclusive.is_empty() {
        "INCONCLUSIVE"
    } else {
        "AGREE"
    };
    let _ = writeln!(
        s,
        "# oracle agreement {} / {}: {verdict}\n",
        r.tier, r.query_set
    );
    let _ = writeln!(
        s,
        "- Truth: `{}`; second oracle {} per class, git grep {} (query, ref) pairs\n\
         - Agree: {}; critical: **{}**; inconclusive: {}\n- Latencies: {}\n",
        r.truth_source,
        r.config.per_class,
        r.config.git_grep_pairs,
        r.agree,
        r.critical,
        r.inconclusive,
        r.label
    );
    if !r.not_enough_conclusive.is_empty() {
        let _ = writeln!(s, "**Too few conclusive checks; the run stops:**\n");
        for w in &r.not_enough_conclusive {
            let _ = writeln!(s, "- {w}");
        }
        let _ = writeln!(s);
    }
    if !r.per_class.is_empty() {
        let _ = writeln!(
            s,
            "Thresholds: at least {}% of checks conclusive, and at least {} per class; \
             at least {}% of git grep checks conclusive with non-empty truth in scope; \
             per-check timeout {}s.\n\n\
             | class | checks | agree | critical | inconclusive | inconclusive rate | non-empty | non-empty conclusive |\n\
             |---|---|---|---|---|---|---|---|",
            r.config.min_conclusive_pct,
            r.config.min_conclusive_per_class,
            r.config.min_nonempty_pct,
            r.config.timeout_secs
        );
        for (c, e) in &r.per_class {
            let _ = writeln!(
                s,
                "| {} | {} | {} | {} | {} | {:.1}% | {} | {} |",
                c.as_str(),
                e.checks,
                e.agree,
                e.critical,
                e.inconclusive,
                100.0 * e.inconclusive_rate,
                e.nonempty,
                e.nonempty_conclusive
            );
        }
        for against in [GIT_GREP, "grep", "rg"] {
            let cs: Vec<&Check> = r.checks.iter().filter(|c| c.against == against).collect();
            if cs.is_empty() {
                continue;
            }
            let ne = cs.iter().filter(|c| c.nonempty).count();
            let _ = writeln!(
                s,
                "\n- {against}: {ne} of {} checks had non-empty truth in scope",
                cs.len()
            );
        }
        let _ = writeln!(s);
    }
    let notable: Vec<&Check> = r
        .checks
        .iter()
        .filter(|c| c.verdict != Verdict::Agree)
        .collect();
    if !notable.is_empty() {
        let _ = writeln!(
            s,
            "| query | against | scope | verdict | missing | extra | detail |\n|---|---|---|---|---|---|---|"
        );
        for c in notable {
            let _ = writeln!(
                s,
                "| {} | {} | {} | {:?} | {} | {} | {} |",
                c.query_id,
                c.against,
                c.scope.as_deref().unwrap_or("all"),
                c.verdict,
                c.missing,
                c.extra,
                c.detail
                    .as_deref()
                    .unwrap_or_default()
                    .replace('|', "\\|")
                    .replace('\n', " ")
            );
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(id: &str, class: QueryClass) -> Query {
        Query {
            id: id.into(),
            class,
            pattern: "x".into(),
            is_regex: false,
            case_sensitive: true,
            filters: Default::default(),
            k: None,
        }
    }

    #[test]
    fn samples_are_per_class_and_stable() {
        let qs: Vec<Query> = (0..20)
            .map(|i| {
                q(
                    &format!("q{i}"),
                    if i % 2 == 0 {
                        QueryClass::C1
                    } else {
                        QueryClass::C7
                    },
                )
            })
            .collect();
        let a: Vec<&str> = sample_queries(&qs, 3)
            .iter()
            .map(|q| q.id.as_str())
            .collect();
        let b: Vec<&str> = sample_queries(&qs, 3)
            .iter()
            .map(|q| q.id.as_str())
            .collect();
        assert_eq!(a, b);
        assert_eq!(a.len(), 6);
        assert_eq!(sample_queries(&qs, usize::MAX).len(), 20);
        assert!(sample_queries(&qs, 0).is_empty());
    }

    fn check(class: QueryClass, verdict: Verdict) -> Check {
        Check {
            query_id: "q".into(),
            class,
            against: "grep".into(),
            scope: None,
            nonempty: false,
            verdict,
            truth_hits: 0,
            other_hits: 0,
            missing: 0,
            extra: 0,
            sample_missing: Vec::new(),
            sample_extra: Vec::new(),
            detail: None,
            latency_us: 0,
        }
    }

    #[test]
    fn too_few_conclusive_checks_block() {
        use Verdict::*;
        let ac = AgreementConfig::default();
        let mut cs: Vec<Check> = (0..9).map(|_| check(QueryClass::C1, Agree)).collect();
        cs.push(check(QueryClass::C7, Agree));
        cs.push(check(QueryClass::C7, Inconclusive));
        // 10 of 11 conclusive (90.9%), each class has one: fine.
        let (per_class, why) = conclusive_summary(&ac, &cs);
        assert!(why.is_empty(), "{why:?}");
        assert_eq!(per_class[&QueryClass::C7].inconclusive, 1);
        assert!((per_class[&QueryClass::C7].inconclusive_rate - 0.5).abs() < 1e-9);
        assert_eq!(per_class[&QueryClass::C1].inconclusive_rate, 0.0);
        // C7 with no verdict at all blocks, whatever the total.
        cs[9] = check(QueryClass::C7, Inconclusive);
        let (_, why) = conclusive_summary(&ac, &cs);
        assert_eq!(why.len(), 2, "{why:?}");
        assert!(why[1].starts_with("C7: 0 of 2"), "{why:?}");
        assert!(
            why[0].contains("below --agree-min-conclusive-pct 90"),
            "{why:?}"
        );
        // Inconclusive never counts as agreement: all-inconclusive blocks.
        let all: Vec<Check> = (0..3)
            .map(|_| check(QueryClass::C3, Inconclusive))
            .collect();
        let (_, why) = conclusive_summary(&ac, &all);
        assert!(!why.is_empty());
        // Thresholds of zero never block.
        let lax = AgreementConfig {
            min_conclusive_pct: 0,
            min_conclusive_per_class: 0,
            ..ac
        };
        assert!(conclusive_summary(&lax, &all).1.is_empty());
        assert!(conclusive_summary(&ac, &[]).1.is_empty());
    }

    /// A manifest with `repos` repos of `refs` refs each (names only; the
    /// sampler never opens a mirror).
    fn manifest(repos: usize, refs: usize) -> Manifest {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = lanternfish_core::fixtures::build(&tmp.path().join("fx")).unwrap();
        let (r0, f0) = (m.repos[0].clone(), m.repos[0].refs[0].clone());
        m.repos = (0..repos)
            .map(|i| {
                let mut r = r0.clone();
                r.repo_id = format!("r{i}");
                r.refs = (0..refs)
                    .map(|j| {
                        let mut f = f0.clone();
                        f.name = format!("refs/heads/b{j}");
                        f
                    })
                    .collect();
                r
            })
            .collect();
        m
    }

    /// Truth where query `qi` has one hit in each (repo, ref) of `scopes(qi)`.
    fn truth(qs: &[Query], scopes: impl Fn(usize) -> Vec<(usize, usize)>) -> Truth {
        let mut sets = BTreeMap::new();
        for (qi, q) in qs.iter().enumerate() {
            let mut set = lanternfish_core::HitSet::new();
            for (r, f) in scopes(qi) {
                set.insert(lanternfish_core::Hit {
                    repo: format!("r{r}"),
                    ref_name: format!("refs/heads/b{f}"),
                    path: "p".into(),
                    line_number: 1,
                    line_text: None,
                });
            }
            sets.insert(q.id.clone(), set);
        }
        Truth::in_memory("rg", sets)
    }

    fn scope_key(m: &Manifest, p: &Pair<'_>) -> (String, String, String) {
        (
            p.query.id.clone(),
            m.repos[p.repo].repo_id.clone(),
            m.repos[p.repo].refs[p.rf].name.clone(),
        )
    }

    #[test]
    fn git_grep_sample_is_stratified_by_truth() {
        let m = manifest(5, 4); // 20 scopes per query
        let qs: Vec<Query> = (0..30)
            .map(|i| q(&format!("q{i}"), QueryClass::C1))
            .collect();

        // Sparse truth, as on T0: only q3 and q7 hit, in one scope each.
        // Uniform hashing over 600 triples would almost never draw them.
        let sparse = truth(&qs, |qi| match qi {
            3 => vec![(1, 2)],
            7 => vec![(4, 0)],
            _ => Vec::new(),
        });
        let s = sample_pairs(&qs, &m, &sparse, 20, 50).unwrap();
        assert_eq!(s.len(), 20);
        let ne: Vec<_> = s
            .iter()
            .filter(|p| p.nonempty)
            .map(|p| scope_key(&m, p))
            .collect();
        assert_eq!(
            ne.iter().cloned().collect::<BTreeSet<_>>(),
            BTreeSet::from([
                ("q3".into(), "r1".into(), "refs/heads/b2".into()),
                ("q7".into(), "r4".into(), "refs/heads/b0".into()),
            ])
        );
        // Each flag is the truth: the other 18 really are empty scopes.
        for p in &s {
            let (id, r, f) = scope_key(&m, p);
            let hit = sparse
                .hit_set(&id)
                .unwrap()
                .iter()
                .any(|h| h.repo == r && h.ref_name == f);
            assert_eq!(hit, p.nonempty, "{id} {r} {f}");
        }

        // Dense truth: every query hits in half its scopes. 80% (16) are
        // non-empty, spread round-robin over 16 distinct queries.
        let dense = truth(&qs, |_| {
            (0..5)
                .flat_map(|r| (0..4).map(move |f| (r, f)))
                .filter(|(r, f)| (r + f) % 2 == 0)
                .collect()
        });
        let s = sample_pairs(&qs, &m, &dense, 20, 50).unwrap();
        assert_eq!(s.len(), 20);
        let ne: Vec<&Pair<'_>> = s.iter().filter(|p| p.nonempty).collect();
        assert_eq!(ne.len(), 16);
        let distinct: BTreeSet<&str> = ne.iter().map(|p| p.query.id.as_str()).collect();
        assert_eq!(distinct.len(), 16);
        // A higher --agree-min-nonempty-pct raises the share.
        let s90 = sample_pairs(&qs, &m, &dense, 20, 90).unwrap();
        assert_eq!(s90.iter().filter(|p| p.nonempty).count(), 18);

        // Stable, no duplicates, and "everything" does not overflow.
        let again = sample_pairs(&qs, &m, &dense, 20, 50).unwrap();
        assert_eq!(
            s.iter().map(|p| scope_key(&m, p)).collect::<Vec<_>>(),
            again.iter().map(|p| scope_key(&m, p)).collect::<Vec<_>>()
        );
        let all = sample_pairs(&qs, &m, &dense, usize::MAX, 50).unwrap();
        assert_eq!(all.len(), 30 * 20);
        let uniq: BTreeSet<_> = all.iter().map(|p| scope_key(&m, p)).collect();
        assert_eq!(uniq.len(), all.len());
        assert_eq!(all.iter().filter(|p| p.nonempty).count(), 30 * 10);
        assert!(sample_pairs(&qs, &m, &dense, 0, 50).unwrap().is_empty());
    }

    #[test]
    fn too_few_nonempty_git_grep_checks_block() {
        use Verdict::*;
        let ac = AgreementConfig::default();
        let git = |nonempty: bool, v: Verdict| Check {
            against: GIT_GREP.into(),
            nonempty,
            ..check(QueryClass::C1, v)
        };
        // 10 checks, 8 non-empty sampled, all conclusive: fine.
        let mut cs: Vec<Check> = (0..10).map(|i| git(i < 8, Agree)).collect();
        let (per_class, why) = conclusive_summary(&ac, &cs);
        assert!(why.is_empty(), "{why:?}");
        assert_eq!(per_class[&QueryClass::C1].nonempty, 8);
        assert_eq!(per_class[&QueryClass::C1].nonempty_conclusive, 8);
        // Four of the non-empty ones inconclusive: 4 < 5 (50% of 10). The
        // conclusive threshold (90%) blocks as well; lift it to isolate.
        for c in cs.iter_mut().take(4) {
            c.verdict = Inconclusive;
        }
        let lax = AgreementConfig {
            min_conclusive_pct: 0,
            ..ac
        };
        let (_, why) = conclusive_summary(&lax, &cs);
        assert_eq!(why.len(), 1, "{why:?}");
        assert!(why[0].contains("--agree-min-nonempty-pct 50"), "{why:?}");
        // A corpus with only 2 non-empty scopes needs only those 2.
        let scarce: Vec<Check> = (0..10).map(|i| git(i < 2, Agree)).collect();
        assert!(conclusive_summary(&ac, &scarce).1.is_empty());
        let mut scarce_bad = scarce.clone();
        scarce_bad[0].verdict = Inconclusive;
        assert!(!conclusive_summary(&lax, &scarce_bad).1.is_empty());
        // Second-oracle checks and a zero threshold are not gated.
        let other: Vec<Check> = (0..10).map(|_| check(QueryClass::C1, Agree)).collect();
        assert!(conclusive_summary(&ac, &other).1.is_empty());
        let off = AgreementConfig {
            min_nonempty_pct: 0,
            ..lax
        };
        assert!(conclusive_summary(&off, &cs).1.is_empty());
    }
}

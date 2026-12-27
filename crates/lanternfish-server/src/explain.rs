//! `explain_query` (design §6): how a `search_code` request would run,
//! with **post-ACL numbers only**.
//!
//! It takes exactly `search_code`'s arguments and reports the effective
//! regex and case mode of each content atom, its gram plan (grams come from
//! the query alone under the fixed scheme), the scope as resolved over
//! visible refs, the admission class, the budgets, and the candidate docs
//! and bytes of V = C ∩ VB(P) ∩ scope. Pre-ACL document frequencies and
//! candidate counts are never reported: they count private blobs.
//! Nothing is verified, so no verification budget is charged.
//!
//! On an alt backend (`--backend zoekt|rg`) the answer has the same shape
//! minus the index facts (`grams`, `full_scan`, `budgets`, `candidates`),
//! which the backend cannot report and which are never fabricated. The
//! backend's own plan (its query, argv, deadline) goes to the operator log
//! (stderr), never to the answer: nothing the agent sees names the engine
//! (design `thesis-test.md` §17.2).
//!
//! With `order: "rank"` (ranking design §4.6) it adds `rank`: the profile
//! the request resolves to, the weight version, `D_max` and the weight
//! table, all constants or functions of the caller's own view. Never a
//! per-document score, a pre-ACL count, or anything from an `open` input.

use serde::Serialize;

use crate::admission::{CancelToken, Class};
use crate::core::Core;
use crate::error::{ErrorCode, ToolError};
use crate::meta::{Envelope, Truncation, TruncationReason};
use crate::principal::Principal;
use crate::search_code::{Mode, SearchCodeArgs, Syntax, compile};

/// Most scope refs listed by name; the total is always given.
pub const MAX_SCOPE_REFS: usize = 200;

/// One content atom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AtomOut {
    /// The atom's pattern as parsed.
    pub pattern: String,
    /// Regex (true) or literal.
    pub regex: bool,
    /// Case-sensitive, or ASCII-insensitive (D3).
    pub case_sensitive: bool,
    /// The Rust regex the verifier runs.
    pub effective_regex: String,
    /// Positive (contributes lines) or negated.
    pub positive: bool,
    /// Gram leaves in the plan (absent on an alt backend: an index fact).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grams: Option<usize>,
    /// The plan is a full scan of the scope (absent on an alt backend).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_scan: Option<bool>,
}

/// The resolved scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScopeOut {
    /// Refs searched.
    pub ref_count: usize,
    /// `repo@ref`, canonical order, at most [`MAX_SCOPE_REFS`].
    pub refs: Vec<String>,
}

/// Budgets in force for the request's class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BudgetsOut {
    /// Candidate-byte cap for exhaustive interactive requests.
    pub candidate_bytes: u64,
    /// Verification bytes for the class.
    pub verify_bytes: u64,
    /// Response bytes.
    pub response_bytes: usize,
}

/// Post-ACL candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CandidatesOut {
    /// Documents in V.
    pub docs: u64,
    /// Σ bytes over V.
    pub bytes: u64,
}

/// An `explain_query` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Explanation {
    /// `pattern` or `zoekt`.
    pub syntax: &'static str,
    /// Effective mode.
    pub mode: &'static str,
    /// Effective k (`null`: exhaustive).
    pub k: Option<usize>,
    /// `interactive` or `batch`.
    pub class: &'static str,
    /// Content atoms.
    pub atoms: Vec<AtomOut>,
    /// The scope over visible refs.
    pub scope: ScopeOut,
    /// Budgets (absent on an alt backend: they are byte budgets the
    /// backend does not have).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budgets: Option<BudgetsOut>,
    /// Post-ACL candidates (absent on an alt backend: an index fact).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<CandidatesOut>,
    /// Ranked order (present only with `order: "rank"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<RankOut>,
    /// Plain-language warnings.
    pub warnings: Vec<String>,
}

/// How a ranked `search_code` call would be ordered (ranking design §4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RankOut {
    /// The profile the request resolves to (§5.1).
    pub profile: crate::rank::Profile,
    /// The weight table's version.
    pub version: &'static str,
    /// The bound on the query-dependent part of every score.
    pub d_max: u64,
    /// The weight table (constants of the binary).
    pub weights: crate::rank::Weights,
}

/// Run `explain_query`.
pub fn explain_query(
    core: &Core,
    p: &Principal,
    a: &SearchCodeArgs,
    cancel: &CancelToken,
) -> Result<Envelope<Explanation>, ToolError> {
    let c = compile(a)?;
    let order = crate::search_code::effective_order(core, a, &c)?;
    if a.per_repo_limit.is_some() {
        // explain_query plans and counts; it selects nothing, so a limit
        // would be silently ignored.
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail("per_repo_limit does not apply to explain_query")
            .hint("drop per_repo_limit; explain_query counts every candidate"));
    }
    let ctx = core.begin(p, a.snapshot.as_deref())?;
    let repos = a.scope.as_ref().and_then(|s| s.repos.as_deref());
    let scope = ctx.scope_where(repos, c.refs(a), &|r| c.program.repo_may_pass(r))?;
    let alt = ctx.backend_plan(&c.program, &scope, c.class).transpose()?;
    if let Some(plan) = &alt {
        // Operator log only (see the module docs).
        eprintln!(
            "explain_query: {} plan {}",
            plan.name,
            serde_json::to_string(plan).unwrap_or_default()
        );
    }
    let ex = match alt {
        Some(_) => None,
        None => Some(ctx.explain(&c.program, &scope, c.class, cancel)?),
    };
    let mut names: Vec<(String, String)> = scope
        .refs()
        .iter()
        .map(|h| {
            let (r, n) = ctx.ref_name(h);
            (r.to_string(), n.to_string())
        })
        .collect();
    names.sort();
    let atoms: Vec<AtomOut> = c
        .program
        .atoms()
        .iter()
        .enumerate()
        .map(|(i, q)| {
            let plan = ex.as_ref().and_then(|e| e.atoms.get(i));
            AtomOut {
                pattern: q.pattern.clone(),
                regex: q.is_regex,
                case_sensitive: q.case_sensitive,
                effective_regex: q.effective_regex(),
                positive: c.program.is_positive(i),
                grams: plan.map(|p| p.grams),
                full_scan: plan.map(|p| p.full_scan),
            }
        })
        .collect();
    let b = ctx.budgets();
    let verify = b.verify_bytes(c.class);
    let mut warnings = Vec::new();
    for (i, a) in atoms.iter().enumerate() {
        if a.full_scan == Some(true) && a.positive {
            warnings.push(format!(
                "atom {i} has no usable grams: every in-scope file is a candidate (full scan)"
            ));
        }
    }
    let rank = (order == crate::rank::Order::Rank).then(|| {
        // The arm's table (`r1` on every arm but the default one), and
        // constants only: nothing of `open`'s live-doc statistics.
        let w = crate::rank::Weights::for_arm(core.toolset().arm());
        let profile = ctx.rank_profile(core.rank_config().profile);
        RankOut {
            profile,
            version: w.version,
            d_max: w.d_max(profile),
            weights: w,
        }
    });
    if rank.is_some() {
        warnings.push(
            "ranked order scores every candidate (no stop at the first k): candidate bytes are \
             the bytes it verifies"
                .to_string(),
        );
    }
    if let Some(ex) = &ex
        && ex.stats.candidate_bytes > verify
    {
        warnings.push(format!(
            "candidate bytes ({}) exceed the verification budget ({verify}): the answer may be \
             cut (complete:false, budget); narrow the scope or use the batch class",
            ex.stats.candidate_bytes
        ));
    }
    let out = Explanation {
        syntax: match a.syntax {
            Syntax::Pattern => "pattern",
            Syntax::Zoekt => "zoekt",
        },
        mode: match c.mode {
            Mode::Matches => "matches",
            Mode::Files => "files",
            Mode::RepoCounts => "repo_counts",
        },
        k: c.k,
        class: match c.class {
            Class::Interactive => "interactive",
            Class::Batch => "batch",
        },
        atoms,
        scope: ScopeOut {
            ref_count: names.len(),
            refs: names
                .iter()
                .take(MAX_SCOPE_REFS)
                .map(|(r, n)| format!("{r}@{n}"))
                .collect(),
        },
        budgets: ex.as_ref().map(|_| BudgetsOut {
            candidate_bytes: b.candidate_bytes,
            verify_bytes: verify,
            response_bytes: b.response_bytes,
        }),
        candidates: ex.as_ref().map(|ex| CandidatesOut {
            docs: ex.stats.candidate_docs,
            bytes: ex.stats.candidate_bytes,
        }),
        rank,
        warnings,
    };
    let mut skipped = scope.skipped.clone();
    // The counts stop where the time budget did.
    let stopped = ex.map(|e| e.skipped).unwrap_or_default();
    let cut = stopped.first().map(|s| TruncationReason {
        kind: Truncation::Budget,
        hint: Some(s.suggested.hint.clone()),
        also: Vec::new(),
    });
    skipped.extend(stopped);
    let mut env = Envelope::of(&ctx, cut.is_none(), cut, skipped, out);
    env.query_note = crate::meta::query_note(&a.query);
    Ok(env)
}

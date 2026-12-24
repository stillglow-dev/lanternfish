//! R92 (design `docs/design/r92-on-incomplete.md`; backlog R92, ideas
//! I1): the default arm's agent tools take `on_incomplete` (`"disclose"`,
//! the default, or `"error"`), with a deployment default
//! (`[serve.tools]`), mirroring `/api/search` (D41,
//! `design/api-search-partial.md`).
//!
//! - **Resolution** ([`take`], [`resolve`]) reads only the call's
//!   arguments and the configuration, before admission and any index
//!   work, so a refusal says nothing about the data. The table is
//!   `/api/search`'s (§1.3): a call may always be stricter; asking for
//!   `"disclose"` where the default is `"error"` and calls may not relax
//!   it is refused, never silently downgraded.
//! - **The check** ([`check`]) reads only the finished envelope (after
//!   `Envelope::of`, so after `with_view_disclosures` and
//!   `finish_skipped`), entries first whatever `complete` says (deny by
//!   default). A page is not a shortfall: the caller's own limit
//!   (`k_limit`, `repo_cap`) or a `cap` cut that carries its continuation;
//!   anything else that makes the answer short is, a commit message that
//!   `read_commit` cut included: its cursor continues the changes. The
//!   refusal carries the envelope's own `complete`, `truncation_reason`
//!   kind, `skipped[]` and `index_lag_s` (D41's `Lanternfish` block), its
//!   `query_note` (a rule on the query's text alone) and nothing else: no
//!   row, count, snapshot or cursor. When more than one
//!   cut shortened the answer, `detail` lists them all.
//!
//! - **History search pages** (R130): a page of `search_code`'s history
//!   modes discloses a `budget` entry for every repository it leaves
//!   unwalked, next to its cursor. The tool says which of them the next
//!   page walks ([`Continuation`]); [`check_page`] reads those, and only
//!   those, as the page boundary. Every other `budget` entry (a
//!   repository no later page walks) stays a shortfall.
//!
//! Leaks: the envelope is byte-identical whether a repo or ref the caller
//! cannot see is hidden, broken or absent (the leak suites), and the
//! decision and the error are pure functions of it (and of the
//! [`Continuation`], which names only repositories of that envelope's own
//! visible scope), so they are too.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::error::{ErrorCode, IncompleteBlock, ToolError};
use crate::meta::{ABSENCE_SHORTFALL_REASONS, is_informational, is_kept_last, is_path_only};
use crate::zoekt_api::PartialMode;

/// The argument's name.
pub const ARG: &str = "on_incomplete";

/// The deployment's policy (`[serve.tools]`, or the standalone server's
/// `--tools-*` flags). Read on the default arm's agent transports only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnIncompletePolicy {
    /// The mode when the call names none.
    pub on_incomplete: PartialMode,
    /// May a call ask for `disclose` when `on_incomplete` is `error`? A
    /// call may always be stricter than the default.
    pub allow_partial_request: bool,
}

impl Default for OnIncompletePolicy {
    /// `disclose` and `true` (I1: an `error` default would fail every
    /// fleet-wide query while one repo is held).
    fn default() -> Self {
        OnIncompletePolicy {
            on_incomplete: PartialMode::Disclose,
            allow_partial_request: true,
        }
    }
}

/// The argument's input schema (every default-arm tool). No `default`:
/// the default is the deployment's.
pub fn schema() -> Value {
    json!({"type": "string", "enum": ["disclose", "error"],
        "description": "error: never a partial answer: an incomplete error naming skipped[] \
                        whenever anything was not searched or read, except the caller's own k \
                        or per_repo_limit and a page cut that returns a cursor, next_after or \
                        next_offset to continue; disclose: the partial answer with \
                        complete:false; absent: the server's default (disclose unless \
                        configured)"})
}

/// Add the argument to every definition in `defs` (the default arm's).
pub fn add_to(defs: &mut [Value]) {
    for d in defs {
        if let Some(p) = d["inputSchema"]["properties"].as_object_mut() {
            p.insert(ARG.to_string(), schema());
        }
    }
}

fn invalid(detail: String) -> ToolError {
    ToolError::new(ErrorCode::InvalidArgument)
        .detail(detail)
        .hint("on_incomplete: \"disclose\" or \"error\"")
}

/// Take `on_incomplete` out of `args` (`None`: absent). The exact,
/// lowercase spellings only; anything else, `null` included, is refused.
pub fn take(args: &mut Value) -> Result<Option<PartialMode>, ToolError> {
    let Some(v) = args.as_object_mut().and_then(|o| o.remove(ARG)) else {
        return Ok(None);
    };
    match v.as_str().and_then(PartialMode::parse) {
        Some(m) => Ok(Some(m)),
        None => Err(invalid(format!(
            "on_incomplete must be \"disclose\" or \"error\", not {v}"
        ))),
    }
}

/// The effective mode for `requested` under `policy`
/// (`api-search-partial.md` §1.3's table).
pub fn resolve(
    policy: &OnIncompletePolicy,
    requested: Option<PartialMode>,
) -> Result<PartialMode, ToolError> {
    match requested {
        None => Ok(policy.on_incomplete),
        Some(PartialMode::Error) => Ok(PartialMode::Error),
        Some(PartialMode::Disclose)
            if policy.on_incomplete == PartialMode::Error && !policy.allow_partial_request =>
        {
            Err(invalid(
                "partial answers are not enabled on this server: on_incomplete \"disclose\" \
                 is refused (its default is \"error\")"
                    .into(),
            ))
        }
        Some(PartialMode::Disclose) => Ok(PartialMode::Disclose),
    }
}

/// Truncation kinds the caller asked for: its own page limits.
const PAGE_LIMITS: [&str; 2] = ["k_limit", "repo_cap"];

/// Reasons that describe the scope of an answer without making it short
/// (review MEDIUM 2, lfrg's ruling): informational, path-only, and
/// `no_visible_default` (a visible repository whose default branch is
/// not visible).
pub(crate) fn describes_scope(reason: &str) -> bool {
    is_informational(reason) || is_path_only(reason) || reason == "no_visible_default"
}

/// The classes `finish_skipped` keeps after every other entry when it
/// caps the list (`repo_cap`, then [`is_kept_last`]: path-only and
/// `repo_unavailable`). A capped list that still shows one of them dropped
/// nothing else. `refs_unnameable` (R121) and `no_visible_default` are
/// kept with the shortfalls, so this rule never counts them; a hidden
/// `no_visible_default` vouches through [`describes_scope`] instead (D101).
fn kept_after_shortfalls(reason: &str) -> bool {
    reason == "repo_cap" || is_kept_last(reason)
}

/// Is a `skipped[]` entry of `reason` a shortfall? Deny by default: every
/// reason that does not describe the scope or the caller's own
/// `repo_cap`, one classified later included. `overflow` is one unless
/// the list shows an entry of a kept-after class (`overflow_safe`), as
/// lfrg rules (review HIGH 1, fail closed).
fn is_shortfall(reason: &str, overflow_safe: bool) -> bool {
    match reason {
        "overflow" => !overflow_safe,
        "repo_cap" => false,
        r => !describes_scope(r),
    }
}

/// Does the answer carry the continuation of a page cut: a `cursor`
/// (`search_code`, `where_else`, history search), `results.cursor`
/// (`list_tree`, the nav tools), `results.next_after` (`list_repos`) or
/// `results.next_offset` (`read_file`)?
fn has_continuation(env: &Value) -> bool {
    let token = |v: &Value| v.as_str().is_some_and(|c| !c.is_empty());
    token(&env["cursor"])
        || token(&env["results"]["cursor"])
        || token(&env["results"]["next_after"])
        || env["results"]["next_offset"].is_u64()
}

/// Did `read_commit` cut the commit's message (`results.message_cut`)? A
/// `cap` that no cursor continues, whatever ended the page's changes.
fn message_cut(env: &Value) -> bool {
    env["results"]["message_cut"] == true
}

/// What a history search page (R130) says about its own `budget` entries:
/// the repositories the page's cursor continues. Never serialized; the
/// envelope is unchanged.
///
/// The tool fills it only with repositories a later page of the same
/// chain walks: one not yet enumerated (the next page enumerates it), or
/// one enumerated whose walk is unfinished and not stopped for the chain.
/// A repository with any other `budget` entry on the page (enumeration
/// that outlasted a whole page, Git's output ceiling, a commit too large
/// to read, a stop while reading metadata) is left out, so its aggregated
/// entry stays a shortfall.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Continuation {
    /// Repositories whose `budget` entry is the page boundary only.
    pub repos: BTreeSet<String>,
    /// The entries `finish_skipped` left out behind `overflow` are all
    /// such continuations, so the overflow hides no shortfall.
    pub overflow_continued: bool,
}

impl Continuation {
    /// Is `entry` a continuation `budget` entry: repository-scoped, no
    /// ref, no count, of a repository the cursor continues?
    fn covers(&self, entry: &Value) -> bool {
        entry["reason"] == "budget"
            && entry["scope"]["ref"].is_null()
            && entry["count"].is_null()
            && entry["scope"]["repo"]
                .as_str()
                .is_some_and(|r| self.repos.contains(r))
    }
}

/// Error mode's check of a finished envelope: `Ok` to answer it, or the
/// `incomplete` error. The entries are read whatever `complete` says. An
/// envelope without a boolean `complete`, or with a `skipped` that is not
/// a list of entries with a reason, is treated as incomplete (fail
/// closed).
pub fn check(env: &Value) -> Result<(), ToolError> {
    check_page(env, None)
}

/// [`check`] for a page that says which of its `budget` entries its
/// cursor continues (R130, history search). A continuation counts only
/// next to a non-empty `cursor`: without one nothing continues, and every
/// entry is read as [`check`] reads it. With one, a continuation entry is
/// not a shortfall, and a `budget` cut is the page boundary when the page
/// continues at least one repository and nothing else on it is short.
pub fn check_page(env: &Value, cont: Option<&Continuation>) -> Result<(), ToolError> {
    let cursor = env["cursor"].as_str().is_some_and(|c| !c.is_empty());
    let cont = cont.filter(|c| cursor && !c.repos.is_empty());
    let kind = env["truncation_reason"]["kind"].as_str();
    // Every cut the envelope names: `kind`, then `also`. One that is not a
    // string is a cut of no known name.
    let cuts: Vec<&str> = match &env["truncation_reason"]["also"] {
        Value::Null => kind.into_iter().collect(),
        Value::Array(a) => kind
            .into_iter()
            .chain(a.iter().map(|c| c.as_str().unwrap_or("")))
            .collect(),
        _ => kind.into_iter().chain([""]).collect(),
    };
    let empty = Value::Array(Vec::new());
    let skipped = env.get("skipped").unwrap_or(&empty);
    // An entry without a string reason is a shortfall of no known name.
    // A continuation entry (R130) is no reason at all: it is the page
    // boundary, reached through the cursor.
    let reasons: Vec<&str> = match skipped.as_array() {
        Some(a) => a
            .iter()
            .filter(|e| !cont.is_some_and(|c| c.covers(e)))
            .map(|e| e["reason"].as_str().unwrap_or(""))
            .collect(),
        None => vec![""],
    };
    let overflow_safe = reasons.iter().any(|r| kept_after_shortfalls(r))
        || cont.is_some_and(|c| c.overflow_continued);
    let first_shortfall = reasons
        .iter()
        .copied()
        .find(|r| is_shortfall(r, overflow_safe))
        .map(|r| if r.is_empty() { "incomplete" } else { r });
    // A page: the caller's own bound, or a response cut the caller can
    // continue from, or (R130) a history page's budget stop whose cursor
    // continues its unwalked repositories. Every cut named must be one.
    let boundary = |c: &str| match c {
        "cap" => has_continuation(env) && !message_cut(env),
        "budget" => cont.is_some(),
        c => PAGE_LIMITS.contains(&c),
    };
    let beyond = cuts.iter().copied().find(|c| !boundary(c));
    let page = kind.is_some() && beyond.is_none();
    if first_shortfall.is_none() {
        match env.get("complete").and_then(Value::as_bool) {
            Some(true) => return Ok(()),
            Some(false) if page => return Ok(()),
            _ => {}
        }
    }
    // Name the shortfall as D41's 422 does: the cut when it is not a
    // page, else the first shortfall entry.
    let cut = beyond.map(|c| if c.is_empty() { "incomplete" } else { c });
    // An absence answer that only `refs_unnameable` made short (R121: the
    // server says `complete: false` for it) is named by that entry.
    let absence = reasons
        .iter()
        .copied()
        .find(|r| ABSENCE_SHORTFALL_REASONS.contains(r));
    let what = cut.or(first_shortfall).or(absence).unwrap_or("incomplete");
    let hint = match what {
        "cap" if message_cut(env) => {
            "the commit message is over its size limit and no page serves the rest: pass \
             on_incomplete: \"disclose\" for the partial answer"
        }
        "budget" => {
            "narrow the query or the scope (repos, path, refs), or pass on_incomplete: \
             \"disclose\" for the partial answer"
        }
        "cap" => {
            "lower k or narrow the scope, or pass on_incomplete: \"disclose\" for the partial answer"
        }
        _ => {
            "narrow the scope to what is searchable now, retry later, or pass on_incomplete: \
             \"disclose\" for the partial answer"
        }
    };
    // `kind` alone would hide the others; one cut is said by `truncation`.
    let named = if cuts.len() > 1 {
        format!(" cut by: {};", cuts.join(", "))
    } else {
        String::new()
    };
    Err(ToolError {
        incomplete: Some(Box::new(IncompleteBlock {
            complete: false,
            truncation: kind.map_or(Value::Null, |k| Value::String(k.to_string())),
            skipped: skipped.clone(),
            index_lag_s: env.get("index_lag_s").and_then(Value::as_u64),
        })),
        ..ToolError::new(ErrorCode::Incomplete)
            .noted(env["query_note"].is_string())
            .detail(format!(
                "incomplete: {what};{named} on_incomplete is \"error\", so no partial answer is \
                 returned (see skipped)"
            ))
            .hint(hint)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(complete: bool, kind: Option<&str>, reasons: &[&str]) -> Value {
        json!({
            "complete": complete,
            "truncation_reason": kind.map(|k| json!({"kind": k})),
            "skipped": reasons.iter().map(|r| json!({"reason": r, "suggested": {"param": "scope", "hint": "h"}})).collect::<Vec<_>>(),
            "index_lag_s": null,
            "results": [{"repo": "secret-row"}],
            "snapshot": "lfs1.x",
        })
    }

    #[test]
    fn page_limits_pass_and_everything_else_is_refused() {
        assert!(check(&env(true, None, &["repo_unavailable"])).is_ok());
        assert!(check(&env(false, Some("k_limit"), &[])).is_ok());
        assert!(check(&env(false, Some("repo_cap"), &["repo_cap", "binary"])).is_ok());
        assert!(
            check(&env(
                false,
                Some("k_limit"),
                &["repo_unavailable", "overflow"]
            ))
            .is_ok()
        );
        // R121: `refs_unnameable` is kept with the shortfalls, so it never
        // vouches for an overflow.
        assert!(
            check(&env(
                false,
                Some("k_limit"),
                &["refs_unnameable", "overflow"]
            ))
            .is_err()
        );
        for (kind, reasons, what) in [
            (None, vec!["perm_stale"], "perm_stale"),
            (Some("k_limit"), vec!["index_stale"], "index_stale"),
            (Some("budget"), vec!["budget"], "budget"),
            (Some("cap"), vec![], "cap"),
            (None, vec!["unknown_ref"], "unknown_ref"),
            (None, vec![], "incomplete"),
            (
                Some("repo_cap"),
                vec!["repo_cap", "backend_error"],
                "backend_error",
            ),
        ] {
            let e = check(&env(false, kind, &reasons)).unwrap_err();
            assert_eq!(e.code, ErrorCode::Incomplete);
            assert!(
                e.detail
                    .as_deref()
                    .unwrap()
                    .starts_with(&format!("incomplete: {what};")),
                "{e}"
            );
            let j = serde_json::to_string(&e.to_json()).unwrap();
            assert!(!j.contains("secret-row") && !j.contains("lfs1.x"), "{j}");
            assert!(!j.contains("index_lag_s"), "null lag is absent: {j}");
        }
        // No `complete` at all: fail closed.
        assert!(check(&json!({"results": []})).is_err());
        assert!(check(&json!({"truncation_reason": {"kind": "k_limit"}, "skipped": []})).is_err());
    }

    #[test]
    fn the_error_carries_the_envelopes_block() {
        let mut v = env(false, Some("k_limit"), &["ref_not_indexed"]);
        v["index_lag_s"] = json!(7);
        let e = check(&v).unwrap_err();
        let b = e.incomplete.as_deref().unwrap();
        assert!(!b.complete);
        assert_eq!(b.truncation, json!("k_limit"));
        assert_eq!(b.skipped, v["skipped"]);
        assert_eq!(b.index_lag_s, Some(7));
        let e = check(&env(false, None, &["perm_stale"])).unwrap_err();
        assert_eq!(
            serde_json::to_value(&e).unwrap()["truncation"],
            Value::Null,
            "present as null"
        );
    }

    fn sk(reason: &'static str, repo: &str) -> crate::meta::Skipped {
        crate::meta::Skipped::new(
            reason,
            crate::meta::SkipScope {
                repo: Some(repo.to_string()),
                ref_name: None,
            },
            "scope",
            "h".to_string(),
        )
    }

    /// The envelope of `entries` after `finish_skipped`, cut by `kind`.
    fn finished(complete: bool, kind: Option<&str>, entries: Vec<crate::meta::Skipped>) -> Value {
        let skipped = crate::meta::finish_skipped(entries);
        json!({
            "complete": complete,
            "truncation_reason": kind.map(|k| json!({"kind": k})),
            "skipped": serde_json::to_value(&skipped).unwrap(),
            "index_lag_s": null,
            "results": [],
        })
    }

    /// Review HIGH 1: a shortfall the 50-entry cap would drop behind the
    /// caller's own `repo_cap` entries is never passed in error mode.
    #[test]
    fn a_shortfall_behind_repo_cap_entries_is_refused() {
        let mut v: Vec<_> = (0..50)
            .map(|i| sk("repo_cap", &format!("a{i:02}")))
            .collect();
        v.push(sk("ref_not_indexed", "zz/x"));
        let e = finished(false, Some("repo_cap"), v);
        let reasons: Vec<&str> = e["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["reason"].as_str().unwrap())
            .collect();
        assert!(reasons.contains(&"ref_not_indexed"), "kept: {e}");
        let err = check(&e).unwrap_err();
        assert!(
            err.detail
                .as_deref()
                .unwrap()
                .starts_with("incomplete: ref_not_indexed;"),
            "{err}"
        );
        // And with `k_limit`.
        let mut v: Vec<_> = (0..60)
            .map(|i| sk("repo_cap", &format!("a{i:02}")))
            .collect();
        v.push(sk("index_stale", "zz/x"));
        assert!(check(&finished(false, Some("k_limit"), v)).is_err());
    }

    /// An `overflow` hides no shortfall only when the list keeps an entry
    /// of a class `finish_skipped` keeps after every shortfall (`repo_cap`,
    /// path-only, informational). `no_visible_default` describes scope
    /// but is kept with the shortfalls, so 49 of them can hide one
    /// (51 entries: 49 kept, then `overflow`).
    #[test]
    fn an_overflow_counts_unless_a_kept_after_entry_shows() {
        let mut v: Vec<_> = (0..50)
            .map(|i| sk("no_visible_default", &format!("a{i:02}")))
            .collect();
        v.push(sk("ref_not_indexed", "zz/x"));
        let e = finished(true, None, v);
        assert_eq!(e["skipped"][49]["reason"], "overflow", "{e}");
        let err = check(&e).unwrap_err();
        assert!(
            err.detail
                .as_deref()
                .unwrap()
                .starts_with("incomplete: overflow;"),
            "{err}"
        );
        // A bare overflow (a list the check cannot see through): refused.
        assert!(check(&env(false, Some("k_limit"), &["overflow"])).is_err());
        assert!(check(&env(true, None, &["overflow"])).is_err());
        // Only path-only entries past the cap: the overflow hides only more
        // of them, so a complete listing passes.
        let v: Vec<_> = (0..70).map(|i| sk("binary", &format!("a{i:02}"))).collect();
        assert!(check(&finished(true, None, v)).is_ok());
        // `repo_cap` entries past the cap, nothing else: a page.
        let v: Vec<_> = (0..70)
            .map(|i| sk("repo_cap", &format!("a{i:02}")))
            .collect();
        assert!(check(&finished(false, Some("repo_cap"), v)).is_ok());
    }

    /// Review MEDIUM 2: the entries are read whatever `complete` says
    /// (deny by default); `no_visible_default` describes scope (lfrg's
    /// ruling) and passes whatever the cut.
    #[test]
    fn entries_are_read_even_on_a_complete_answer() {
        for r in [
            "brand_new_reason",
            "unknown_ref",
            "ref_not_indexed",
            "budget",
        ] {
            let e = check(&env(true, None, &[r])).unwrap_err();
            assert!(
                e.detail
                    .as_deref()
                    .unwrap()
                    .starts_with(&format!("incomplete: {r};")),
                "{e}"
            );
        }
        for kind in [None, Some("k_limit")] {
            let complete = kind.is_none();
            assert!(
                check(&env(complete, kind, &["no_visible_default"])).is_ok(),
                "{kind:?}"
            );
        }
        assert!(
            check(&env(
                true,
                None,
                &["repo_unavailable", "binary", "refs_unnameable"]
            ))
            .is_ok()
        );
    }

    /// R121: `refs_unnameable` makes an absence answer short (the server
    /// says `complete: false` with no cut), so error mode refuses it and
    /// names it; next to rows (`complete: true`, or a page) it stays
    /// informational and passes.
    #[test]
    fn refs_unnameable_is_refused_on_an_absence_answer_only() {
        let mut absent = env(false, None, &["refs_unnameable"]);
        absent["results"] = json!([]);
        let e = check(&absent).unwrap_err();
        assert!(
            e.detail
                .as_deref()
                .unwrap()
                .starts_with("incomplete: refs_unnameable;"),
            "{e}"
        );
        assert!(check(&env(true, None, &["refs_unnameable"])).is_ok());
        assert!(check(&env(false, Some("k_limit"), &["refs_unnameable"])).is_ok());
        // R121 keeps it with the shortfalls when the list is cut, so it
        // cannot vouch for an overflow: 50 of them can hide a shortfall.
        let mut v: Vec<_> = (0..50)
            .map(|i| sk("refs_unnameable", &format!("a{i:02}")))
            .collect();
        v.push(sk("ref_not_indexed", "zz/x"));
        let e = finished(true, None, v.clone());
        assert_eq!(e["skipped"][49]["reason"], "overflow", "{e}");
        assert!(check(&e).is_err());
        // The same behind a page with rows and a `k_limit` stop (round-2
        // review): the overflowed `ref_not_indexed` is never passed.
        let mut e = finished(false, Some("k_limit"), v);
        e["results"] = json!([{"repo": "a00", "path": "x"}]);
        assert_eq!(e["skipped"][49]["reason"], "overflow", "{e}");
        assert!(check(&e).is_err(), "{e}");
    }

    /// Review MEDIUM 1: a `cap` page that carries a continuation, where
    /// nothing else is short, is a page; without one it is refused.
    #[test]
    fn a_cap_page_with_a_continuation_passes() {
        let conts = [
            json!({"cursor": "lfc1.x"}),
            json!({"results": {"cursor": "lfc1.x"}}),
            json!({"results": {"next_after": "h/a"}}),
            json!({"results": {"next_offset": 41}}),
        ];
        for c in &conts {
            let mut v = env(false, Some("cap"), &["binary", "repo_cap"]);
            for (k, x) in c.as_object().unwrap() {
                v[k] = x.clone();
            }
            assert!(check(&v).is_ok(), "{v}");
            // Something else short on the page: refused, named.
            let mut w = v.clone();
            w["skipped"]
                .as_array_mut()
                .unwrap()
                .push(json!({"reason": "repo_held", "scope": {"repo": "b"}}));
            let e = check(&w).unwrap_err();
            assert!(
                e.detail
                    .as_deref()
                    .unwrap()
                    .starts_with("incomplete: repo_held;"),
                "{e}"
            );
            // Another cut as well: refused.
            let mut w = v.clone();
            w["truncation_reason"]["also"] = json!(["budget"]);
            assert!(check(&w).is_err(), "{w}");
        }
        // No continuation: refused, named `cap`.
        for empty in [
            json!({}),
            json!({"cursor": null}),
            json!({"results": {"cursor": ""}}),
        ] {
            let mut v = env(false, Some("cap"), &[]);
            for (k, x) in empty.as_object().unwrap() {
                v[k] = x.clone();
            }
            let e = check(&v).unwrap_err();
            assert!(
                e.detail.as_deref().unwrap().starts_with("incomplete: cap;"),
                "{e}"
            );
        }
        // A budget stop is never a page, continuation or not.
        let mut v = env(false, Some("budget"), &[]);
        v["cursor"] = json!("lfc1.x");
        assert!(check(&v).is_err());
    }

    /// Every named cut must be the caller's own bound or continued; the
    /// refusal names the first that is not, `kind` first.
    #[test]
    fn every_named_cut_must_be_a_page_boundary() {
        for (kind, also, cursor, want) in [
            ("k_limit", json!(["repo_cap"]), false, None),
            ("k_limit", json!(["cap"]), true, None),
            ("k_limit", json!(["cap"]), false, Some("cap")),
            ("cap", json!(["k_limit"]), true, None),
            ("cap", json!(["k_limit"]), false, Some("cap")),
            ("cap", json!(["budget"]), true, Some("budget")),
            ("budget", json!(["k_limit", "cap"]), true, Some("budget")),
            (
                "k_limit",
                json!(["repo_cap", "budget"]),
                true,
                Some("budget"),
            ),
        ] {
            let mut v = env(false, Some(kind), &[]);
            v["truncation_reason"]["also"] = also;
            if cursor {
                v["cursor"] = json!("lfc1.x");
            }
            match (check(&v), want) {
                (Ok(()), None) => {}
                (Err(e), Some(w)) => {
                    let d = e.detail.as_deref().unwrap();
                    assert!(d.starts_with(&format!("incomplete: {w};")), "{v}: {d}");
                }
                (r, _) => panic!("{v}: {r:?}"),
            }
        }
    }

    /// The refusal says every cut the envelope names, not only `kind`; one
    /// cut reads as before.
    #[test]
    fn the_refusal_names_every_cut() {
        let detail = |also: Value| {
            let mut v = env(false, Some("budget"), &[]);
            if !also.is_null() {
                v["truncation_reason"]["also"] = also;
            }
            let e = check(&v).unwrap_err();
            assert_eq!(e.incomplete.as_deref().unwrap().truncation, json!("budget"));
            e.detail.unwrap()
        };
        let d = detail(json!(["k_limit", "cap"]));
        assert!(
            d.starts_with("incomplete: budget; cut by: budget, k_limit, cap; on_incomplete is"),
            "{d}"
        );
        let d = detail(Value::Null);
        assert!(d.starts_with("incomplete: budget; on_incomplete is"), "{d}");
    }

    /// A commit message cut at its size limit is continued by no cursor:
    /// the page is refused whatever ended its changes.
    #[test]
    fn a_cut_message_is_never_a_page() {
        for (kind, also) in [("k_limit", json!(["cap"])), ("cap", Value::Null)] {
            let mut v = env(false, Some(kind), &[]);
            if !also.is_null() {
                v["truncation_reason"]["also"] = also;
            }
            v["results"] = json!({"cursor": "lfc1.x", "changes": []});
            assert!(check(&v).is_ok(), "{v}");
            v["results"]["message_cut"] = json!(true);
            let e = check(&v).unwrap_err();
            let d = e.detail.as_deref().unwrap();
            assert!(d.starts_with("incomplete: cap;"), "{d}");
            assert!(e.hint.as_deref().unwrap().contains("message"), "{e:?}");
        }
    }

    fn cont(repos: &[&str], overflow_continued: bool) -> Continuation {
        Continuation {
            repos: repos.iter().map(|r| r.to_string()).collect(),
            overflow_continued,
        }
    }

    fn history_page(kind: &str, entries: Value, cursor: Option<&str>) -> Value {
        json!({
            "complete": false,
            "truncation_reason": {"kind": kind, "hint": "pass cursor to continue the history walk"},
            "skipped": entries,
            "index_lag_s": null,
            "results": [{"repo": "a", "commit": "secret-row"}],
            "cursor": cursor,
        })
    }

    fn budget(repo: &str) -> Value {
        json!({"reason": "budget", "scope": {"repo": repo}, "suggested": {"param": "", "hint": "h"}})
    }

    /// R130: a history page's continuation entries are its boundary, next
    /// to its cursor only; every other `budget` entry, and every other
    /// reason, is still a shortfall.
    #[test]
    fn history_continuations_are_the_page_boundary_only() {
        let both = json!([budget("a"), budget("b")]);
        let c = cont(&["a", "b"], false);
        for kind in ["budget", "k_limit", "cap"] {
            let v = history_page(kind, both.clone(), Some("lfc1.x"));
            assert!(check_page(&v, Some(&c)).is_ok(), "{kind}");
            // Without the tool's word, or for another tool: refused.
            assert!(check_page(&v, None).is_err(), "{kind}");
            assert!(check(&v).is_err(), "{kind}");
            // No cursor: nothing continues.
            for cur in [None, Some("")] {
                let v = history_page(kind, both.clone(), cur);
                let e = check_page(&v, Some(&c)).unwrap_err();
                assert_eq!(e.code, ErrorCode::Incomplete);
            }
        }
        // One repository is not continued: a shortfall, named.
        let v = history_page("budget", both.clone(), Some("lfc1.x"));
        let e = check_page(&v, Some(&cont(&["a"], false))).unwrap_err();
        assert!(
            e.detail
                .as_deref()
                .unwrap()
                .starts_with("incomplete: budget;"),
            "{e}"
        );
        let j = serde_json::to_string(&e.to_json()).unwrap();
        assert!(!j.contains("secret-row") && !j.contains("lfc1.x"), "{j}");
        // An empty continuation never makes a budget stop a page.
        let v = history_page("budget", json!([]), Some("lfc1.x"));
        assert!(check_page(&v, Some(&cont(&[], false))).is_err());
        // A counted entry (commits too large to read) or a ref-scoped one
        // is never a continuation, whatever the set says.
        let mut counted = budget("a");
        counted["count"] = json!(2);
        let mut scoped = budget("a");
        scoped["scope"]["ref"] = json!("refs/heads/main");
        for e in [counted, scoped] {
            let v = history_page("budget", json!([e]), Some("lfc1.x"));
            assert!(check_page(&v, Some(&cont(&["a"], false))).is_err(), "{v}");
        }
        // Another reason next to continuations: refused, named.
        let v = history_page(
            "budget",
            json!([budget("a"), {"reason": "history_unavailable", "scope": {"repo": "b"}}]),
            Some("lfc1.x"),
        );
        let e = check_page(&v, Some(&cont(&["a"], false))).unwrap_err();
        assert!(
            e.detail
                .as_deref()
                .unwrap()
                .starts_with("incomplete: history_unavailable;"),
            "{e}"
        );
        // The page's own end next to it (`k`, or the cap the cursor
        // continues) is a boundary too; any other cut is refused.
        for (also, ok) in [
            (json!(["k_limit"]), true),
            (json!(["cap"]), true),
            (json!(["k_limit", "other"]), false),
            (json!([7]), false),
            (json!("cap"), false),
        ] {
            let mut v = history_page("budget", both.clone(), Some("lfc1.x"));
            v["truncation_reason"]["also"] = also;
            assert_eq!(check_page(&v, Some(&c)).is_ok(), ok, "{v}");
        }
        // An overflow passes only when the tool says it hides continuations.
        let v = history_page(
            "budget",
            json!([budget("a"), {"reason": "overflow", "count": 3}]),
            Some("lfc1.x"),
        );
        assert!(check_page(&v, Some(&cont(&["a"], false))).is_err());
        assert!(check_page(&v, Some(&cont(&["a"], true))).is_ok());
        // ... and never without a cursor.
        let v = history_page(
            "budget",
            json!([budget("a"), {"reason": "overflow", "count": 3}]),
            None,
        );
        assert!(check_page(&v, Some(&cont(&["a"], true))).is_err());
    }

    #[test]
    fn take_and_resolve() {
        let mut a = json!({"query": "x", "on_incomplete": "error"});
        assert_eq!(take(&mut a).unwrap(), Some(PartialMode::Error));
        assert_eq!(a, json!({"query": "x"}));
        assert_eq!(take(&mut a).unwrap(), None);
        for bad in [json!("Error"), json!(null), json!(""), json!(1)] {
            let mut a = json!({ "on_incomplete": bad });
            assert_eq!(take(&mut a).unwrap_err().code, ErrorCode::InvalidArgument);
        }
        let strict = OnIncompletePolicy {
            on_incomplete: PartialMode::Error,
            allow_partial_request: false,
        };
        assert!(resolve(&strict, Some(PartialMode::Disclose)).is_err());
        assert_eq!(resolve(&strict, None).unwrap(), PartialMode::Error);
        assert_eq!(
            resolve(&OnIncompletePolicy::default(), None).unwrap(),
            PartialMode::Disclose
        );
    }
}

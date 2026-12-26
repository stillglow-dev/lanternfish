//! Tool errors: the stable `{"error":{code, detail?, hint?}}` shape (design §9.1).
//!
//! **Uniform-error rule** (design §4.5): for repos, refs, commits, paths and
//! blob ids, "does not exist" and "not visible" must produce byte-identical
//! errors. Every constructor here therefore takes only strings the caller
//! supplied, or strings computed from the principal's
//! [`crate::visibility::VisibleView`]. Nothing here ever reads the snapshot.

use std::fmt;

use serde::Serialize;

/// Stable error codes. Additive only once frozen (P3 API contract).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// A repo argument fails the §4.1 syntax rules.
    InvalidRepo,
    /// A ref or ref glob fails the §4.2 syntax rules.
    InvalidRef,
    /// A commit id fails the §4.3 syntax rules.
    InvalidCommit,
    /// A path fails the §4.4 rules.
    InvalidPath,
    /// A glob fails the §4.4 rules.
    InvalidGlob,
    /// The query itself is invalid (empty, inline flags, empty match, ...).
    InvalidQuery,
    /// No visible repo of that name (also: does not exist).
    UnknownRepo,
    /// No visible ref of that name (also: does not exist).
    UnknownRef,
    /// A bare ref name matches both a visible branch and a visible tag.
    AmbiguousRef,
    /// No usable commit with that id in the repo: not a visible tip and
    /// not reachable from one (also: absent, a tag, tree or blob id, or a
    /// commit only hidden refs or a fork's shared objects hold; §4.3).
    UnknownCommit,
    /// The snapshot token is expired, evicted, unknown, foreign or garbage.
    SnapshotExpired,
    /// A tool or mode that is not real yet (never an empty result).
    NotImplemented,
    /// A regex over the §8.4 compile limits.
    RegexTooComplex,
    /// A regex construct outside the dialect (look-around, backreference).
    UnsupportedRegex,
    /// A query-string construct outside the D8 subset (with a rewrite).
    UnsupportedQuery,
    /// An exhaustive interactive request over the candidate budget.
    UseBatch,
    /// The request was cancelled (never returned to a client that left).
    Cancelled,
    /// A tool argument outside its range (`offset`, `depth`, `k`, ...).
    InvalidArgument,
    /// No file or directory at that path on that (visible) ref. A visible
    /// ref's tree is visible as a whole, so this never depends on anything
    /// the principal cannot see.
    UnknownPath,
    /// `read_file` on a path-only entry (binary, too large, symlink, ...);
    /// `reason` says which.
    NotText,
    /// `read_file` on a directory.
    NotAFile,
    /// `list_tree` on a file.
    NotADirectory,
    /// No tool of that name.
    UnknownTool,
    /// A server-side failure. Carries no detail (index paths, doc ids, ...).
    Internal,
    /// No servable index yet (first build, a format-mismatch rebuild, a
    /// restored store; security-gaps §7). Uniform: it names nothing, and
    /// is never a partial or empty answer.
    NotReady,
    /// A ref (or a repo with no served ref) the principal can see is
    /// synced but not in the served generation yet, or was dropped by the
    /// ref policy (TM-G10, security-gaps §5.1). Only ever answered for
    /// what is visible: a hidden ref answers `unknown_ref`, like an
    /// absent one. `detail` says how far behind, or the policy reason.
    RefNotIndexed,
    /// The call cannot be served now. Retryable (HTTP 429), nothing is
    /// queued, and `detail` says which cause it is:
    /// - the caller already has its cap of running calls of this request's
    ///   class (design §8.1, D46 item 1): nothing was run, and it depends
    ///   only on the caller's own running calls;
    /// - another page of the same history chain is still running;
    /// - a large search, or a reply, found no room in the memory that all
    ///   callers share ([`crate::core`]): the search ran in part, or the
    ///   call ran and its reply was not sent.
    Overloaded,
    /// An answer that would be incomplete, refused because the call (or
    /// the deployment) asked for `on_incomplete: "error"` (R92, design
    /// `r92-on-incomplete.md`). Carries the answer's own post-ACL
    /// `skipped[]` and never a result row.
    Incomplete,
}

impl ErrorCode {
    /// Every code, in [`ErrorCode::index`] order (the operator metrics'
    /// fixed `outcome` label set, [`crate::tool_metrics`]).
    pub const ALL: [ErrorCode; 28] = [
        ErrorCode::InvalidRepo,
        ErrorCode::InvalidRef,
        ErrorCode::InvalidCommit,
        ErrorCode::InvalidPath,
        ErrorCode::InvalidGlob,
        ErrorCode::InvalidQuery,
        ErrorCode::UnknownRepo,
        ErrorCode::UnknownRef,
        ErrorCode::AmbiguousRef,
        ErrorCode::UnknownCommit,
        ErrorCode::SnapshotExpired,
        ErrorCode::NotImplemented,
        ErrorCode::RegexTooComplex,
        ErrorCode::UnsupportedRegex,
        ErrorCode::UnsupportedQuery,
        ErrorCode::UseBatch,
        ErrorCode::Cancelled,
        ErrorCode::InvalidArgument,
        ErrorCode::UnknownPath,
        ErrorCode::NotText,
        ErrorCode::NotAFile,
        ErrorCode::NotADirectory,
        ErrorCode::UnknownTool,
        ErrorCode::Internal,
        ErrorCode::NotReady,
        ErrorCode::RefNotIndexed,
        ErrorCode::Overloaded,
        ErrorCode::Incomplete,
    ];

    /// This code's position in [`ErrorCode::ALL`]. The match is
    /// exhaustive, so a new code does not compile until it has a place;
    /// the check below the impl keeps `ALL` in this order.
    pub const fn index(self) -> usize {
        match self {
            ErrorCode::InvalidRepo => 0,
            ErrorCode::InvalidRef => 1,
            ErrorCode::InvalidCommit => 2,
            ErrorCode::InvalidPath => 3,
            ErrorCode::InvalidGlob => 4,
            ErrorCode::InvalidQuery => 5,
            ErrorCode::UnknownRepo => 6,
            ErrorCode::UnknownRef => 7,
            ErrorCode::AmbiguousRef => 8,
            ErrorCode::UnknownCommit => 9,
            ErrorCode::SnapshotExpired => 10,
            ErrorCode::NotImplemented => 11,
            ErrorCode::RegexTooComplex => 12,
            ErrorCode::UnsupportedRegex => 13,
            ErrorCode::UnsupportedQuery => 14,
            ErrorCode::UseBatch => 15,
            ErrorCode::Cancelled => 16,
            ErrorCode::InvalidArgument => 17,
            ErrorCode::UnknownPath => 18,
            ErrorCode::NotText => 19,
            ErrorCode::NotAFile => 20,
            ErrorCode::NotADirectory => 21,
            ErrorCode::UnknownTool => 22,
            ErrorCode::Internal => 23,
            ErrorCode::NotReady => 24,
            ErrorCode::RefNotIndexed => 25,
            ErrorCode::Overloaded => 26,
            ErrorCode::Incomplete => 27,
        }
    }

    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::InvalidRepo => "invalid_repo",
            ErrorCode::InvalidRef => "invalid_ref",
            ErrorCode::InvalidCommit => "invalid_commit",
            ErrorCode::InvalidPath => "invalid_path",
            ErrorCode::InvalidGlob => "invalid_glob",
            ErrorCode::InvalidQuery => "invalid_query",
            ErrorCode::UnknownRepo => "unknown_repo",
            ErrorCode::UnknownRef => "unknown_ref",
            ErrorCode::AmbiguousRef => "ambiguous_ref",
            ErrorCode::UnknownCommit => "unknown_commit",
            ErrorCode::SnapshotExpired => "snapshot_expired",
            ErrorCode::NotImplemented => "not_implemented",
            ErrorCode::RegexTooComplex => "regex_too_complex",
            ErrorCode::UnsupportedRegex => "unsupported_regex",
            ErrorCode::UnsupportedQuery => "unsupported_query",
            ErrorCode::UseBatch => "use_batch",
            ErrorCode::Cancelled => "cancelled",
            ErrorCode::InvalidArgument => "invalid_argument",
            ErrorCode::UnknownPath => "unknown_path",
            ErrorCode::NotText => "not_text",
            ErrorCode::NotAFile => "not_a_file",
            ErrorCode::NotADirectory => "not_a_directory",
            ErrorCode::UnknownTool => "unknown_tool",
            ErrorCode::Internal => "internal",
            ErrorCode::NotReady => "not_ready",
            ErrorCode::RefNotIndexed => "ref_not_indexed",
            ErrorCode::Overloaded => "overloaded",
            ErrorCode::Incomplete => "incomplete",
        }
    }
}

// `ALL` lists each code once, at its `index`.
const _: () = {
    let mut i = 0;
    while i < ErrorCode::ALL.len() {
        assert!(ErrorCode::ALL[i].index() == i);
        i += 1;
    }
};

/// A tool error. Serializes as the inner object of `{"error": …}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolError {
    /// Stable code.
    pub code: ErrorCode,
    /// Human-readable detail. Only caller-supplied strings or visible names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// A concrete next step. Only caller-supplied strings or visible names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The tool, on `not_implemented`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<&'static str>,
    /// What a `not_implemented` tool or mode waits for (e.g. `catalog`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<&'static str>,
    /// The skip reason, on `not_text`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// How long to wait before retrying, on `overloaded` (a constant,
    /// [`crate::admission::RETRY_AFTER_MS`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u32>,
    /// On `incomplete` only (R92): the refused answer's own block,
    /// flattened into the error object (boxed: it is absent on every
    /// other error).
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<Box<IncompleteBlock>>,
    /// The call's text holds U+FFFD: the `query_note` that the refused
    /// answer would have carried ([`crate::meta::query_note`]). A rule on
    /// the query as written, never on what the caller can see. A flag, not
    /// the text, to keep the error small.
    #[serde(serialize_with = "query_note", skip_serializing_if = "is_false")]
    pub query_note: bool,
    /// The query parser refused a `rev:` term ([`crate::qs::rev_refusal_with`]
    /// reads this). Never on the wire.
    #[serde(skip)]
    pub rev_term: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

fn query_note<S: serde::Serializer>(_: &bool, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(crate::meta::QUERY_NOTE)
}

/// What an `incomplete` error (R92, design `r92-on-incomplete.md` §3)
/// carries of the refused answer: D41's `Lanternfish` block, nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IncompleteBlock {
    /// `false`, as the refused answer's.
    pub complete: bool,
    /// The refused answer's `truncation_reason.kind`, or `null`.
    pub truncation: serde_json::Value,
    /// The refused answer's own `skipped[]`, as it was (post-ACL,
    /// aggregated, capped with `overflow`).
    pub skipped: serde_json::Value,
    /// Only where the view tracks the index: the refused answer's
    /// `index_lag_s`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_lag_s: Option<u64>,
}

impl ToolError {
    /// An error with a code only.
    pub fn new(code: ErrorCode) -> Self {
        ToolError {
            code,
            detail: None,
            hint: None,
            tool: None,
            depends_on: None,
            reason: None,
            retry_after_ms: None,
            incomplete: None,
            query_note: false,
            rev_term: false,
        }
    }

    /// Set the detail.
    pub fn detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }

    /// Set the hint.
    pub fn hint(mut self, h: impl Into<String>) -> Self {
        self.hint = Some(h.into());
        self
    }

    /// Say `query_note` too, when the refused answer has one (`noted`).
    pub fn noted(mut self, noted: bool) -> Self {
        self.query_note = noted;
        self
    }

    /// A structured stub (design §6): `tool` is not real yet and waits for
    /// `depends_on`. Never an empty result.
    pub fn not_implemented(
        tool: &'static str,
        depends_on: &'static str,
        detail: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        ToolError {
            tool: Some(tool),
            depends_on: Some(depends_on),
            ..ToolError::new(ErrorCode::NotImplemented)
                .detail(detail)
                .hint(hint)
        }
    }

    /// The one `snapshot_expired` error (design §7.3). Expired, evicted,
    /// unknown, foreign-principal and pre-restart tokens all get exactly
    /// this value.
    pub fn snapshot_expired() -> Self {
        ToolError::new(ErrorCode::SnapshotExpired)
            .hint("retry without snapshot to pin the current state")
    }

    /// An internal error. The cause is logged by the caller, never returned.
    pub fn internal() -> Self {
        ToolError::new(ErrorCode::Internal)
    }

    /// The one `not_ready` error: the same for every principal, tool and
    /// argument (security-gaps §7).
    pub fn not_ready() -> Self {
        ToolError::new(ErrorCode::NotReady)
            .detail("index is being built")
            .hint("retry later")
    }

    /// The wire form `{"error": {...}}`.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "error": self })
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code.as_str())?;
        if let Some(d) = &self.detail {
            write!(f, ": {d}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ToolError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_shape() {
        let e = ToolError::new(ErrorCode::UnknownRef)
            .detail("no visible ref \"x\"")
            .hint("h");
        assert_eq!(
            serde_json::to_string(&e.to_json()).unwrap(),
            r#"{"error":{"code":"unknown_ref","detail":"no visible ref \"x\"","hint":"h"}}"#
        );
        let e = ToolError::internal();
        assert_eq!(
            serde_json::to_string(&e.to_json()).unwrap(),
            r#"{"error":{"code":"internal"}}"#
        );
    }

    #[test]
    fn codes_serialize_as_wire_names() {
        for c in [
            ErrorCode::InvalidRepo,
            ErrorCode::InvalidRef,
            ErrorCode::InvalidCommit,
            ErrorCode::InvalidPath,
            ErrorCode::InvalidGlob,
            ErrorCode::InvalidQuery,
            ErrorCode::UnknownRepo,
            ErrorCode::UnknownRef,
            ErrorCode::AmbiguousRef,
            ErrorCode::SnapshotExpired,
            ErrorCode::NotImplemented,
            ErrorCode::RegexTooComplex,
            ErrorCode::UnsupportedRegex,
            ErrorCode::UnsupportedQuery,
            ErrorCode::UseBatch,
            ErrorCode::Cancelled,
            ErrorCode::Internal,
            ErrorCode::NotReady,
            ErrorCode::RefNotIndexed,
            ErrorCode::Overloaded,
            ErrorCode::Incomplete,
        ] {
            assert_eq!(
                serde_json::to_value(c).unwrap(),
                serde_json::json!(c.as_str())
            );
        }
    }
}

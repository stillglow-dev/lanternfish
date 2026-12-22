//! Canonicalization of repo, ref, commit, path and glob arguments (design §4,
//! strategy P5).
//!
//! Every argument goes through here **before** any lookup, ACL check, cache
//! key or log line. Canonicalization is pure: it never consults a snapshot,
//! so its answer cannot depend on what exists or what is visible. Resolution
//! against the principal's view comes afterwards.
//!
//! **Reject, never normalize** (one spelling per object keeps the leak
//! analysis simple), with three deliberate exceptions, each of which maps
//! one input to exactly one object: uppercase hex in commit ids is
//! lowercased, `heads/X` and `tags/X` expand to `refs/heads/X` and
//! `refs/tags/X`, and bare `X` / `HEAD` are resolved later against visible
//! refs only.
//!
//! Decisions on the cases the design left open:
//!
//! - **No decoding of any kind.** `%2e%2e/x`, `a%2Fb` and `%00` are literal
//!   bytes, valid in a path; they never become `../x`, `a/b` or NUL.
//! - **No Unicode normalization.** Git compares bytes, so NFC `é` and NFD
//!   `e\u{301}` name different files, and fullwidth `／` (U+FF0F) is an
//!   ordinary character, not a separator.
//! - **C1 controls, bidi controls and zero-width characters are accepted
//!   verbatim** in paths and refs. Git allows them, so rejecting them would
//!   make a real, visible file unreachable; and since nothing strips them, a
//!   lookalike name with an invisible character names a *different* object
//!   (which then resolves to the uniform `unknown_*` answer). Only C0
//!   controls and DEL are rejected.
//! - Limits are in **bytes**, not characters.

use regex::{Regex, RegexBuilder};

use crate::error::{ErrorCode, ToolError};

/// Maximum bytes of a ref name or ref glob.
pub const MAX_REF_LEN: usize = 1024;
/// Maximum bytes of a repo id.
pub const MAX_REPO_LEN: usize = 1024;
use lanternfish_core::glob::is_ctl;
pub use lanternfish_core::glob::{
    MAX_GLOB_ALTERNATIVES, MAX_GLOB_LEN, MAX_PATH_LEN, MAX_SEGMENT_LEN,
};

/// The rule of a ref glob without a namespace (`*`, `release-*`, `!main`).
pub const GLOB_NEEDS_NAMESPACE: &str = "glob_needs_namespace";

/// The hint of [`GLOB_NEEDS_NAMESPACE`] where the value is a `refs` entry.
/// Fixed text: it neither repeats the caller's value nor depends on what
/// exists. The query string has its own ([`crate::qs::REV_GLOB_HINT`]).
pub const REF_GLOB_HINT: &str = "start the glob with its namespace (after the `!`, if any): \
     `refs/**` is every visible branch and tag, `refs/heads/...` or `refs/tags/...` is one kind, \
     e.g. `refs/heads/release-*`";

/// A canonicalization failure: which rule, and the corrected spelling when
/// there is exactly one. Built only from the caller's own input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonError {
    /// `invalid_repo`, `invalid_ref`, `invalid_commit`, `invalid_path` or
    /// `invalid_glob`.
    pub code: ErrorCode,
    /// The rule that failed, e.g. `dot_segment`.
    pub rule: &'static str,
    /// The corrected spelling, if one exists.
    pub suggestion: Option<String>,
}

impl CanonError {
    fn new(code: ErrorCode, rule: &'static str) -> Self {
        CanonError {
            code,
            rule,
            suggestion: None,
        }
    }

    fn suggest(mut self, s: Option<String>) -> Self {
        self.suggestion = s;
        self
    }
}

impl From<CanonError> for ToolError {
    fn from(e: CanonError) -> Self {
        let t = ToolError::new(e.code).detail(format!("rule: {}", e.rule));
        match e.suggestion {
            Some(s) => t.hint(format!("use `{s}`")),
            None if e.rule == GLOB_NEEDS_NAMESPACE => t.hint(REF_GLOB_HINT),
            None => t,
        }
    }
}

// ---------------------------------------------------------------- repos

/// A repo id (§4.1): must later equal a manifest `repo_id` byte for byte.
/// No case folding, no `.git` stripping.
pub fn repo_id(s: &str) -> Result<&str, CanonError> {
    let bad = |rule| Err(CanonError::new(ErrorCode::InvalidRepo, rule));
    if s.is_empty() {
        return bad("empty");
    }
    if s.len() > MAX_REPO_LEN {
        return bad("too_long");
    }
    if s.bytes().any(is_ctl) {
        return bad("control_char");
    }
    if s.chars().any(char::is_whitespace) {
        return bad("whitespace");
    }
    if s.contains('\\') {
        return bad("backslash");
    }
    if s.starts_with('/') {
        return bad("leading_slash");
    }
    if s.ends_with('/') {
        return bad("trailing_slash");
    }
    for seg in s.split('/') {
        match seg {
            "" => return bad("empty_segment"),
            "." | ".." => return bad("dot_segment"),
            _ => {}
        }
    }
    Ok(s)
}

/// `owner/name` shorthand candidates: the suffix `/owner/name` that a full
/// repo id must end with. `None` unless `s` has exactly two segments.
pub fn repo_shorthand_suffix(canonical: &str) -> Option<String> {
    (canonical.split('/').count() == 2).then(|| format!("/{canonical}"))
}

// ---------------------------------------------------------------- refs

/// A canonical ref argument (§4.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefArg {
    /// A full name under `refs/heads/` or `refs/tags/`.
    Full(String),
    /// A bare name `X`: `refs/heads/X` if visible, else `refs/tags/X` if
    /// visible; both visible is `ambiguous_ref`.
    Bare(String),
    /// `HEAD`: the repo's default branch, if visible.
    Head,
}

impl RefArg {
    /// The full names this argument may resolve to, in preference order.
    pub fn candidates(&self) -> Vec<String> {
        match self {
            RefArg::Full(f) => vec![f.clone()],
            RefArg::Bare(x) => vec![format!("refs/heads/{x}"), format!("refs/tags/{x}")],
            RefArg::Head => Vec::new(),
        }
    }
}

const REF_FORBIDDEN: &[char] = &[' ', '~', '^', ':', '?', '*', '[', '\\'];

/// `git check-ref-format` structure rules on a full name. `allow_star`
/// admits `*` (for globs).
fn check_ref_format(name: &str, allow_star: bool) -> Result<(), &'static str> {
    if name.len() > MAX_REF_LEN {
        return Err("too_long");
    }
    if name.bytes().any(is_ctl) {
        return Err("control_char");
    }
    if name
        .chars()
        .any(|c| REF_FORBIDDEN.contains(&c) && !(allow_star && c == '*'))
    {
        return Err("forbidden_char");
    }
    if name.contains("..") {
        return Err("dot_dot");
    }
    if name.contains("@{") {
        return Err("at_brace");
    }
    if name.ends_with('/') {
        return Err("trailing_slash");
    }
    if name.starts_with('/') {
        return Err("leading_slash");
    }
    if name.ends_with('.') {
        return Err("trailing_dot");
    }
    for c in name.split('/') {
        if c.is_empty() {
            return Err("empty_component");
        }
        if c.starts_with('.') {
            return Err("component_leading_dot");
        }
        if c.ends_with(".lock") {
            return Err("lock_suffix");
        }
    }
    Ok(())
}

/// Split a full name into its namespace prefix and the short name.
fn split_namespace(full: &str) -> Option<(&'static str, &str)> {
    for ns in ["refs/heads/", "refs/tags/"] {
        if let Some(rest) = full.strip_prefix(ns) {
            return Some((ns, rest));
        }
    }
    None
}

/// Canonicalize a ref argument (§4.2).
pub fn ref_arg(s: &str) -> Result<RefArg, CanonError> {
    let bad = |rule| Err(CanonError::new(ErrorCode::InvalidRef, rule));
    if s.is_empty() {
        return bad("empty");
    }
    if s == "HEAD" {
        return Ok(RefArg::Head);
    }
    if s == "@" {
        return Err(CanonError::new(ErrorCode::InvalidRef, "at_alone").suggest(Some("HEAD".into())));
    }
    if s.starts_with('-') {
        return bad("leading_dash");
    }
    let (full, bare) = if s.starts_with("refs/") {
        let Some((_, rest)) = split_namespace(s) else {
            return bad("namespace");
        };
        if rest.is_empty() {
            return bad("empty_name");
        }
        (s.to_string(), None)
    } else if let Some(rest) = s.strip_prefix("heads/") {
        (format!("refs/heads/{rest}"), None)
    } else if let Some(rest) = s.strip_prefix("tags/") {
        (format!("refs/tags/{rest}"), None)
    } else {
        (format!("refs/heads/{s}"), Some(s))
    };
    if let Some((_, short)) = split_namespace(&full) {
        if short.is_empty() {
            return bad("empty_name");
        }
        if short.starts_with('-') {
            return bad("leading_dash");
        }
    }
    if let Err(rule) = check_ref_format(&full, false) {
        return bad(rule);
    }
    // The check ran on `refs/heads/<bare>`; the bare string is what the
    // caller wrote and must itself fit the limit.
    Ok(match bare {
        Some(x) => RefArg::Bare(x.to_string()),
        None => RefArg::Full(full),
    })
}

/// A ref glob from a `refs` list (§4.2): `refs/heads/release/*`,
/// `!refs/tags/*-rc*`. Expands only over visible refs.
#[derive(Debug, Clone)]
pub struct RefGlob {
    /// A leading `!`.
    pub negated: bool,
    /// The caller's pattern, verbatim (what a `skipped[]` entry echoes).
    pub pattern: String,
    rx: Regex,
}

impl RefGlob {
    /// Does `full` (a full ref name) match, ignoring negation?
    pub fn matches(&self, full: &str) -> bool {
        self.rx.is_match(full)
    }
}

impl PartialEq for RefGlob {
    fn eq(&self, o: &Self) -> bool {
        self.negated == o.negated && self.pattern == o.pattern
    }
}

/// Canonicalize a ref glob. `*` stays within one component, `**` crosses
/// components. The literal parts follow the ref-name rules.
pub fn ref_glob(s: &str) -> Result<RefGlob, CanonError> {
    let bad = |rule| Err(CanonError::new(ErrorCode::InvalidRef, rule));
    let (negated, body) = match s.strip_prefix('!') {
        Some(b) => (true, b),
        None => (false, s),
    };
    if body.is_empty() {
        return bad("empty");
    }
    if body.len() > MAX_REF_LEN {
        return bad("too_long");
    }
    let full = if body.starts_with("refs/") {
        body.to_string()
    } else if let Some(rest) = body.strip_prefix("heads/") {
        format!("refs/heads/{rest}")
    } else if let Some(rest) = body.strip_prefix("tags/") {
        format!("refs/tags/{rest}")
    } else {
        return bad(GLOB_NEEDS_NAMESPACE);
    };
    if full != "refs/**" {
        match split_namespace(&full) {
            Some((_, rest)) if !rest.is_empty() => {}
            _ => return bad("namespace"),
        }
    }
    if let Err(rule) = check_ref_format(&full, true) {
        return bad(rule);
    }
    let mut rx = String::from("^");
    let mut it = full.chars().peekable();
    while let Some(c) = it.next() {
        if c == '*' {
            if it.peek() == Some(&'*') {
                while it.peek() == Some(&'*') {
                    it.next();
                }
                rx.push_str(".*");
            } else {
                rx.push_str("[^/]*");
            }
        } else {
            rx.push_str(&regex::escape(c.encode_utf8(&mut [0; 4])));
        }
    }
    rx.push('$');
    let rx = RegexBuilder::new(&rx)
        .dot_matches_new_line(true)
        .build()
        .map_err(|_| CanonError::new(ErrorCode::InvalidRef, "too_complex"))?;
    Ok(RefGlob {
        negated,
        pattern: s.to_string(),
        rx,
    })
}

// ---------------------------------------------------------------- commits

/// A full-length commit id (§4.3), lowercased. Abbreviated ids are refused:
/// prefix ambiguity is an existence oracle.
pub fn commit_id(s: &str) -> Result<String, CanonError> {
    let bad = |rule| Err(CanonError::new(ErrorCode::InvalidCommit, rule));
    if s.is_empty() {
        return bad("empty");
    }
    if !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return bad("not_hex");
    }
    match s.len() {
        40 | 64 => Ok(s.to_ascii_lowercase()),
        n if n < 40 => bad("abbreviated"),
        _ => bad("bad_length"),
    }
}

// ---------------------------------------------------------------- paths

fn rule_error(code: ErrorCode, e: lanternfish_core::glob::RuleError) -> CanonError {
    CanonError::new(code, e.rule).suggest(e.suggestion)
}

fn path_rules(s: &str, code: ErrorCode) -> Result<(), CanonError> {
    lanternfish_core::glob::path_rules(s).map_err(|e| rule_error(code, e))
}

/// A file path relative to the repo root (§4.4). Non-empty.
pub fn path(s: &str) -> Result<&str, CanonError> {
    if s.is_empty() {
        return Err(CanonError::new(ErrorCode::InvalidPath, "empty"));
    }
    path_rules(s, ErrorCode::InvalidPath)?;
    Ok(s)
}

/// A directory path: as [`path`], but `""` is the root.
pub fn dir_path(s: &str) -> Result<&str, CanonError> {
    if s.is_empty() {
        return Ok(s);
    }
    path_rules(s, ErrorCode::InvalidPath)?;
    Ok(s)
}

// ---------------------------------------------------------------- globs

pub use lanternfish_core::glob::PathGlob;

/// Canonicalize and compile a path glob (the core matcher,
/// [`lanternfish_core::glob::path_glob`], with the server's error code).
pub fn path_glob(s: &str) -> Result<PathGlob, CanonError> {
    lanternfish_core::glob::path_glob(s).map_err(|e| rule_error(ErrorCode::InvalidGlob, e))
}

#[cfg(test)]
mod tests;

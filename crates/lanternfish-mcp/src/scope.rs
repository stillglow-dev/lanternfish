//! Search scopes (`repo:`, `file:`, `branch:` and their negations) and
//! argument canonicalization for paths and refs.
//!
//! A scope string is whitespace-separated terms:
//!
//! - `repo:RE` / `-repo:RE`: regex over repo ids (`github.com/spf13/cobra`);
//!   several `repo:` terms are ORed, `-repo:` terms exclude.
//! - `file:RE` / `-file:RE`: regex over the path within the repo; several
//!   `file:` terms are ANDed (Zoekt-style), `-file:` terms exclude.
//! - `branch:NAME`: a ref of the manifest, as a short branch or tag name
//!   (`main`, `v1.2.0`) or a full ref (`refs/tags/v1.2.0`). `branch:*` means
//!   every indexed ref. Several `branch:` terms are ORed. Without one, only
//!   each repo's default branch is searched.
//!
//! Regexes here use the `regex` crate's default (Unicode) syntax; they are
//! filters over identifiers, not content patterns, so D3 does not apply.

use anyhow::{Result, bail};
use lanternfish_core::{Manifest, RefEntry, RepoEntry};
use regex::Regex;

/// A parsed scope.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// `repo:` regexes (ORed). Empty means every repo.
    pub repo: Vec<Regex>,
    /// `-repo:` regexes.
    pub not_repo: Vec<Regex>,
    /// `file:` regexes (ANDed).
    pub file: Vec<Regex>,
    /// `-file:` regexes.
    pub not_file: Vec<Regex>,
    /// `branch:` names. Empty means the default branch; `*` means all refs.
    pub branch: Vec<String>,
}

impl Scope {
    /// Parse a scope string. Unknown `key:` terms and bare words are errors,
    /// so a typo never silently widens or empties a search.
    pub fn parse(s: &str) -> Result<Scope> {
        let mut out = Scope::default();
        for term in s.split_whitespace() {
            let (neg, body) = match term.strip_prefix('-') {
                Some(b) => (true, b),
                None => (false, term),
            };
            let Some((key, val)) = body.split_once(':') else {
                bail!(
                    "scope term {term:?} is not key:value; supported keys are repo:, file:, \
                     branch: (and -repo:, -file:). Put the search text in `pattern`."
                );
            };
            if val.is_empty() {
                bail!("scope term {term:?} has an empty value");
            }
            let re = || Regex::new(val).map_err(|e| anyhow::anyhow!("scope {term:?}: {e}"));
            match (key, neg) {
                ("repo" | "r", false) => out.repo.push(re()?),
                ("repo" | "r", true) => out.not_repo.push(re()?),
                ("file" | "f" | "path", false) => out.file.push(re()?),
                ("file" | "f" | "path", true) => out.not_file.push(re()?),
                ("branch" | "b" | "ref", false) => out.branch.push(val.to_owned()),
                ("branch" | "b" | "ref", true) => {
                    bail!("-branch: is not supported; list the refs you want with branch:")
                }
                _ => bail!(
                    "unknown scope key in {term:?}; supported keys are repo:, file:, branch: \
                     (and -repo:, -file:)"
                ),
            }
        }
        Ok(out)
    }

    /// Whether `repo_id` is in scope.
    pub fn repo_ok(&self, repo_id: &str) -> bool {
        (self.repo.is_empty() || self.repo.iter().any(|r| r.is_match(repo_id)))
            && !self.not_repo.iter().any(|r| r.is_match(repo_id))
    }

    /// Whether `path` is in scope.
    pub fn path_ok(&self, path: &str) -> bool {
        self.file.iter().all(|r| r.is_match(path))
            && !self.not_file.iter().any(|r| r.is_match(path))
    }

    /// Whether every indexed ref is in scope.
    pub fn all_refs(&self) -> bool {
        self.branch.iter().any(|b| b == "*")
    }

    /// Whether ref `full` of `repo` is in scope.
    pub fn ref_ok(&self, repo: &RepoEntry, full: &str) -> bool {
        if self.branch.is_empty() {
            return full == repo.default_branch;
        }
        self.all_refs() || self.branch.iter().any(|b| ref_name_matches(b, full))
    }

    /// The repos of `m` in scope; an error if there are none, so an
    /// over-narrow `repo:` is reported rather than answered with zero hits.
    pub fn repos<'m>(&self, m: &'m Manifest) -> Result<Vec<&'m RepoEntry>> {
        let v: Vec<_> = m
            .repos
            .iter()
            .filter(|r| self.repo_ok(&r.repo_id))
            .collect();
        if v.is_empty() {
            bail!(
                "no repo in the corpus matches the repo: scope; call list_refs with no \
                 arguments to see the repo ids"
            );
        }
        Ok(v)
    }
}

/// Whether a user-supplied ref name denotes the full ref `full`: either the
/// full name itself, or its short form under `refs/heads/` or `refs/tags/`.
pub fn ref_name_matches(given: &str, full: &str) -> bool {
    given == full
        || full.strip_prefix("refs/heads/") == Some(given)
        || full.strip_prefix("refs/tags/") == Some(given)
        || (given.starts_with("heads/") || given.starts_with("tags/"))
            && full.strip_prefix("refs/") == Some(given)
}

/// Short display name of a ref: branches lose `refs/heads/`, tags become
/// `tags/<name>`.
pub fn short_ref(full: &str) -> &str {
    full.strip_prefix("refs/heads/")
        .or_else(|| full.strip_prefix("refs/"))
        .unwrap_or(full)
}

/// Resolve a user-supplied ref of `repo` to its pinned manifest entry.
/// `None` means the default branch. An unknown or ambiguous name is an
/// error that lists the indexed refs (never a silent fallback).
pub fn resolve_ref<'r>(repo: &'r RepoEntry, given: Option<&str>) -> Result<&'r RefEntry> {
    let given = given.map(str::trim).filter(|g| !g.is_empty());
    let hits: Vec<&RefEntry> = match given {
        None => repo
            .refs
            .iter()
            .filter(|r| r.name == repo.default_branch)
            .collect(),
        Some(g) => repo
            .refs
            .iter()
            .filter(|r| ref_name_matches(g, &r.name))
            .collect(),
    };
    match hits.as_slice() {
        [one] => Ok(one),
        [] => bail!(
            "unknown_ref: {} has no indexed ref {:?}; indexed refs: {}",
            repo.repo_id,
            given.unwrap_or(&repo.default_branch),
            repo.refs
                .iter()
                .map(|r| short_ref(&r.name))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        many => bail!(
            "ref {:?} is ambiguous in {}: {}; pass the full ref name",
            given.unwrap_or_default(),
            repo.repo_id,
            many.iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Find a repo by exact id. Accepts a trailing `.git` or `/` and an
/// `https://` prefix, which agents sometimes add; nothing else is guessed.
pub fn find_repo<'m>(m: &'m Manifest, given: &str) -> Result<&'m RepoEntry> {
    let g = given.trim();
    let g = g
        .strip_prefix("https://")
        .or_else(|| g.strip_prefix("http://"))
        .unwrap_or(g);
    let g = g.trim_end_matches('/');
    let g = g.strip_suffix(".git").unwrap_or(g);
    if let Some(r) = m.repo(g) {
        return Ok(r);
    }
    let close: Vec<&str> = m
        .repos
        .iter()
        .map(|r| r.repo_id.as_str())
        .filter(|id| {
            let tail = g.rsplit('/').next().unwrap_or(g);
            !tail.is_empty() && id.to_ascii_lowercase().contains(&tail.to_ascii_lowercase())
        })
        .collect();
    if close.is_empty() {
        bail!("unknown repo {given:?}; call list_refs with no arguments to see the repo ids")
    }
    bail!("unknown repo {given:?}; did you mean: {}", close.join(", "))
}

/// Canonicalize a repo-relative path argument. Rejects (rather than
/// normalizes) anything that is not already canonical: empty, absolute,
/// `.`/`..`/empty segments, a trailing slash, backslashes, NUL or newlines.
pub fn canonical_path(p: &str) -> Result<&str> {
    let bad = |why: &str| -> Result<&str> { bail!("invalid path {p:?}: {why}") };
    if p.is_empty() {
        return bad("empty");
    }
    if p.starts_with('/') {
        return bad("must be relative to the repo root (no leading /)");
    }
    if p.ends_with('/') {
        return bad("trailing /; read_file reads files, not directories");
    }
    if p.contains(['\\', '\0', '\n', '\r']) {
        return bad("contains a backslash, NUL or newline");
    }
    if p.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
        return bad("contains an empty, . or .. segment");
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> RepoEntry {
        let r = |n: &str| RefEntry {
            name: n.into(),
            commit: "c".into(),
            root_tree: "t".into(),
        };
        RepoEntry {
            repo_id: "github.com/spf13/cobra".into(),
            host: "github.com".into(),
            clone_url: String::new(),
            mirror_path: "/nonexistent".into(),
            hash_algo: Default::default(),
            default_branch: "refs/heads/main".into(),
            refs: vec![
                r("refs/heads/main"),
                r("refs/heads/v1"),
                r("refs/tags/v1"),
                r("refs/tags/v1.9.0"),
            ],
        }
    }

    #[test]
    fn parses_terms() {
        let s =
            Scope::parse("repo:cobra -repo:fork file:\\.go$ -file:_test branch:v1.9.0").unwrap();
        assert!(s.repo_ok("github.com/spf13/cobra"));
        assert!(!s.repo_ok("github.com/x/cobra-fork"));
        assert!(!s.repo_ok("github.com/x/y"));
        assert!(s.path_ok("cmd/root.go"));
        assert!(!s.path_ok("cmd/root_test.go"));
        assert!(!s.path_ok("README.md"));
        assert!(s.ref_ok(&repo(), "refs/tags/v1.9.0"));
        assert!(!s.ref_ok(&repo(), "refs/heads/main"));
    }

    #[test]
    fn rejects_bad_terms() {
        assert!(Scope::parse("cobra").is_err());
        assert!(Scope::parse("lang:go").is_err());
        assert!(Scope::parse("repo:").is_err());
        assert!(Scope::parse("repo:(").is_err());
        assert!(Scope::parse("-branch:main").is_err());
        assert!(Scope::parse("").unwrap().repo.is_empty());
    }

    #[test]
    fn default_branch_only_by_default() {
        let s = Scope::parse("").unwrap();
        let r = repo();
        assert!(s.ref_ok(&r, "refs/heads/main"));
        assert!(!s.ref_ok(&r, "refs/tags/v1"));
        let all = Scope::parse("branch:*").unwrap();
        assert!(all.ref_ok(&r, "refs/tags/v1"));
    }

    #[test]
    fn ref_resolution() {
        let r = repo();
        assert_eq!(resolve_ref(&r, None).unwrap().name, "refs/heads/main");
        assert_eq!(
            resolve_ref(&r, Some("main")).unwrap().name,
            "refs/heads/main"
        );
        assert_eq!(
            resolve_ref(&r, Some("refs/tags/v1")).unwrap().name,
            "refs/tags/v1"
        );
        assert_eq!(
            resolve_ref(&r, Some("tags/v1")).unwrap().name,
            "refs/tags/v1"
        );
        assert_eq!(
            resolve_ref(&r, Some("v1.9.0")).unwrap().name,
            "refs/tags/v1.9.0"
        );
        // `v1` is both a branch and a tag.
        let e = resolve_ref(&r, Some("v1")).unwrap_err().to_string();
        assert!(e.contains("ambiguous"), "{e}");
        let e = resolve_ref(&r, Some("master")).unwrap_err().to_string();
        assert!(e.starts_with("unknown_ref"), "{e}");
        assert!(!ref_name_matches("heads/main", "refs/tags/main"));
    }

    #[test]
    fn short_refs() {
        assert_eq!(short_ref("refs/heads/main"), "main");
        assert_eq!(short_ref("refs/tags/v1"), "tags/v1");
    }

    #[test]
    fn path_canonicalization() {
        assert_eq!(canonical_path("src/lib.rs").unwrap(), "src/lib.rs");
        for bad in [
            "",
            "/etc/passwd",
            "a/../b",
            "./a",
            "a//b",
            "a/",
            "..",
            "a\\b",
            "a\0",
            "a/./b",
        ] {
            assert!(canonical_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn repo_lookup() {
        let m = Manifest {
            format_version: 1,
            tier: "t".into(),
            repos: vec![repo()],
        };
        for ok in [
            "github.com/spf13/cobra",
            "https://github.com/spf13/cobra.git",
            "github.com/spf13/cobra/",
        ] {
            assert_eq!(find_repo(&m, ok).unwrap().repo_id, "github.com/spf13/cobra");
        }
        let e = find_repo(&m, "spf13/cobra").unwrap_err().to_string();
        assert!(e.contains("did you mean: github.com/spf13/cobra"), "{e}");
        assert!(Scope::parse("repo:nomatch").unwrap().repos(&m).is_err());
    }
}

//! Ref selection for manifests: a T2-fair-like policy capped for a dev machine.
//!
//! Given every ref of a mirror, keep at most `max` of them:
//! 1. the default branch (always);
//! 2. release/stable branches, newest version first;
//! 3. version tags, newest first;
//!
//! Within each kind, final releases come before pre-releases and real
//! versions before date-like numbers (see [`version_key`]),
//!
//! with ties broken by ref name. Anything else (feature branches, bot
//! branches, non-version tags) is dropped. The result is sorted by name, as
//! the manifest requires. Selection is a pure function of the ref list, so
//! manifests rebuild deterministically.

use std::cmp::Reverse;

use lanternfish_core::RefEntry;

/// How a ref was classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefKind {
    /// The repository's default branch.
    Default,
    /// A release or stable branch.
    ReleaseBranch,
    /// A version tag.
    VersionTag,
    /// Anything else; never selected.
    Other,
}

/// Classify a full ref name.
pub fn classify(name: &str, default_branch: &str) -> RefKind {
    if name == default_branch {
        return RefKind::Default;
    }
    if let Some(b) = name.strip_prefix("refs/heads/") {
        if is_release_branch(b) {
            return RefKind::ReleaseBranch;
        }
    } else if let Some(t) = name.strip_prefix("refs/tags/") {
        if is_version_tag(t) {
            return RefKind::VersionTag;
        }
    }
    RefKind::Other
}

/// Prefixes that mark a release branch (`release-1.2`, `stable/5.0.x`,
/// `maint/v1.7`, `hotfix/10.0.5`, `lts_2024_01_16`, `rel_2_0`, ...).
const RELEASE_PREFIXES: &[&str] = &[
    "release", "releases", "stable", "rel", "branch", "maint", "lts", "hotfix",
];

/// Release/stable branch names. The name must carry a version number so
/// newest-first ordering exists. Accepted shapes:
/// - `<prefix>/<anything>` where the first component starts with a
///   [`RELEASE_PREFIXES`] word: `release/v3.0`, `stable/5.0.x`, `releases/1.10`;
/// - one component starting with a prefix word: `release-1.2`, `rel_2_0`,
///   `lts_2024_01_16`, `branch-3.5`;
/// - `<n>-<m>-stable` (GitLab style);
/// - a bare version: `7.2`, `1.2.x`, `v1.x`;
/// - `<word>-<version>.x` / `<word>_<version>.x`: `tokio-1.38.x`, `okhttp_3.12.x`.
///
/// Namespaced personal or bot branches (`ethomson/v1.8.2`,
/// `dependabot/...`, `build/release-6.1/bump`) are not release branches.
pub fn is_release_branch(b: &str) -> bool {
    let lower = b.to_ascii_lowercase();
    if version_numbers(b).is_empty() {
        return false;
    }
    let first_word = |s: &str| s.split(['-', '_']).next().unwrap_or("").to_string();
    let comps: Vec<&str> = lower.split('/').collect();
    if comps.len() > 1 {
        return RELEASE_PREFIXES.contains(&first_word(comps[0]).as_str());
    }
    if RELEASE_PREFIXES.contains(&first_word(&lower).as_str())
        || lower.ends_with("-stable")
        || is_versionish(&lower)
    {
        return true;
    }
    // `<word><sep><version>.x` with a single alphabetic word.
    lower.ends_with(".x")
        && lower.split_once(['-', '_']).is_some_and(|(word, ver)| {
            !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphabetic()) && is_versionish(ver)
        })
}

/// Version tags: `v1.2.3`, `1.2`, `release-1.2.3`, `go1.21.0`, `7.2.4`,
/// `v1.0.0-rc1`, `foo/v1.2.3` (Go submodule tags).
pub fn is_version_tag(t: &str) -> bool {
    let last = t.rsplit('/').next().unwrap_or(t);
    let lower = last.to_ascii_lowercase();
    let core = lower
        .trim_start_matches("release-")
        .trim_start_matches("release_")
        .trim_start_matches("rel-")
        .trim_start_matches("version-");
    let core = core.trim_start_matches(|c: char| c.is_ascii_alphabetic() || c == '-' || c == '_');
    // Needs at least one digit, starting right after an optional word
    // prefix, e.g. "go1.21", "v2", "curl-8_5_0", "redis-7.2".
    core.starts_with(|c: char| c.is_ascii_digit())
        && (core.contains('.') || core.contains('_') || lower.starts_with('v'))
}

/// `1.2`, `1.2.x`, `v3`, `v1.x`: digits and dots with an optional `v` and
/// `.x`/`.X` suffix.
///
/// A bare number with neither a `v` nor a dot (`3310`) is not versionish:
/// such branches are usually named after issues or PRs.
fn is_versionish(s: &str) -> bool {
    let (v, s) = match s.strip_prefix('v') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let (x, s) = match s.strip_suffix(".x").or_else(|| s.strip_suffix(".X")) {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    !s.is_empty()
        && s.starts_with(|c: char| c.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && (v || x || s.contains('.'))
}

/// The ordering key of a ref's version: the first run of digits joined by
/// `.` or `_` (`release-8.5-20260812` → `[8, 5]`, `lts_2024_07_22` →
/// `[2024, 7, 22]`). Keys whose first number is date-like (≥ 10000, e.g.
/// `release-fts-202602`) rank after every real version.
pub fn version_key(s: &str) -> (bool, Vec<u64>) {
    let Some(start) = s.find(|c: char| c.is_ascii_digit()) else {
        return (true, Vec::new());
    };
    let run: &str = s[start..]
        .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '_'))
        .next()
        .unwrap_or("");
    let key = version_numbers(run);
    (key.first().is_some_and(|&n| n >= 10_000), key)
}

/// Every run of digits in the name, as numbers (capped so long hashes in
/// names do not overflow).
pub fn version_numbers(s: &str) -> Vec<u64> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.get(..18).unwrap_or(p).parse().unwrap_or(u64::MAX))
        .collect()
}

/// Whether a tag looks like a pre-release (`rc`, `alpha`, `beta`, ...).
/// `6.1a1`, `2.0b3` (PEP 440 style) count too.
pub fn is_prerelease(t: &str) -> bool {
    let lower = t.to_ascii_lowercase();
    let words = [
        "rc", "alpha", "beta", "pre", "dev", "preview", "snapshot", "nightly", "-m",
    ];
    let b = lower.as_bytes();
    let pep440 = b
        .windows(3)
        .any(|w| w[0].is_ascii_digit() && (w[1] == b'a' || w[1] == b'b') && w[2].is_ascii_digit());
    pep440 || words.iter().any(|m| lower.contains(m))
}

/// Sort key of a candidate ref: kind, pre-release, date-like, newest
/// version first; ties go by name.
type Rank<'a> = (RefKind, bool, bool, Reverse<Vec<u64>>, &'a RefEntry);

// TODO: T2-fair fills the remaining slots with the most recent other refs;
// this dev-machine policy drops feature branches instead, so repos with few release
// refs stop short of `max` (e.g. 1-2 refs).
/// Select at most `max` refs (see the module docs). The default branch must
/// be present in `refs`; if it is not, no ref is returned.
pub fn select_refs(refs: &[RefEntry], default_branch: &str, max: usize) -> Vec<RefEntry> {
    if max == 0 || !refs.iter().any(|r| r.name == default_branch) {
        return Vec::new();
    }
    let mut ranked: Vec<Rank<'_>> = refs
        .iter()
        .filter_map(|r| {
            let kind = classify(&r.name, default_branch);
            (kind != RefKind::Other).then(|| {
                let short = r
                    .name
                    .strip_prefix("refs/heads/")
                    .or_else(|| r.name.strip_prefix("refs/tags/"))
                    .unwrap_or(&r.name);
                let pre = is_prerelease(short);
                let (datelike, key) = version_key(short);
                (kind, pre, datelike, Reverse(key), r)
            })
        })
        .collect();
    ranked.sort_by(|a, b| {
        (a.0, a.1, a.2, &a.3)
            .cmp(&(b.0, b.1, b.2, &b.3))
            .then_with(|| a.4.name.cmp(&b.4.name))
    });
    let mut out: Vec<RefEntry> = ranked.into_iter().take(max).map(|t| t.4.clone()).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Select at most `max` refs from **every** head and tag (tiers with
/// `all_refs = true`, e.g. the ref-stress tier): the refs [`select_refs`]
/// would rank (default branch, release branches, version tags, newest
/// first) come first, then every other head and tag by name. The default
/// branch must be present, else no ref is returned. Sorted by name.
pub fn select_all_refs(refs: &[RefEntry], default_branch: &str, max: usize) -> Vec<RefEntry> {
    let mut out = select_refs(refs, default_branch, max);
    if out.is_empty() || out.len() >= max {
        return out;
    }
    let taken: std::collections::HashSet<&str> = out.iter().map(|r| r.name.as_str()).collect();
    let mut rest: Vec<&RefEntry> = refs
        .iter()
        .filter(|r| {
            (r.name.starts_with("refs/heads/") || r.name.starts_with("refs/tags/"))
                && !taken.contains(r.name.as_str())
        })
        .collect();
    rest.sort_by(|a, b| a.name.cmp(&b.name));
    let room = max - out.len();
    let extra: Vec<RefEntry> = rest.into_iter().take(room).cloned().collect();
    out.extend(extra);
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(name: &str) -> RefEntry {
        RefEntry {
            name: name.to_string(),
            commit: "0".repeat(40),
            root_tree: "1".repeat(40),
        }
    }

    #[test]
    fn classifies_branches() {
        for b in [
            "release-1.2",
            "release/v3.0",
            "stable/5.0.x",
            "17-0-stable",
            "1.2.x",
            "v1.x",
            "rel-4",
            "branch-3.5",
            "7.2",
            "tokio-1.38.x",
            "okhttp_3.12.x",
            "hotfix/10.0.5",
            "maint/v1.7",
            "lts_2024_01_16",
            "rel_2_0",
            "releases/1.10",
            "release-10.10.z",
        ] {
            assert!(is_release_branch(b), "{b}");
        }
        for b in [
            "main",
            "3310",
            "15673",
            "feature-x",
            "dependabot/npm/foo-1.2.3",
            "fix-123",
            "release",
            "stable",
            "fix-broadcast-channel-1.43.x",
            "ethomson/v1.8.2",
            "build/release-6.1/bump-tikv-version",
            "bak-release-fts-202602",
            "beta-1.96",
        ] {
            assert!(!is_release_branch(b), "{b}");
        }
    }

    #[test]
    fn version_keys_and_prereleases() {
        assert_eq!(
            version_key("release-8.5-20260812-v8.5.3"),
            (false, vec![8, 5])
        );
        assert_eq!(version_key("lts_2024_07_22"), (false, vec![2024, 7, 22]));
        assert_eq!(version_key("release-fts-202602"), (true, vec![202_602]));
        assert_eq!(version_key("okhttp_4.10.x"), (false, vec![4, 10]));
        for t in ["6.1a1", "2.0b3", "v1.0.0-rc1", "9.0-beta.1"] {
            assert!(is_prerelease(t), "{t}");
        }
        for t in ["6.1.1", "v2.34.2", "lts_2024_07_22"] {
            assert!(!is_prerelease(t), "{t}");
        }
        let refs = vec![
            r("refs/heads/master"),
            r("refs/heads/release-fts-202602"),
            r("refs/heads/release-9.0-beta.1"),
            r("refs/heads/release-8.5"),
            r("refs/heads/release-8.5-20260812-v8.5.3"),
            r("refs/heads/release-9.0"),
        ];
        let names: Vec<_> = select_refs(&refs, "refs/heads/master", 4)
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(
            names,
            [
                "refs/heads/master",
                "refs/heads/release-8.5",
                "refs/heads/release-8.5-20260812-v8.5.3",
                "refs/heads/release-9.0",
            ]
        );
    }

    #[test]
    fn classifies_tags() {
        for t in [
            "v1.2.3",
            "1.2",
            "go1.21.0",
            "redis-7.2.4",
            "curl-8_5_0",
            "v2",
            "foo/v1.2.3",
            "v1.0.0-rc1",
        ] {
            assert!(is_version_tag(t), "{t}");
        }
        for t in ["latest", "nightly", "weekly.2011-01-01x", "2"] {
            assert!(!is_version_tag(t), "{t}");
        }
    }

    #[test]
    fn select_all_refs_ranks_first_then_fills_by_name() {
        let refs = vec![
            r("refs/heads/main"),
            r("refs/heads/feature"),
            r("refs/heads/release-1.9"),
            r("refs/tags/v1.9.0"),
            r("refs/tags/latest"),
            r("refs/tags/nightly"),
        ];
        let names = |v: Vec<RefEntry>| v.into_iter().map(|r| r.name).collect::<Vec<_>>();
        // Ranked refs first (main, release-1.9, v1.9.0), then others by name.
        assert_eq!(
            names(select_all_refs(&refs, "refs/heads/main", 4)),
            [
                "refs/heads/feature",
                "refs/heads/main",
                "refs/heads/release-1.9",
                "refs/tags/v1.9.0",
            ]
        );
        assert_eq!(select_all_refs(&refs, "refs/heads/main", 100).len(), 6);
        assert_eq!(
            names(select_all_refs(&refs, "refs/heads/main", 2)),
            names(select_refs(&refs, "refs/heads/main", 2))
        );
        assert!(select_all_refs(&refs, "refs/heads/gone", 4).is_empty());
    }

    #[test]
    fn selects_default_then_releases_then_tags() {
        let refs = vec![
            r("refs/heads/main"),
            r("refs/heads/feature"),
            r("refs/heads/release-1.9"),
            r("refs/heads/release-1.10"),
            r("refs/heads/release-1.2"),
            r("refs/tags/v1.10.0"),
            r("refs/tags/v1.11.0-rc1"),
            r("refs/tags/v1.9.0"),
            r("refs/tags/v1.10.1"),
            r("refs/tags/latest"),
        ];
        let names = |v: Vec<RefEntry>| v.into_iter().map(|r| r.name).collect::<Vec<_>>();
        assert_eq!(
            names(select_refs(&refs, "refs/heads/main", 3)),
            [
                "refs/heads/main",
                "refs/heads/release-1.10",
                "refs/heads/release-1.9"
            ]
        );
        // Final releases rank before pre-releases.
        assert_eq!(
            names(select_refs(&refs, "refs/heads/main", 6)),
            [
                "refs/heads/main",
                "refs/heads/release-1.10",
                "refs/heads/release-1.2",
                "refs/heads/release-1.9",
                "refs/tags/v1.10.0",
                "refs/tags/v1.10.1",
            ]
        );
        assert_eq!(
            names(select_refs(&refs, "refs/heads/main", 1)),
            ["refs/heads/main"]
        );
        assert!(select_refs(&refs, "refs/heads/missing", 8).is_empty());
        // Deterministic regardless of input order.
        let mut rev = refs.clone();
        rev.reverse();
        assert_eq!(
            select_refs(&rev, "refs/heads/main", 8),
            select_refs(&refs, "refs/heads/main", 8)
        );
    }
}

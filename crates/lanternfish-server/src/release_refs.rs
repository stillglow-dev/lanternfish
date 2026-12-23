//! Which branches count as release branches, for the dependency graph.
//!
//! One pure function, [`classify`]: a full ref name, the repository's
//! default branch and a [`NameRule`] in, a [`RefClass`] or nothing out. The
//! default branch is always [`RefClass::Default`]; a tag is nothing. For
//! every other branch the name after `refs/heads/` decides.
//!
//! The built-in rule ignores case (ASCII letters):
//!
//! | Row | Names |
//! |---|---|
//! | never, checked first | starts with `release-please--`; `backport-<number>-to-...` |
//! | exact | `release`, `stable` |
//! | prefix | `release`, `releases`, `rel`, `hotfix`, `support`, `maintenance`, `stable` or `unmaintained`, then `/`, `-` or `_` |
//! | suffix, no `/` in the name | `-stable`, `.x` |
//! | bare version | numbers with at least one dot, `v` allowed: `2.8`, `v0.13` |
//! | numbered branch | `branch-` or `branch_` and a number: `branch_10_2` |
//!
//! Own patterns replace the whole table, the "never" row too.

use lanternfish_core::glob::{PathGlob, RuleError, path_glob};

/// What a ref is to the dependency graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RefClass {
    /// The repository's default branch.
    Default,
    /// A release branch.
    Release,
}

impl RefClass {
    pub fn as_str(self) -> &'static str {
        match self {
            RefClass::Default => "default",
            RefClass::Release => "release",
        }
    }
}

/// The rule for the branches beside the default one.
#[derive(Debug, Clone, PartialEq)]
pub enum NameRule {
    /// The table in the module docs.
    BuiltIn,
    /// Own patterns: path globs over the name after `refs/heads/`, so `*`
    /// stops at a `/` and case counts. None: default branches only.
    Globs(Vec<PathGlob>),
}

/// The version of the built-in table in [`NameRule::key`]. Raise it with
/// any change to the table.
const BUILT_IN_KEY: &str = "built-in-1";

impl NameRule {
    /// The rule of the setting `release_names`: absent is the built-in one.
    /// The error names the pattern that does not compile.
    pub fn from_setting(names: Option<&[String]>) -> Result<NameRule, (String, RuleError)> {
        let Some(names) = names else {
            return Ok(NameRule::BuiltIn);
        };
        names
            .iter()
            .map(|n| path_glob(n).map_err(|e| (n.clone(), e)))
            .collect::<Result<Vec<_>, _>>()
            .map(NameRule::Globs)
    }

    /// A text that is the same exactly when the rule is: what a finished
    /// graph records.
    pub fn key(&self) -> String {
        match self {
            NameRule::BuiltIn => BUILT_IN_KEY.to_string(),
            NameRule::Globs(g) => {
                let names: Vec<&str> = g.iter().map(|g| g.pattern.as_str()).collect();
                format!("globs:{}", serde_json::Value::from(names))
            }
        }
    }
}

/// The class of the ref `name` (a full ref name) in a repository whose
/// default branch is `default_branch` (a full ref name), or `None`.
pub fn classify(name: &str, default_branch: &str, rule: &NameRule) -> Option<RefClass> {
    if name == default_branch {
        return Some(RefClass::Default);
    }
    let branch = name.strip_prefix("refs/heads/")?;
    let release = match rule {
        NameRule::BuiltIn => built_in(&branch.to_ascii_lowercase()),
        NameRule::Globs(g) => g.iter().any(|g| g.matches(branch)),
    };
    release.then_some(RefClass::Release)
}

const PREFIXES: [&str; 8] = [
    "release",
    "releases",
    "rel",
    "hotfix",
    "support",
    "maintenance",
    "stable",
    "unmaintained",
];

/// The built-in table over a lowercased name.
fn built_in(b: &str) -> bool {
    if b.starts_with("release-please--") || is_backport(b) {
        return false;
    }
    let prefixed = || {
        PREFIXES.iter().any(|p| {
            b.strip_prefix(p)
                .is_some_and(|rest| rest.starts_with(['/', '-', '_']))
        })
    };
    let suffixed = || !b.contains('/') && (b.ends_with("-stable") || b.ends_with(".x"));
    let numbered = || {
        b.strip_prefix("branch-")
            .or_else(|| b.strip_prefix("branch_"))
            .is_some_and(|n| n.split(['.', '-', '_']).all(is_number))
    };
    matches!(b, "release" | "stable") || prefixed() || suffixed() || is_version(b) || numbered()
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
}

/// `backport-<number>-to-...`
fn is_backport(b: &str) -> bool {
    b.strip_prefix("backport-")
        .and_then(|r| r.split_once('-'))
        .is_some_and(|(n, rest)| is_number(n) && rest.starts_with("to-"))
}

/// Numbers with at least one dot between them, `v` in front allowed.
fn is_version(b: &str) -> bool {
    let n = b.strip_prefix('v').unwrap_or(b);
    n.contains('.') && n.split('.').all(is_number)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = "refs/heads/main";

    fn built_in(branch: &str) -> Option<RefClass> {
        classify(&format!("refs/heads/{branch}"), MAIN, &NameRule::BuiltIn)
    }

    fn own(names: &[&str]) -> NameRule {
        let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        NameRule::from_setting(Some(&names)).unwrap()
    }

    /// The words are part of what a finished graph records: another word
    /// builds every graph again.
    #[test]
    fn the_words_of_the_classes() {
        assert_eq!(RefClass::Default.as_str(), "default");
        assert_eq!(RefClass::Release.as_str(), "release");
    }

    #[test]
    fn every_row_of_the_built_in_rule() {
        for b in [
            // exact
            "release",
            "stable",
            "Stable",
            // prefix
            "Release/1",
            "release/2026.1",
            "release-1",
            "release_1",
            "releases/1",
            "releases-1",
            "rel/1",
            "rel-1",
            "rel_1",
            "hotfix/login",
            "HOTFIX-1",
            "support/1.x",
            "maintenance_2",
            "stable/2024.1",
            "stable-9",
            "unmaintained/2024.1",
            // suffix
            "3.2.x",
            "v1-stable",
            "V1-Stable",
            "main.X",
            // bare version
            "2.8",
            "v0.13",
            "V0.13",
            "10.0.1",
            // numbered branch
            "branch-3",
            "branch_10_2",
            "branch-10.2",
            "branch-10-2",
            "Branch-2",
        ] {
            assert_eq!(built_in(b), Some(RefClass::Release), "{b}");
        }
    }

    #[test]
    fn what_the_built_in_rule_leaves_out() {
        for b in [
            // never, checked first
            "release-please--branches--main",
            "Release-Please--3.x",
            "backport-131-to-release-3.3.x",
            "backport-131-to-v1-stable",
            "Backport-1-to-3.x",
            // a `/` in the name: the suffix rows do not apply
            "renovate/x-7.x",
            "feature/v1-stable",
            "feature/2.8",
            // no separator, or another word
            "released",
            "release.1",
            "relish/1",
            "stables",
            "prerelease/1",
            "feature/release/1",
            "hotfix",
            "rel",
            // no version
            "2",
            "v2",
            "v",
            "2.",
            ".8",
            "2..8",
            "2.8-rc1",
            "vv2.8",
            "2.8.",
            // no number
            "branch-",
            "branch-x",
            "branch_10_",
            "branch-3-fix",
            "branch3",
            "branch/3",
            "feature/x",
            "develop",
            "",
        ] {
            assert_eq!(built_in(b), None, "{b}");
        }
        // Backport names that are not of the "never" form follow the other
        // rows.
        for b in [
            "backport-x-to-3.x",
            "backport--to-3.x",
            "backport-3.x",
            "backport-1-to.x",
            "backport-1-top.x",
            // Only ASCII letters lose their case: this K is the Kelvin sign.
            "bac\u{212a}port-1-to-3.x",
        ] {
            assert_eq!(built_in(b), Some(RefClass::Release), "{b}");
        }
    }

    #[test]
    fn a_tag_is_nothing_and_a_default_branch_is_always_default() {
        let any = own(&["**"]);
        for rule in [&NameRule::BuiltIn, &any] {
            for n in [
                "refs/tags/2.8",
                "refs/tags/release/1",
                "refs/meta/2.8",
                "2.8",
            ] {
                assert_eq!(classify(n, MAIN, rule), None, "{n}");
            }
        }
        for d in ["release/1", "main", "release-please--x", "feature/x"] {
            let d = format!("refs/heads/{d}");
            for rule in [&NameRule::BuiltIn, &any, &own(&[])] {
                assert_eq!(classify(&d, &d, rule), Some(RefClass::Default), "{d}");
            }
        }
        // Names are compared as they are.
        assert_eq!(classify("refs/heads/Main", MAIN, &NameRule::BuiltIn), None);
    }

    #[test]
    fn own_patterns_replace_the_whole_table() {
        let r = own(&["release/*", "lts-?", "release-please--*"]);
        let is = |b: &str| classify(&format!("refs/heads/{b}"), MAIN, &r);
        for b in ["release/1", "lts-1", "release-please--x"] {
            assert_eq!(is(b), Some(RefClass::Release), "{b}");
        }
        // `*` stops at a `/`, case counts, and no built-in row is left.
        for b in ["release/1/x", "Release/1", "2.8", "stable", "x/release/1"] {
            assert_eq!(is(b), None, "{b}");
        }
        let none = own(&[]);
        for b in ["release/1", "stable", "2.8"] {
            assert_eq!(classify(&format!("refs/heads/{b}"), MAIN, &none), None);
        }
        assert_eq!(classify(MAIN, MAIN, &none), Some(RefClass::Default));
    }

    #[test]
    fn a_bad_pattern_is_named_and_keys_tell_rules_apart() {
        let bad = ["release/*".to_string(), "x[".to_string()];
        let (name, _) = NameRule::from_setting(Some(&bad)).unwrap_err();
        assert_eq!(name, "x[");
        assert_eq!(NameRule::from_setting(None).unwrap(), NameRule::BuiltIn);
        let keys: std::collections::BTreeSet<String> = [
            NameRule::BuiltIn,
            own(&[]),
            own(&["a", "b"]),
            own(&["a\",\"b"]),
            own(&["b"]),
        ]
        .iter()
        .map(NameRule::key)
        .collect();
        assert_eq!(keys.len(), 5, "{keys:?}");
    }
}

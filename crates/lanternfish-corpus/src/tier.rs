//! Curated tier files (`corpus/tiers/<tier>.toml`) and their validation.
//!
//! A tier file has one `[tier]` table and one `[[repo]]` table per repository:
//!
//! ```toml
//! [tier]
//! name = "T0"
//! max_refs = 8
//! target_bytes = 6_000_000_000
//! max_pack_bytes = 1_500_000_000
//! max_blobs = 2_000_000
//!
//! [[repo]]
//! url = "https://github.com/redis/redis.git"
//! lang = "c"
//! license = "RSALv2 OR SSPL-1.0 OR AGPL-3.0-only"
//! strata = ["release-branches", "vendored", "fork-cluster"]
//! cluster = "redis"
//! ```
//!
//! The repo id is `<host>/<path>` derived from the URL with `.git` stripped,
//! and the mirror lives at `mirrors/<host>/<path>.git`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::toml_lite::{self, Table};

/// Strata a repo can be tagged with. Every repo must carry at least one.
pub const STRATA: &[&str] = &[
    "service",
    "library",
    "release-branches",
    "fork-cluster",
    "vendored",
    "off-github",
    "monorepo",
    "generated",
];

/// Languages a repo can be tagged with.
pub const LANGS: &[&str] = &[
    "java",
    "kotlin",
    "csharp",
    "typescript",
    "javascript",
    "go",
    "python",
    "rust",
    "c",
    "cpp",
    "other",
];

/// License strings that mean "not licensed" and are rejected.
const UNLICENSED: &[&str] = &["", "none", "unlicensed", "noassertion", "unknown", "other"];

/// Default number of refs per repo (dev-machine phase, T2-fair-like policy).
pub const DEFAULT_MAX_REFS: usize = 8;
/// Default per-repo pack-size cap.
pub const DEFAULT_MAX_PACK_BYTES: u64 = 1_500_000_000;
/// Default per-repo blob-count cap.
pub const DEFAULT_MAX_BLOBS: u64 = 2_000_000;

/// One repository in a tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSpec {
    /// `<host>/<path>`, e.g. `github.com/golang/go`.
    pub repo_id: String,
    /// The host, e.g. `github.com`.
    pub host: String,
    /// Clone URL (`https://` or `git://`).
    pub url: String,
    /// Primary language (one of [`LANGS`]).
    pub lang: String,
    /// SPDX expression (or a descriptive string for non-SPDX licenses).
    pub license: String,
    /// Strata (each one of [`STRATA`]).
    pub strata: Vec<String>,
    /// Fork cluster name; repos sharing it are one fork network.
    pub cluster: Option<String>,
    /// Override for the default branch (full ref) if the remote HEAD is
    /// wrong or unavailable.
    pub default_branch: Option<String>,
    /// Per-repo pack-size cap override.
    pub max_pack_bytes: Option<u64>,
    /// Per-repo blob-count cap override.
    pub max_blobs: Option<u64>,
    /// Free-form note.
    pub note: Option<String>,
}

impl RepoSpec {
    /// The mirror path relative to the mirrors root: `<host>/<path>.git`.
    ///
    /// Fails unless every component is a plain name that does not start
    /// with `.`, so the path can never leave the root it is joined to
    /// (defence in depth; [`split_url`] already validates host and path).
    pub fn mirror_rel_path(&self) -> Result<PathBuf> {
        let rel = PathBuf::from(format!("{}.git", self.repo_id));
        let safe = !self.repo_id.is_empty()
            && rel.components().all(|c| match c {
                std::path::Component::Normal(n) => !n.to_string_lossy().starts_with('.'),
                _ => false,
            });
        if !safe {
            bail!(
                "repo id {:?} is not a safe relative mirror path",
                self.repo_id
            );
        }
        Ok(rel)
    }

    /// Whether the repo is hosted somewhere other than github.com.
    pub fn off_github(&self) -> bool {
        self.host != "github.com"
    }

    /// The URL scheme (`https` or `git`).
    pub fn scheme(&self) -> &str {
        self.url.split_once("://").map_or("", |(s, _)| s)
    }
}

/// A parsed tier file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierFile {
    /// Tier name, e.g. `T0`.
    pub name: String,
    /// Maximum refs per repo in the manifest.
    pub max_refs: usize,
    /// Select from every head and tag ([`crate::refs::select_all_refs`])
    /// instead of only the default, release and version refs.
    pub all_refs: bool,
    /// Target total mirrored size in bytes (informational, reported).
    pub target_bytes: Option<u64>,
    /// Default per-repo pack-size cap.
    pub max_pack_bytes: u64,
    /// Default per-repo blob-count cap.
    pub max_blobs: u64,
    /// Repositories, sorted by `repo_id`.
    pub repos: Vec<RepoSpec>,
}

impl TierFile {
    /// Load and validate a tier file.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let src = std::fs::read_to_string(path)
            .with_context(|| format!("reading tier file {}", path.display()))?;
        Self::parse(&src).with_context(|| format!("parsing tier file {}", path.display()))
    }

    /// Parse and validate tier-file text.
    pub fn parse(src: &str) -> Result<Self> {
        let doc = toml_lite::parse(src)?;
        if doc.root.keys().next().is_some() {
            bail!("keys before the [tier] table are not allowed");
        }
        for name in doc.tables.keys() {
            if name != "tier" {
                bail!("unknown table [{name}]");
            }
        }
        for name in doc.arrays.keys() {
            if name != "repo" {
                bail!("unknown array of tables [[{name}]]");
            }
        }
        let tier = doc.tables.get("tier").context("missing [tier] table")?;
        check_keys(
            tier,
            &[
                "name",
                "max_refs",
                "target_bytes",
                "max_pack_bytes",
                "max_blobs",
                "all_refs",
            ],
        )?;
        let name = tier
            .str("name")?
            .context("[tier] needs a name")?
            .to_string();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            bail!("bad tier name {name:?}");
        }
        let max_refs = match tier.uint("max_refs")? {
            None => DEFAULT_MAX_REFS,
            Some(0) => bail!("max_refs must be at least 1"),
            Some(n) => usize::try_from(n)?,
        };
        let mut repos = Vec::new();
        for t in doc.arrays.get("repo").map(Vec::as_slice).unwrap_or(&[]) {
            repos.push(parse_repo(t).with_context(|| format!("[[repo]] at line {}", t.line))?);
        }
        repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
        let mut seen = BTreeSet::new();
        for r in &repos {
            if !seen.insert(r.repo_id.to_ascii_lowercase()) {
                bail!("duplicate repo {}", r.repo_id);
            }
        }
        Ok(TierFile {
            name,
            max_refs,
            all_refs: tier.bool("all_refs")?.unwrap_or(false),
            target_bytes: tier.uint("target_bytes")?,
            max_pack_bytes: tier
                .uint("max_pack_bytes")?
                .unwrap_or(DEFAULT_MAX_PACK_BYTES),
            max_blobs: tier.uint("max_blobs")?.unwrap_or(DEFAULT_MAX_BLOBS),
            repos,
        })
    }

    /// Look up a repo by id.
    pub fn repo(&self, repo_id: &str) -> Option<&RepoSpec> {
        self.repos
            .binary_search_by(|r| r.repo_id.as_str().cmp(repo_id))
            .ok()
            .map(|i| &self.repos[i])
    }

    /// The pack-size cap for a repo.
    pub fn pack_cap(&self, r: &RepoSpec) -> u64 {
        r.max_pack_bytes.unwrap_or(self.max_pack_bytes)
    }

    /// The blob-count cap for a repo.
    pub fn blob_cap(&self, r: &RepoSpec) -> u64 {
        r.max_blobs.unwrap_or(self.max_blobs)
    }

    /// Count repos per stratum, language, host and scheme.
    pub fn summary(&self) -> TierSummary {
        let mut s = TierSummary {
            repos: self.repos.len(),
            ..TierSummary::default()
        };
        for r in &self.repos {
            for st in &r.strata {
                *s.strata.entry(st.clone()).or_default() += 1;
            }
            if r.off_github() && !r.strata.iter().any(|s| s == "off-github") {
                *s.strata.entry("off-github".into()).or_default() += 1;
            }
            *s.langs.entry(r.lang.clone()).or_default() += 1;
            *s.hosts.entry(r.host.clone()).or_default() += 1;
            *s.schemes.entry(r.scheme().to_string()).or_default() += 1;
            if let Some(c) = &r.cluster {
                *s.clusters.entry(c.clone()).or_default() += 1;
            }
        }
        s
    }
}

/// Per-dimension repo counts for a tier.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct TierSummary {
    /// Total repos.
    pub repos: usize,
    /// Repos per stratum (off-GitHub repos counted even if untagged).
    pub strata: BTreeMap<String, usize>,
    /// Repos per language.
    pub langs: BTreeMap<String, usize>,
    /// Repos per host.
    pub hosts: BTreeMap<String, usize>,
    /// Repos per URL scheme.
    pub schemes: BTreeMap<String, usize>,
    /// Members per fork cluster.
    pub clusters: BTreeMap<String, usize>,
}

/// Minimum strata a tier must cover, scaled from the T0 requirements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrataRequirements {
    /// Repos tagged `release-branches`.
    pub release_branches: usize,
    /// Fork clusters with an upstream plus at least two forks.
    pub fork_clusters: usize,
    /// Repos tagged `vendored`.
    pub vendored: usize,
    /// Off-GitHub repos.
    pub off_github: usize,
    /// Distinct off-GitHub hosts.
    pub off_github_hosts: usize,
    /// Languages that must each be present.
    pub langs: &'static [&'static str],
}

impl StrataRequirements {
    /// The T0 requirements from the lane brief.
    pub const T0: StrataRequirements = StrataRequirements {
        release_branches: 5,
        fork_clusters: 1,
        vendored: 3,
        off_github: 4,
        off_github_hosts: 3,
        langs: &[
            "java",
            "kotlin",
            "csharp",
            "typescript",
            "go",
            "python",
            "rust",
            "c",
            "cpp",
        ],
    };

    /// Check a tier against these requirements; returns every shortfall.
    pub fn check(&self, tier: &TierFile) -> Vec<String> {
        let s = tier.summary();
        let mut problems = Vec::new();
        let count = |k: &str| s.strata.get(k).copied().unwrap_or(0);
        if count("release-branches") < self.release_branches {
            problems.push(format!(
                "release-branches: {} < {}",
                count("release-branches"),
                self.release_branches
            ));
        }
        let clusters = s.clusters.values().filter(|&&n| n >= 3).count();
        if clusters < self.fork_clusters {
            problems.push(format!(
                "fork clusters with >= 3 members: {clusters} < {}",
                self.fork_clusters
            ));
        }
        if count("vendored") < self.vendored {
            problems.push(format!(
                "vendored: {} < {}",
                count("vendored"),
                self.vendored
            ));
        }
        let off: Vec<_> = tier.repos.iter().filter(|r| r.off_github()).collect();
        if off.len() < self.off_github {
            problems.push(format!(
                "off-github repos: {} < {}",
                off.len(),
                self.off_github
            ));
        }
        let hosts: BTreeSet<_> = off.iter().map(|r| r.host.as_str()).collect();
        if hosts.len() < self.off_github_hosts {
            problems.push(format!(
                "off-github hosts: {} < {}",
                hosts.len(),
                self.off_github_hosts
            ));
        }
        for l in self.langs {
            if !s.langs.contains_key(*l) {
                problems.push(format!("language {l} missing"));
            }
        }
        problems
    }
}

fn check_keys(t: &Table, allowed: &[&str]) -> Result<()> {
    for k in t.keys() {
        if !allowed.contains(&k) {
            bail!("line {}: unknown key `{k}`", t.line);
        }
    }
    Ok(())
}

fn parse_repo(t: &Table) -> Result<RepoSpec> {
    check_keys(
        t,
        &[
            "url",
            "lang",
            "license",
            "strata",
            "cluster",
            "default_branch",
            "max_pack_bytes",
            "max_blobs",
            "note",
        ],
    )?;
    let url = t.str("url")?.context("missing url")?.to_string();
    let (host, path) = split_url(&url)?;
    let lang = t.str("lang")?.context("missing lang")?.to_string();
    if !LANGS.contains(&lang.as_str()) {
        bail!("unknown lang {lang:?} (one of {LANGS:?})");
    }
    let license = t
        .str("license")?
        .context("missing license")?
        .trim()
        .to_string();
    if UNLICENSED.contains(&license.to_ascii_lowercase().as_str()) {
        bail!(
            "{url}: license {license:?} is not an open-source license; unlicensed repos are excluded"
        );
    }
    let strata = t.str_array("strata")?.unwrap_or_default();
    if strata.is_empty() {
        bail!("{url}: at least one stratum is required");
    }
    for s in &strata {
        if !STRATA.contains(&s.as_str()) {
            bail!("{url}: unknown stratum {s:?} (one of {STRATA:?})");
        }
    }
    let cluster = t.str("cluster")?.map(str::to_string);
    if cluster.is_some() != strata.iter().any(|s| s == "fork-cluster") {
        bail!("{url}: `cluster` and the fork-cluster stratum go together");
    }
    let default_branch = t.str("default_branch")?.map(str::to_string);
    if let Some(b) = &default_branch {
        if !b.starts_with("refs/heads/") {
            bail!("{url}: default_branch must be a full refs/heads/ ref");
        }
    }
    Ok(RepoSpec {
        repo_id: format!("{host}/{path}"),
        host,
        url,
        lang,
        license,
        strata,
        cluster,
        default_branch,
        max_pack_bytes: t.uint("max_pack_bytes")?,
        max_blobs: t.uint("max_blobs")?,
        note: t.str("note")?.map(str::to_string),
    })
}

/// Split an allowed clone URL into `(host, path)` with `.git` and slashes
/// stripped. Only `https://` and `git://` are allowed (matching the hardened
/// `protocol.*.allow` policy); credentials, ports, queries and unsafe path
/// components are rejected.
/// A DNS host name: 1-253 bytes of dot-separated labels, each 1-63 bytes of
/// ASCII letters, digits and `-`, not starting or ending with `-`. So no
/// empty label (no leading, trailing or doubled dot) and never `.` or `..`.
fn valid_dns_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

pub fn split_url(url: &str) -> Result<(String, String)> {
    let Some((scheme, rest)) = url.split_once("://") else {
        bail!("{url:?}: not a URL");
    };
    if scheme != "https" && scheme != "git" {
        bail!("{url:?}: scheme {scheme:?} not allowed (https or git only)");
    }
    let (host, path) = rest
        .split_once('/')
        .with_context(|| format!("{url:?}: no path"))?;
    if !valid_dns_host(host) {
        bail!(
            "{url:?}: unsupported host {host:?} (a DNS name: dot-separated labels of \
             [a-z0-9-]; no credentials or ports)"
        );
    }
    let host = host.to_ascii_lowercase();
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if path.is_empty() {
        bail!("{url:?}: empty path");
    }
    for comp in path.split('/') {
        let ok = !comp.is_empty()
            && comp != "."
            && comp != ".."
            && !comp.starts_with('.')
            && comp
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-~+".contains(&b));
        if !ok {
            bail!("{url:?}: unsafe path component {comp:?}");
        }
    }
    Ok((host, path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[tier]
name = "T0"
max_refs = 4
max_blobs = 10

[[repo]]
url = "https://github.com/b/b.git"
lang = "go"
license = "MIT"
strata = ["service"]

[[repo]]
url = "git://git.kernel.org/pub/scm/utils/kernel/kmod/kmod.git"
lang = "c"
license = "LGPL-2.1-or-later"
strata = ["library", "off-github"]
max_blobs = 99
"#;

    #[test]
    fn all_refs_flag() {
        assert!(!TierFile::parse(SAMPLE).unwrap().all_refs);
        let src = SAMPLE.replace("max_refs = 4", "max_refs = 4\nall_refs = true");
        assert!(TierFile::parse(&src).unwrap().all_refs);
        let bad = SAMPLE.replace("max_refs = 4", "max_refs = 4\nall_refs = 1");
        assert!(TierFile::parse(&bad).is_err());
    }

    #[test]
    fn parses_and_sorts() {
        let t = TierFile::parse(SAMPLE).unwrap();
        assert_eq!(t.name, "T0");
        assert_eq!(t.max_refs, 4);
        assert_eq!(t.max_pack_bytes, DEFAULT_MAX_PACK_BYTES);
        let ids: Vec<_> = t.repos.iter().map(|r| r.repo_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "git.kernel.org/pub/scm/utils/kernel/kmod/kmod",
                "github.com/b/b"
            ]
        );
        let kmod = &t.repos[0];
        assert!(kmod.off_github());
        assert_eq!(kmod.scheme(), "git");
        assert_eq!(
            kmod.mirror_rel_path().unwrap(),
            PathBuf::from("git.kernel.org/pub/scm/utils/kernel/kmod/kmod.git")
        );
        assert_eq!(t.blob_cap(kmod), 99);
        assert_eq!(t.blob_cap(&t.repos[1]), 10);
        assert!(t.repo("github.com/b/b").is_some());
        let s = t.summary();
        assert_eq!(s.hosts["git.kernel.org"], 1);
        assert_eq!(s.strata["off-github"], 1);
    }

    #[test]
    fn rejects_bad_urls() {
        for bad in [
            "ssh://github.com/a/b.git",
            "file:///tmp/a.git",
            "http://github.com/a/b.git",
            "https://user:pw@github.com/a/b.git",
            "https://github.com:8443/a/b.git",
            "https://github.com/a/../b.git",
            "https://github.com/a//b.git",
            "https://github.com/.git",
            "https://github.com/a/.hidden",
            "git@github.com:a/b.git",
            "https://../a/b.git",
            "https://../etc/x.git",
            "https://./a/b.git",
            "https://.github.com/a/b.git",
            "https://github.com./a/b.git",
            "https://github..com/a/b.git",
            "https://-github.com/a/b.git",
            "https://github-.com/a/b.git",
            "https:///a/b.git",
        ] {
            assert!(split_url(bad).is_err(), "accepted {bad}");
        }
        assert_eq!(
            split_url("https://go.googlesource.com/sync").unwrap(),
            ("go.googlesource.com".into(), "sync".into())
        );
        assert_eq!(
            split_url("https://Git.Kernel.org/a/b.git").unwrap().0,
            "git.kernel.org"
        );
        let traversal = "[tier]\nname = \"T0\"\n[[repo]]\nurl = \"https://../etc/x.git\"\n\
                         lang = \"go\"\nlicense = \"MIT\"\nstrata = [\"service\"]\n";
        assert!(TierFile::parse(traversal).is_err());
    }

    #[test]
    fn mirror_paths_never_leave_the_root() {
        let t = TierFile::parse(SAMPLE).unwrap();
        let mut spec = t.repos[0].clone();
        assert_eq!(
            spec.mirror_rel_path().unwrap(),
            PathBuf::from("git.kernel.org/pub/scm/utils/kernel/kmod/kmod.git")
        );
        for bad in ["../etc/x", "a/../../b", "/abs/x", "", "a/.hidden", "./a"] {
            spec.repo_id = bad.into();
            assert!(spec.mirror_rel_path().is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_bad_repos() {
        let base =
            "[tier]\nname = \"T0\"\n[[repo]]\nurl = \"https://github.com/a/b\"\nlang = \"go\"\n";
        for extra in [
            "license = \"NOASSERTION\"\nstrata = [\"service\"]\n",
            "license = \"none\"\nstrata = [\"service\"]\n",
            "license = \"MIT\"\nstrata = []\n",
            "license = \"MIT\"\nstrata = [\"bogus\"]\n",
            "license = \"MIT\"\nstrata = [\"fork-cluster\"]\n",
            "license = \"MIT\"\nstrata = [\"service\"]\ncluster = \"x\"\n",
            "license = \"MIT\"\nstrata = [\"service\"]\nwat = 1\n",
            "license = \"MIT\"\nstrata = [\"service\"]\ndefault_branch = \"main\"\n",
        ] {
            assert!(
                TierFile::parse(&format!("{base}{extra}")).is_err(),
                "{extra}"
            );
        }
        let ok = format!("{base}license = \"Unlicense OR MIT\"\nstrata = [\"service\"]\n");
        assert!(TierFile::parse(&ok).is_ok());
        let dup = format!(
            "{ok}[[repo]]\nurl = \"https://github.com/A/B.git\"\nlang = \"go\"\nlicense = \"MIT\"\nstrata = [\"service\"]\n"
        );
        assert!(TierFile::parse(&dup).is_err());
    }

    #[test]
    fn strata_requirements_report_shortfalls() {
        let t = TierFile::parse(SAMPLE).unwrap();
        let problems = StrataRequirements::T0.check(&t);
        assert!(problems.iter().any(|p| p.starts_with("release-branches")));
        assert!(problems.iter().any(|p| p.starts_with("off-github repos")));
        assert!(problems.iter().any(|p| p == "language java missing"));
    }
}

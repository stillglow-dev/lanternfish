//! Corpus manifests (strategy P0.1).
//!
//! A manifest pins a tier of the corpus: for every repository, where its bare
//! mirror lives and which refs (full ref names) resolve to which commit and
//! root tree. Manifests are the only corpus artifact we publish, and every
//! engine and oracle indexes exactly the refs a manifest lists.
//!
//! JSON shape (`format_version` 1):
//!
//! ```json
//! {
//!   "format_version": 1,
//!   "tier": "fixtures",
//!   "repos": [{
//!     "repo_id": "fixtures/alpha",
//!     "host": "fixtures.local",
//!     "clone_url": "file:///…/alpha.git",
//!     "mirror_path": "alpha.git",
//!     "hash_algo": "sha1",
//!     "default_branch": "refs/heads/main",
//!     "refs": [{"name": "refs/heads/main", "commit": "…", "root_tree": "…"}]
//!   }]
//! }
//! ```
//!
//! A relative `mirror_path` is resolved against the directory containing the
//! manifest file by [`Manifest::load`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::blob::HashAlgo;
use crate::error::{Error, Result};

/// Current manifest format version.
pub const MANIFEST_FORMAT_VERSION: u32 = 1;

fn default_format_version() -> u32 {
    MANIFEST_FORMAT_VERSION
}

/// A whole tier: the set of (repo, ref) pairs to index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Format version; currently [`MANIFEST_FORMAT_VERSION`].
    #[serde(default = "default_format_version")]
    pub format_version: u32,
    /// Tier name: `fixtures`, `T0`, `T1`, `T2-fair`, `T2-full`, `T3`, `train`.
    pub tier: String,
    /// Repositories, in a deterministic order (sorted by `repo_id`).
    pub repos: Vec<RepoEntry>,
}

/// One repository in a manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoEntry {
    /// Stable, unique repo identifier, `<host-or-group>/<path>`, e.g.
    /// `github.com/golang/go` or `fixtures/alpha`. This is `Hit::repo`.
    pub repo_id: String,
    /// Code host name, e.g. `github.com`, `gitlab.com`, `fixtures.local`.
    pub host: String,
    /// Where the mirror was fetched from (metadata only; engines never fetch).
    pub clone_url: String,
    /// Bare mirror directory. Relative paths are resolved against the
    /// manifest file's directory on load.
    pub mirror_path: PathBuf,
    /// Object-hash algorithm of the repository.
    #[serde(default)]
    pub hash_algo: HashAlgo,
    /// Full ref name of the default branch, e.g. `refs/heads/main`.
    pub default_branch: String,
    /// Pinned refs, sorted by name.
    pub refs: Vec<RefEntry>,
}

/// One pinned ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefEntry {
    /// Full ref name: `refs/heads/<branch>` or `refs/tags/<tag>`. This is
    /// `Hit::ref_name`.
    pub name: String,
    /// Peeled commit id (annotated tags are peeled to their commit).
    pub commit: String,
    /// Root tree id of that commit. Engines enumerate this tree.
    pub root_tree: String,
}

impl Manifest {
    /// Parse a manifest from JSON. Relative mirror paths are resolved against
    /// `base_dir` when given. The result is validated.
    pub fn from_json_str(json: &str, base_dir: Option<&Path>) -> Result<Self> {
        let mut m: Manifest = serde_json::from_str(json)?;
        if let Some(base) = base_dir {
            for r in &mut m.repos {
                if r.mirror_path.is_relative() {
                    r.mirror_path = base.join(&r.mirror_path);
                }
            }
        }
        m.validate()?;
        Ok(m)
    }

    /// Load and validate a manifest file, resolving relative mirror paths
    /// against the file's directory.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let json = std::fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
        let base = path
            .parent()
            .map(|p| {
                if p.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    p.to_path_buf()
                }
            })
            .unwrap_or_else(|| PathBuf::from("."));
        Self::from_json_str(&json, Some(&base))
    }

    /// Serialize to pretty JSON (stable field order).
    pub fn to_json_string(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)? + "\n")
    }

    /// Validate and write to `path` (pretty JSON). Paths are written as held.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        self.validate()?;
        let path = path.as_ref();
        std::fs::write(path, self.to_json_string()?).map_err(|e| Error::io(path, e))
    }

    /// Check structural invariants: supported version, unique repo ids,
    /// unique full ref names per repo, well-formed object ids, and the
    /// default branch present among the refs (when there are any).
    pub fn validate(&self) -> Result<()> {
        if self.format_version != MANIFEST_FORMAT_VERSION {
            return Err(Error::Invalid(format!(
                "unsupported manifest format_version {}",
                self.format_version
            )));
        }
        let mut ids = HashSet::new();
        for r in &self.repos {
            if r.repo_id.is_empty() || !ids.insert(r.repo_id.as_str()) {
                return Err(Error::Invalid(format!(
                    "empty or duplicate repo_id {:?}",
                    r.repo_id
                )));
            }
            let mut names = HashSet::new();
            for rf in &r.refs {
                if !rf.name.starts_with("refs/heads/") && !rf.name.starts_with("refs/tags/") {
                    return Err(Error::Invalid(format!(
                        "{}: ref {:?} is not under refs/heads/ or refs/tags/",
                        r.repo_id, rf.name
                    )));
                }
                if !names.insert(rf.name.as_str()) {
                    return Err(Error::Invalid(format!(
                        "{}: duplicate ref {:?}",
                        r.repo_id, rf.name
                    )));
                }
                for oid in [&rf.commit, &rf.root_tree] {
                    if oid.len() != r.hash_algo.hex_len()
                        || !oid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    {
                        return Err(Error::Invalid(format!(
                            "{}: ref {:?} has bad object id {oid:?}",
                            r.repo_id, rf.name
                        )));
                    }
                }
            }
            if !r.refs.is_empty() && !names.contains(r.default_branch.as_str()) {
                return Err(Error::Invalid(format!(
                    "{}: default_branch {:?} not among refs",
                    r.repo_id, r.default_branch
                )));
            }
        }
        Ok(())
    }

    /// Look up a repository by id.
    pub fn repo(&self, repo_id: &str) -> Option<&RepoEntry> {
        self.repos.iter().find(|r| r.repo_id == repo_id)
    }

    /// Total number of (repo, ref) pairs.
    pub fn ref_count(&self) -> usize {
        self.repos.iter().map(|r| r.refs.len()).sum()
    }

    /// Sort repos by id and refs by name (the canonical order).
    pub fn sort(&mut self) {
        self.repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
        for r in &mut self.repos {
            r.refs.sort_by(|a, b| a.name.cmp(&b.name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: &str = "1111111111111111111111111111111111111111";
    const T: &str = "2222222222222222222222222222222222222222";

    fn sample() -> String {
        format!(
            r#"{{"tier":"fixtures","repos":[{{"repo_id":"fixtures/a","host":"fixtures.local",
            "clone_url":"file:///x","mirror_path":"a.git","default_branch":"refs/heads/main",
            "refs":[{{"name":"refs/heads/main","commit":"{C}","root_tree":"{T}"}}]}}]}}"#
        )
    }

    #[test]
    fn parse_defaults_and_resolve() {
        let m = Manifest::from_json_str(&sample(), Some(Path::new("/data/fx"))).unwrap();
        assert_eq!(m.format_version, 1);
        assert_eq!(m.repos[0].hash_algo, HashAlgo::Sha1);
        assert_eq!(m.repos[0].mirror_path, Path::new("/data/fx/a.git"));
        assert_eq!(m.ref_count(), 1);
        let again = Manifest::from_json_str(&m.to_json_string().unwrap(), None).unwrap();
        assert_eq!(again, m);
    }

    #[test]
    fn rejects_bad_default_branch() {
        let bad = sample().replace(
            r#""default_branch":"refs/heads/main""#,
            r#""default_branch":"refs/heads/x""#,
        );
        assert!(Manifest::from_json_str(&bad, None).is_err());
    }

    #[test]
    fn rejects_short_ref_names() {
        let bad = sample().replace(r#""name":"refs/heads/main""#, r#""name":"main""#);
        assert!(Manifest::from_json_str(&bad, None).is_err());
    }
}

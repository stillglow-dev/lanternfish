//! The data directory layout. Corpus content never lives in the repo.
//!
//! ```text
//! $LANTERNFISH_DATA (default $HOME/lanternfish-data)
//! ├── fixtures/                       make_fixtures.sh output + fixtures.manifest.json
//! ├── mirrors/<host>/<path>.git       bare mirrors (corpus lane)
//! ├── manifests/<tier>.json           manifests (corpus lane)
//! ├── blobs/<algo>/<aa>/<oid>         materialized unique blobs (oracle lane)
//! ├── indexes/<engine>/<tier>/        Engine::index output, one dir per engine × tier
//! ├── queries/<set>/<split>.jsonl     query sets, split = dev | heldout (queries lane)
//! ├── truth/<tier>/<set>/<engine>/<query-id>.jsonl   oracle hit sets
//! ├── reports/<YYYYMMDD-HHMMSS>-<name>/              harness reports
//! └── tmp/                            scratch
//! ```

use std::path::{Path, PathBuf};

/// Default data root: `$HOME/lanternfish-data`, or `./lanternfish-data` when
/// `$HOME` is unset.
pub fn default_data_root() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("lanternfish-data"))
        .unwrap_or_else(|| PathBuf::from("lanternfish-data"))
}

/// Paths under a data root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataLayout {
    root: PathBuf,
}

impl Default for DataLayout {
    fn default() -> Self {
        Self::from_env()
    }
}

impl DataLayout {
    /// A layout rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        DataLayout { root: root.into() }
    }

    /// `$LANTERNFISH_DATA`, else [`default_data_root`].
    pub fn from_env() -> Self {
        Self::new(
            std::env::var_os("LANTERNFISH_DATA")
                .map(PathBuf::from)
                .unwrap_or_else(default_data_root),
        )
    }

    /// The root.
    pub fn root(&self) -> &Path {
        &self.root
    }
    /// `fixtures/`
    pub fn fixtures(&self) -> PathBuf {
        self.root.join("fixtures")
    }
    /// `fixtures/fixtures.manifest.json`
    pub fn fixtures_manifest(&self) -> PathBuf {
        self.fixtures().join("fixtures.manifest.json")
    }
    /// `mirrors/`
    pub fn mirrors(&self) -> PathBuf {
        self.root.join("mirrors")
    }
    /// `manifests/<tier>.json`
    pub fn manifest(&self, tier: &str) -> PathBuf {
        self.root.join("manifests").join(format!("{tier}.json"))
    }
    /// `blobs/`
    pub fn blobs(&self) -> PathBuf {
        self.root.join("blobs")
    }
    /// `indexes/<engine>/<tier>/`
    pub fn index_dir(&self, engine: &str, tier: &str) -> PathBuf {
        self.root.join("indexes").join(engine).join(tier)
    }
    /// `queries/<set>/<split>.jsonl`
    pub fn queries(&self, set: &str, split: &str) -> PathBuf {
        self.root
            .join("queries")
            .join(set)
            .join(format!("{split}.jsonl"))
    }
    /// `truth/<tier>/<set>/<engine>/`
    pub fn truth_dir(&self, tier: &str, set: &str, engine: &str) -> PathBuf {
        self.root.join("truth").join(tier).join(set).join(engine)
    }
    /// `reports/`
    pub fn reports(&self) -> PathBuf {
        self.root.join("reports")
    }
    /// `tmp/`
    pub fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let l = DataLayout::new("/d");
        assert_eq!(
            l.index_dir("lanternfish", "T1"),
            Path::new("/d/indexes/lanternfish/T1")
        );
        assert_eq!(l.queries("v1", "dev"), Path::new("/d/queries/v1/dev.jsonl"));
        assert_eq!(l.manifest("T0"), Path::new("/d/manifests/T0.json"));
        assert_eq!(
            l.fixtures_manifest(),
            Path::new("/d/fixtures/fixtures.manifest.json")
        );
    }
}

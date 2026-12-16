//! Access to the synthetic fixture corpus and its golden queries, for tests.
//!
//! `fixtures/make_fixtures.sh` builds four bare repos and a manifest;
//! `fixtures/golden.json` holds hand-checked queries with their exhaustive
//! expected hits. Any engine or oracle test can do:
//!
//! ```no_run
//! let dir = tempfile::tempdir().unwrap();
//! let manifest = lanternfish_core::fixtures::build(dir.path()).unwrap();
//! for case in lanternfish_core::fixtures::golden().unwrap() {
//!     // run case.query exhaustively, compare with case.expected_set()
//! }
//! ```

pub mod history;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::hit::{Hit, HitKey, HitSet};
use crate::manifest::Manifest;
use crate::query::Query;

/// The repo's `fixtures/` directory (found relative to this crate, so it
/// works from any worktree).
pub fn fixtures_src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

/// Path of `make_fixtures.sh`.
pub fn script_path() -> PathBuf {
    fixtures_src_dir().join("make_fixtures.sh")
}

/// Path of `golden.json`.
pub fn golden_path() -> PathBuf {
    fixtures_src_dir().join("golden.json")
}

/// Run `make_fixtures.sh` into `out` and load the resulting manifest.
pub fn build(out: &Path) -> Result<Manifest> {
    let status = Command::new("bash")
        .arg(script_path())
        .arg(out)
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| Error::io(script_path(), e))?;
    if !status.success() {
        return Err(Error::Invalid(format!("make_fixtures.sh failed: {status}")));
    }
    Manifest::load(out.join("fixtures.manifest.json"))
}

/// A golden query and its exhaustive truth on the fixture manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldenCase {
    /// The query. If it has a `k`, `expected` is still the exhaustive truth;
    /// check a top-k answer with [`HitSet::check_topk`].
    pub query: Query,
    /// What the case exercises.
    pub note: String,
    /// Every matching line, canonical order.
    pub expected: Vec<HitKey>,
}

impl GoldenCase {
    /// `expected` as a [`HitSet`].
    pub fn expected_set(&self) -> HitSet {
        self.expected.iter().cloned().map(Hit::from).collect()
    }
}

/// Load `fixtures/golden.json`.
pub fn golden() -> Result<Vec<GoldenCase>> {
    let p = golden_path();
    let text = std::fs::read_to_string(&p).map_err(|e| Error::io(&p, e))?;
    Ok(serde_json::from_str(&text)?)
}

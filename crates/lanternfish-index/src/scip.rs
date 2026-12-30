//! Precise navigation data from an index store, bound to one repository and
//! one commit. The interface only: nothing is prepared yet.

use std::ops::Range;

use lanternfish_nav::scip_store::{DirStore, StoreError};

/// A commit's files in a generation, as (path, blob).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    files: Vec<(String, String)>,
}

impl Listing {
    /// The listing of `files`; none when a path is there twice.
    pub fn new(files: impl IntoIterator<Item = (String, String)>) -> Option<Listing> {
        let mut files: Vec<_> = files.into_iter().collect();
        files.sort();
        let once = files.windows(2).all(|w| w[0].0 != w[1].0);
        once.then_some(Listing { files })
    }

    /// The blob at `path`.
    pub fn blob(&self, path: &str) -> Option<&str> {
        let at = self.files.binary_search_by(|f| f.0.as_str().cmp(path));
        at.ok().map(|i| self.files[i].1.as_str())
    }
}

/// The precise data of one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {}

/// What a commit's indexes came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// There is no index for this commit.
    None,
    Prepared(Prepared),
}

/// Why nothing could be said about a commit.
#[derive(Debug)]
pub enum PrepareError {
    Store(StoreError),
    /// A listed blob could not be read.
    Blob(anyhow::Error),
}

/// Prepares commits.
#[derive(Debug, Default)]
pub struct Preparer {}

impl Preparer {
    pub fn new() -> Preparer {
        Preparer::default()
    }

    /// The precise data of `commit` of `repo`.
    pub fn prepare(
        &mut self,
        _store: &DirStore,
        _repo: &str,
        _commit: &str,
        _listing: &Listing,
        _read_blob: impl FnMut(&str) -> anyhow::Result<Vec<u8>>,
    ) -> Result<Outcome, PrepareError> {
        Ok(Outcome::None)
    }
}

/// A definition's place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub path: String,
    pub range: Range<usize>,
}

/// The definitions of what is at `range` of `path`; empty when there is no
/// precise data for it.
pub fn lookup(
    _prepared: &Prepared,
    _repo: &str,
    _commit: &str,
    _listing: &Listing,
    _path: &str,
    _range: Range<usize>,
) -> Vec<Place> {
    Vec::new()
}

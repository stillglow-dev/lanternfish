//! The index store: where SCIP indexes made elsewhere are found.
//!
//! A store is a directory that something outside lanternfish fills (a CI
//! job's copy step, a synced bucket). Its layout is the whole contract:
//!
//! ```text
//! <store>/<repo id>/<commit>/<name>.scip
//! ```
//!
//! `<repo id>` is the repository's id, one directory per `/`-separated
//! part; `<commit>` is the full commit id the index was made from, in
//! lowercase hex; `<name>` is free. Every `.scip` file of a commit is one
//! index (one per language or build target).
//!
//! lanternfish only lists and reads. It never writes to a store and never
//! deletes from it.
//!
//! What a store is trusted for: whoever can write to it decides what the
//! precise tier says about that repository's files. It cannot make
//! lanternfish show content, paths or repositories a caller could not
//! already see; the files are read as hostile bytes ([`crate::scip`]).
//!
//! A commit without a directory has no index, which is the ordinary case
//! and not an error. Anything else that is not as laid out (a symlink, a
//! name that is not UTF-8, too many files, a file over the size limit) is
//! said per file or refuses the listing; it is never skipped in silence.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Most `.scip` files of one commit.
pub const MAX_COMMIT_INDEXES: usize = 64;

/// Why a listing or a read was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The repository id or the commit id cannot name a store directory.
    BadName(&'static str),
    /// The commit's directory holds more than [`MAX_COMMIT_INDEXES`]
    /// indexes.
    TooMany,
    /// The store could not be read (the text is for the operator).
    Io(String),
}

/// Why one file of a commit's directory is not an index to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refused {
    /// A symlink, a directory or another non-regular file named `*.scip`.
    NotAFile,
    /// Over the size limit.
    TooLarge,
    /// A name that is not UTF-8.
    BadName,
}

/// One entry of a commit's directory that ends in `.scip`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreEntry {
    /// The file name, lossy when it is not UTF-8.
    pub name: String,
    /// Its size in bytes (zero when it is not a regular file).
    pub bytes: u64,
    /// Why it is not read; none for an index.
    pub refused: Option<Refused>,
    path: PathBuf,
}

/// A directory store.
#[derive(Debug, Clone)]
pub struct DirStore {
    root: PathBuf,
}

fn io(e: std::io::Error) -> StoreError {
    StoreError::Io(e.to_string())
}

/// Whether `repo` can be laid out as directories: `/`-separated parts,
/// none empty, `.` or `..`, none with a backslash, a NUL or a control
/// character.
fn repo_parts(repo: &str) -> Result<Vec<&str>, StoreError> {
    if repo.is_empty() || repo.len() > 1024 {
        return Err(StoreError::BadName("repo id"));
    }
    let parts: Vec<&str> = repo.split('/').collect();
    let ok = parts.iter().all(|p| {
        !p.is_empty() && *p != "." && *p != ".." && !p.chars().any(|c| c == '\\' || c.is_control())
    });
    if ok {
        Ok(parts)
    } else {
        Err(StoreError::BadName("repo id"))
    }
}

/// A full commit id: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits.
fn commit_ok(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64)
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl DirStore {
    /// A store at `root`. The directory is not touched here.
    pub fn new(root: impl Into<PathBuf>) -> DirStore {
        DirStore { root: root.into() }
    }

    /// The `.scip` entries of `commit` of `repo`, by name. Empty when the
    /// commit (or the repository) has no directory. `max_bytes` is the
    /// largest index that will be read.
    pub fn list(
        &self,
        repo: &str,
        commit: &str,
        max_bytes: u64,
    ) -> Result<Vec<StoreEntry>, StoreError> {
        let parts = repo_parts(repo)?;
        if !commit_ok(commit) {
            return Err(StoreError::BadName("commit id"));
        }
        // Walk down one real directory at a time: a symlink on the way
        // would let a writer of one repository's directory stand in for
        // another's.
        let mut dir = self.root.clone();
        for part in parts.iter().copied().chain([commit]) {
            dir.push(part);
            match fs::symlink_metadata(&dir) {
                Ok(m) if m.file_type().is_dir() => {}
                Ok(_) => return Ok(Vec::new()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(io(e)),
            }
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&dir).map_err(io)? {
            let entry = entry.map_err(io)?;
            let raw = entry.file_name();
            let lossy = raw.to_string_lossy().into_owned();
            if !lossy.ends_with(".scip") {
                continue;
            }
            if out.len() >= MAX_COMMIT_INDEXES {
                return Err(StoreError::TooMany);
            }
            let meta = fs::symlink_metadata(entry.path()).map_err(io)?;
            let (bytes, refused) = if !meta.file_type().is_file() {
                (0, Some(Refused::NotAFile))
            } else if raw.to_str().is_none() {
                (meta.len(), Some(Refused::BadName))
            } else if meta.len() > max_bytes {
                (meta.len(), Some(Refused::TooLarge))
            } else {
                (meta.len(), None)
            };
            out.push(StoreEntry {
                name: lossy,
                bytes,
                refused,
                path: entry.path(),
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// The bytes of an entry that [`DirStore::list`] did not refuse, and
    /// their BLAKE3 hash. A file that grew past `max_bytes` since the
    /// listing is refused, not cut.
    pub fn read(
        &self,
        entry: &StoreEntry,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, [u8; 32]), StoreError> {
        if entry.refused.is_some() || !entry.path.starts_with(&self.root) {
            return Err(StoreError::BadName("entry"));
        }
        let meta = fs::symlink_metadata(&entry.path).map_err(io)?;
        if !meta.file_type().is_file() {
            return Err(StoreError::Io("not a regular file".into()));
        }
        let mut bytes = Vec::new();
        fs::File::open(&entry.path)
            .map_err(io)?
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(io)?;
        if bytes.len() as u64 > max_bytes {
            return Err(StoreError::Io("grew past the size limit".into()));
        }
        let hash = *blake3::hash(&bytes).as_bytes();
        Ok((bytes, hash))
    }

    /// The store's root.
    pub fn root(&self) -> &Path {
        &self.root
    }
}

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
//! and not an error. So has one whose directory, or a directory above it
//! inside the store, is something else in its place, a symlink or a file:
//! it is not followed, and the listing is empty. A store whose own
//! directory is missing is an error ([`StoreError::NoStore`]). In a
//! commit's directory, an entry named `*.scip` that is not an index to
//! read (a symlink, a name that is not UTF-8, a file over the size limit)
//! is said per file, and too many of them refuse the listing.
//!
//! Every directory is opened from the one above it and every file from its
//! directory, by descriptor and without following a link, and what was
//! opened is what is looked at: a writer that swaps a name between two
//! steps gains nothing. The store's own directory is the operator's and
//! may be a link.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{Error, ErrorKind, Read};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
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
    /// The store's own directory does not exist. A commit without an index
    /// is an empty listing; this is a store that is not there.
    NoStore,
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
    /// Where it was listed: the store, the directories under it down to
    /// the commit's, and the name as it is.
    root: PathBuf,
    dirs: Vec<String>,
    file: OsString,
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

/// The result of a system call that answers a negative number on failure,
/// made again for as long as a signal interrupts it.
fn uninterrupted(mut call: impl FnMut() -> libc::c_int) -> std::io::Result<libc::c_int> {
    loop {
        let got = call();
        if got >= 0 {
            return Ok(got);
        }
        let e = Error::last_os_error();
        if e.kind() != ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Open `name` in the open directory `dir`: a link in its place is
/// refused, a FIFO does not hold the caller, and a terminal does not
/// become the program's.
fn open_at(dir: &File, name: &OsStr, flags: libc::c_int) -> std::io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    let flags = flags
        | libc::O_RDONLY
        | libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | libc::O_NOCTTY
        | libc::O_CLOEXEC;
    // SAFETY: `dir` is open and `name` ends in a NUL; the new descriptor is
    // owned by nobody else.
    #[allow(unsafe_code)]
    unsafe {
        let fd = uninterrupted(|| libc::openat(dir.as_raw_fd(), name.as_ptr(), flags))?;
        Ok(File::from_raw_fd(fd))
    }
}

/// The names in the directory `list` that end in `.scip`, no more than
/// `most`. An error is never taken for the end of the list.
fn index_names(list: File, most: usize) -> std::io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    // SAFETY: the stream owns the descriptor that `into_raw_fd` gives up, or
    // it is closed here; it is used by this thread alone and closed once. An
    // entry is read before the next call that may overwrite it, and its name
    // ends in a NUL. errno is this thread's own.
    #[allow(unsafe_code)]
    unsafe {
        let fd = list.into_raw_fd();
        let stream = libc::fdopendir(fd);
        if stream.is_null() {
            let e = Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        let mut end = Ok(());
        while names.len() < most {
            #[cfg(target_os = "linux")]
            let errno = libc::__errno_location();
            #[cfg(not(target_os = "linux"))]
            let errno = libc::__error();
            *errno = 0;
            let entry = libc::readdir(stream);
            if entry.is_null() {
                if *errno != 0 {
                    end = Err(Error::from_raw_os_error(*errno));
                }
                break;
            }
            let name = CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes();
            if name.ends_with(b".scip") {
                names.push(OsStr::from_bytes(name).to_owned());
            }
        }
        libc::closedir(stream);
        end.map(|()| names)
    }
}

/// Whether `name` in the open directory `dir` is a regular file, and its
/// size; none when nothing has that name any more. A link is not followed, and nothing is opened: an index that
/// cannot be read is still listed.
fn look_at(dir: &File, name: &OsStr) -> std::io::Result<Option<(bool, u64)>> {
    let name = CString::new(name.as_bytes())?;
    // SAFETY: `dir` is open, `name` ends in a NUL, and zeros are a `stat`,
    // which the call only writes to.
    #[allow(unsafe_code)]
    let st = unsafe {
        let mut st = std::mem::zeroed::<libc::stat>();
        let nofollow = libc::AT_SYMLINK_NOFOLLOW;
        let looked =
            uninterrupted(|| libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, nofollow));
        match looked {
            Ok(_) => st,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    };
    let file = st.st_mode & libc::S_IFMT == libc::S_IFREG;
    Ok(Some((file, if file { st.st_size as u64 } else { 0 })))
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
        let dirs: Vec<String> = parts
            .into_iter()
            .chain([commit])
            .map(str::to_string)
            .collect();
        let Some(dir) = self.open_dir(&dirs)? else {
            return Ok(Vec::new());
        };
        let list = dir.try_clone().map_err(io)?;
        let names = index_names(list, MAX_COMMIT_INDEXES + 1).map_err(io)?;
        if names.len() > MAX_COMMIT_INDEXES {
            return Err(StoreError::TooMany);
        }
        let mut out = Vec::new();
        for file in names {
            // Deleted since its name was read: no entry of the commit.
            let Some((regular, bytes)) = look_at(&dir, &file).map_err(io)? else {
                continue;
            };
            let refused = if !regular {
                Some(Refused::NotAFile)
            } else if file.to_str().is_none() {
                Some(Refused::BadName)
            } else if bytes > max_bytes {
                Some(Refused::TooLarge)
            } else {
                None
            };
            out.push(StoreEntry {
                name: file.to_string_lossy().into_owned(),
                bytes,
                refused,
                root: self.root.clone(),
                dirs: dirs.clone(),
                file,
            });
        }
        out.sort_by(|a, b| (&a.name, &a.file).cmp(&(&b.name, &b.file)));
        Ok(out)
    }

    /// The directory `dirs` of the store, opened one real directory at a
    /// time: a symlink on the way would let a writer of one repository's
    /// directory stand in for another's. None when a part is missing or
    /// is no directory.
    fn open_dir(&self, dirs: &[String]) -> Result<Option<File>, StoreError> {
        let mut dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
            .open(&self.root)
            .map_err(|e| match e.kind() {
                ErrorKind::NotFound => StoreError::NoStore,
                _ => io(e),
            })?;
        for part in dirs {
            dir = match open_at(&dir, OsStr::new(part), libc::O_DIRECTORY) {
                Ok(d) => d,
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        // A link is one of the last two, by the system.
                        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(io(e)),
            };
        }
        Ok(Some(dir))
    }

    /// The bytes of an entry that [`DirStore::list`] did not refuse, and
    /// their BLAKE3 hash. A file that grew past `max_bytes` since the
    /// listing is refused, not cut.
    pub fn read(
        &self,
        entry: &StoreEntry,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, [u8; 32]), StoreError> {
        if entry.refused.is_some() || entry.root != self.root {
            return Err(StoreError::BadName("entry"));
        }
        let Some(dir) = self.open_dir(&entry.dirs)? else {
            return Err(StoreError::Io("the commit's directory is gone".into()));
        };
        let file = open_at(&dir, &entry.file, 0).map_err(io)?;
        // Of what was opened, not of what the name is by now.
        if !file.metadata().map_err(io)?.file_type().is_file() {
            return Err(StoreError::Io("not a regular file".into()));
        }
        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_deleted_after_the_listing_is_nothing_and_no_failure() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.scip"), b"abc").unwrap();
        let dir = File::open(tmp.path()).unwrap();
        let look = |name: &str| look_at(&dir, OsStr::new(name)).unwrap();
        assert_eq!(look("a.scip"), Some((true, 3)));
        assert_eq!(look("gone.scip"), None);
        // Another failure is still one.
        let file = File::open(tmp.path().join("a.scip")).unwrap();
        assert!(look_at(&file, OsStr::new("b.scip")).is_err());
    }

    #[test]
    fn an_interrupted_call_is_made_again() {
        let set_errno = |e: libc::c_int| {
            // SAFETY: errno is this thread's own.
            #[allow(unsafe_code)]
            unsafe {
                #[cfg(target_os = "linux")]
                let errno = libc::__errno_location();
                #[cfg(not(target_os = "linux"))]
                let errno = libc::__error();
                *errno = e;
            }
        };
        let mut left = 3;
        let got = uninterrupted(|| {
            if left == 0 {
                return 7;
            }
            left -= 1;
            set_errno(libc::EINTR);
            -1
        });
        assert_eq!((got.unwrap(), left), (7, 0));
        let e = uninterrupted(|| {
            set_errno(libc::EACCES);
            -1
        });
        assert_eq!(e.unwrap_err().raw_os_error(), Some(libc::EACCES));
    }
}

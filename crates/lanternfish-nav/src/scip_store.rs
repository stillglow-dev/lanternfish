//! The index store: where SCIP indexes made elsewhere are found.
//!
//! A store is a directory that something outside lanternfish fills (a CI
//! job's copy step, a synced bucket). Its layout is the whole contract:
//!
//! ```text
//! <store>/.lanternfish-store                  written once by the operator
//! <store>/<repo id>/<commit>/<name>.scip      one index each
//! <store>/<repo id>/<commit>/index.json       written last
//! ```
//!
//! `<repo id>` is the repository's id as one directory name: `%` is written
//! `%25` and `/` is written `%2F`. Were it one directory per part, whoever
//! writes for `a` would also own `a/b`. `<commit>` is the full commit id the
//! indexes were made from, in lowercase hex. The manifest names every index:
//!
//! ```json
//! {"format": 1, "repo": "<repo id>", "commit": "<commit>",
//!  "indexes": [{"name": "go.scip", "bytes": 123, "sha256": "<hex>",
//!               "root": "services/api"}]}
//! ```
//!
//! Each is an object with exactly these fields: one that is unknown, missing
//! or there twice makes the manifest a bad one.
//!
//! `root` is the directory of the repository the index was made in, empty
//! for its top. It is never used as a path of this machine.
//!
//! lanternfish only lists and reads. It never writes to a store and never
//! deletes from it.
//!
//! What a store is trusted for: whoever can write a commit's directory
//! decides what the precise tier says about that commit's files, and what is
//! there is disclosed to every reader of the commit, as a checked-in file
//! would be. It cannot make lanternfish show content, paths or repositories
//! a caller could not already see; the files are read as hostile bytes
//! ([`crate::scip`]).
//!
//! # What is said
//!
//! - The store has no marker, or is not there: [`StoreError::Unavailable`].
//!   A bucket that is not mounted looks like an empty directory, and must
//!   not look like a store without indexes.
//! - The commit has no directory: [`Found::None`], the ordinary case. So has
//!   one whose directory, or its repository's, is something else in its
//!   place, a symlink or a file: it is not followed.
//! - The directory is there and is not (yet) what its manifest says:
//!   [`Found::Waiting`] with the reason. Nothing of it is used.
//! - Otherwise [`Found::Ready`]. The sizes agree by then; that the bytes do
//!   is for whoever reads them to check, against [`ListedIndex::sha256`].
//!
//! Every directory is opened from the one above it and every file from its
//! directory, by descriptor and without following a link, and what was
//! opened is what is looked at: a writer that swaps a name between two
//! steps gains nothing. A file is opened by the name the directory's listing
//! gave, never by the manifest's. The store's own directory is the
//! operator's and may be a link.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{Error, ErrorKind, Read};
use std::marker::PhantomData;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{Deserializer, MapAccess, Visitor};

/// The file that says a directory is a store.
pub const MARKER: &str = ".lanternfish-store";
/// The manifest of a commit's directory.
pub const MANIFEST: &str = "index.json";
/// Most indexes of one commit.
pub const MAX_COMMIT_INDEXES: usize = 64;
/// Most entries, of any name, of one commit's directory.
pub const MAX_COMMIT_ENTRIES: usize = 4096;
/// Most bytes of a manifest.
pub const MAX_MANIFEST_BYTES: u64 = 1 << 20;
/// Most bytes of an index's root.
pub const MAX_ROOT_BYTES: usize = 4096;
/// Most bytes of a directory or file name.
const MAX_NAME_BYTES: usize = 255;
/// The manifest format read.
const FORMAT: u64 = 1;

/// Why a store or a commit could not be looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The repository id or the commit id cannot name a store directory.
    BadName(&'static str),
    /// The repository id, encoded, is over 255 bytes: no directory can have
    /// that name.
    NameTooLong,
    /// The store's directory does not exist or has no marker.
    Unavailable,
    /// The store could not be read (the text is for the operator).
    Io(String),
}

/// Why nothing of a commit's directory is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Wait {
    /// No manifest: it is written last.
    NoManifest,
    /// A manifest that breaks a rule (the text says which).
    BadManifest(&'static str),
    /// A listed file is missing, is no regular file, or has another size or
    /// hash.
    NotWhole,
    /// A `.scip` file the manifest does not list.
    Unlisted,
    /// More than [`MAX_COMMIT_ENTRIES`] entries.
    TooManyEntries,
}

/// One index of a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedIndex {
    pub name: String,
    pub bytes: u64,
    pub sha256: [u8; 32],
    /// Canonical and relative; empty for the repository's top.
    pub root: String,
}

/// A commit's directory that agrees with its manifest, held open.
#[derive(Debug)]
pub struct Commit {
    dir: File,
    /// By name, each with the name its directory gave.
    indexes: Vec<(ListedIndex, OsString)>,
}

/// What a store has for a commit.
#[derive(Debug)]
pub enum Found {
    /// No directory: no index.
    None,
    Waiting(Wait),
    Ready(Commit),
}

/// A directory store.
#[derive(Debug, Clone)]
pub struct DirStore {
    root: PathBuf,
}

fn io(e: std::io::Error) -> StoreError {
    StoreError::Io(e.to_string())
}

/// The one directory name of `repo`. Its `/`-separated parts are none empty,
/// `.` or `..`, and none has a backslash, a NUL or a control character.
fn repo_dir(repo: &str) -> Result<String, StoreError> {
    let ok = repo.split('/').all(|p| {
        !p.is_empty() && p != "." && p != ".." && !p.chars().any(|c| c == '\\' || c.is_control())
    });
    if !ok {
        return Err(StoreError::BadName("repo id"));
    }
    let name = repo.replace('%', "%25").replace('/', "%2F");
    if name.len() > MAX_NAME_BYTES {
        return Err(StoreError::NameTooLong);
    }
    Ok(name)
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

/// The names in the directory `list`, no more than `most`. An error is never
/// taken for the end of the list.
fn names_in(list: File, most: usize) -> std::io::Result<Vec<OsString>> {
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
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(name).to_owned());
            }
        }
        libc::closedir(stream);
        end.map(|()| names)
    }
}

/// Whether `name` in the open directory `dir` is a regular file, and its
/// size; none when nothing has that name (any more). A link is not followed
/// and nothing is opened.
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

/// The bytes of the regular file `name` of `dir`; none when that is no
/// regular file (any more) or holds more than `most` bytes.
fn read_file(dir: &File, name: &OsStr, most: u64) -> std::io::Result<Option<Vec<u8>>> {
    let file = match open_at(dir, name, 0) {
        Ok(f) => f,
        // Gone, or a link.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ELOOP)) => {
            return Ok(None);
        }
        // What cannot be opened at all, as a socket, is known by its type:
        // the error for it is another on each system.
        Err(e) => {
            return match look_at(dir, name) {
                Ok(None | Some((false, _))) => Ok(None),
                _ => Err(e),
            };
        }
    };
    // Of what was opened, not of what the name is by now.
    if !file.metadata()?.file_type().is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(most.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= most).then_some(bytes))
}

// ---------------------------------------------------------------- manifest

/// A `T` written as a JSON object. serde also takes a struct from an array of
/// its values in order; a manifest names each.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Object<T>, D::Error> {
        struct Fields<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Fields<T> {
            type Value = Object<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Object<T>, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }
        d.deserialize_map(Fields(PhantomData))
    }
}

// An unknown field is refused, and so is a field written twice.

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    format: u64,
    repo: String,
    commit: String,
    indexes: Vec<Object<RawIndex>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIndex {
    name: String,
    bytes: u64,
    sha256: String,
    root: String,
}

fn name_ok(name: &str) -> bool {
    name.ends_with(".scip")
        && name.len() <= MAX_NAME_BYTES
        && !name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_control())
}

fn root_ok(root: &str) -> bool {
    root.is_empty()
        || root.len() <= MAX_ROOT_BYTES
            && !root.chars().any(char::is_control)
            && root
                .split('/')
                .all(|p| !p.is_empty() && p != "." && p != "..")
}

/// 64 lowercase hex digits.
fn sha256_of(hex: &str) -> Option<[u8; 32]> {
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    if hex.len() != 64 {
        return None;
    }
    for (o, pair) in out.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        *o = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(out)
}

/// The indexes `bytes` lists for `commit` of `repo`, by name; the rule it
/// breaks when it is no such manifest.
fn manifest(bytes: &[u8], repo: &str, commit: &str) -> Result<Vec<ListedIndex>, &'static str> {
    let raw: Object<RawManifest> = serde_json::from_slice(bytes).map_err(|_| "not a manifest")?;
    let raw = raw.0;
    if raw.format != FORMAT {
        return Err("format");
    }
    if raw.repo != repo {
        return Err("another repository");
    }
    if raw.commit != commit {
        return Err("another commit");
    }
    if raw.indexes.len() > MAX_COMMIT_INDEXES {
        return Err("too many indexes");
    }
    let mut out = Vec::with_capacity(raw.indexes.len());
    for Object(i) in raw.indexes {
        if !name_ok(&i.name) {
            return Err("index name");
        }
        if !root_ok(&i.root) {
            return Err("root");
        }
        out.push(ListedIndex {
            sha256: sha256_of(&i.sha256).ok_or("sha256")?,
            name: i.name,
            bytes: i.bytes,
            root: i.root,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    if out.windows(2).any(|w| w[0].name == w[1].name) {
        return Err("a name twice");
    }
    Ok(out)
}

impl Commit {
    /// The indexes the manifest lists, by name.
    pub fn indexes(&self) -> impl Iterator<Item = &ListedIndex> {
        self.indexes.iter().map(|(i, _)| i)
    }

    /// The bytes of the index `name`, read once. None when the file is not
    /// the regular file of the listed size any more: the commit waits. Their
    /// hash is the caller's to check. The caller also bounds
    /// [`ListedIndex::bytes`] first: that much is held in memory.
    pub fn read(&self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let (index, file) = self
            .indexes
            .iter()
            .find(|(i, _)| i.name == name)
            .ok_or(StoreError::BadName("index name"))?;
        let bytes = read_file(&self.dir, file, index.bytes).map_err(io)?;
        Ok(bytes.filter(|b| b.len() as u64 == index.bytes))
    }
}

impl DirStore {
    /// A store at `root`. The directory is not touched here.
    pub fn new(root: impl Into<PathBuf>) -> DirStore {
        DirStore { root: root.into() }
    }

    /// What the store has for `commit` of `repo`.
    pub fn commit(&self, repo: &str, commit: &str) -> Result<Found, StoreError> {
        let repo_dir = repo_dir(repo)?;
        if !commit_ok(commit) {
            return Err(StoreError::BadName("commit id"));
        }
        let Some(dir) = self.open_dir(&[&repo_dir, commit])? else {
            return Ok(Found::None);
        };
        let list = dir.try_clone().map_err(io)?;
        let names = names_in(list, MAX_COMMIT_ENTRIES + 1).map_err(io)?;
        if names.len() > MAX_COMMIT_ENTRIES {
            return Ok(Found::Waiting(Wait::TooManyEntries));
        }
        if !names.iter().any(|n| n == MANIFEST) {
            return Ok(Found::Waiting(Wait::NoManifest));
        }
        let bytes = read_file(&dir, OsStr::new(MANIFEST), MAX_MANIFEST_BYTES).map_err(io)?;
        let listed = match bytes
            .ok_or("no regular file, or too large")
            .and_then(|b| manifest(&b, repo, commit))
        {
            Ok(l) => l,
            Err(rule) => return Ok(Found::Waiting(Wait::BadManifest(rule))),
        };
        // A name that is not UTF-8 is no listed one.
        let is_listed = |n: &OsString| {
            n.to_str()
                .is_some_and(|n| listed.binary_search_by(|i| i.name.as_str().cmp(n)).is_ok())
        };
        if names
            .iter()
            .any(|n| n.as_bytes().ends_with(b".scip") && !is_listed(n))
        {
            return Ok(Found::Waiting(Wait::Unlisted));
        }
        let mut indexes = Vec::with_capacity(listed.len());
        for index in listed {
            let Some(file) = names.iter().find(|n| **n == *index.name) else {
                return Ok(Found::Waiting(Wait::NotWhole));
            };
            if look_at(&dir, file).map_err(io)? != Some((true, index.bytes)) {
                return Ok(Found::Waiting(Wait::NotWhole));
            }
            indexes.push((index, file.clone()));
        }
        Ok(Found::Ready(Commit { dir, indexes }))
    }

    /// The directory `dirs` of the store, opened one real directory at a
    /// time: a symlink on the way would let a writer of one repository's
    /// directory stand in for another's. None when a part is missing or
    /// is no directory. The marker is looked for in the directory opened.
    fn open_dir(&self, dirs: &[&str]) -> Result<Option<File>, StoreError> {
        let mut dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
            .open(&self.root)
            .map_err(|e| match e.kind() {
                ErrorKind::NotFound => StoreError::Unavailable,
                _ => io(e),
            })?;
        let marker = look_at(&dir, OsStr::new(MARKER)).map_err(io)?;
        if !matches!(marker, Some((true, _))) {
            return Err(StoreError::Unavailable);
        }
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

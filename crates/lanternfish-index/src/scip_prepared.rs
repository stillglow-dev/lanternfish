//! The prepared file: what [`Preparer::prepare`](super::Preparer::prepare)
//! keeps for one commit, on disk, and a bounded reader of it.
//!
//! [`Prepared::write_file`] writes it and [`PreparedFile`] reads it. The
//! [`table`](super::table) names these files, and a table that is open is the
//! only way to one: nothing public opens a file or answers from it, so that a
//! file which no table names any more says nothing. [`publish`](super::publish)
//! puts them where a table finds them.
//!
//! ```compile_fail,E0624
//! use lanternfish_index::scip::prepared::PreparedFile;
//! let file = PreparedFile::open(std::path::Path::new("f"), &[0; 32]);
//! ```
//!
//! ```compile_fail,E0603
//! use lanternfish_index::scip::prepared::lookup_in;
//! ```
//!
//! **One file is one result of `prepare`**: one [`Prepared`], which is one
//! commit of one repository in one listing, with all of the indexes that the
//! store has for that commit and that were used. Results of two calls are
//! never put into one file, and one result is never spread over two.
//!
//! ```text
//! 0    magic       [u8; 8] = b"LNFSPRP1"
//! 8    format      u32     = 3
//! 12   entries     u32     how many directory entries
//! 16   scheme      [u8; 32]
//! 48   binding     [u8; 32]
//! 80   entries_at  u64     = lists_at + 40 * lists
//! 88   paths_at    u64     = entries_at + 92 * entries
//! 96   file_len    u64
//! 104  places_at   u64
//! 112  lists_at    u64
//! 120  lists       u32     how many place lists
//! 124  dropped     u32     how many dropped paths
//! 128  records     back to back, up to places_at
//!      places      12 bytes each, up to lists_at
//!      lists       lists x 40 bytes
//!      entries     entries x 92 bytes
//!      paths       back to back, up to file_len - 32 * dropped
//!      dropped     dropped x path hash [u8; 32]
//! ```
//!
//! All integers are little-endian, all paths UTF-8, and the lengths of
//! records and paths are u32. The lists, the entries, the paths and the
//! dropped paths are the **directory**. The entries and the paths are strictly increasing by path.
//! One entry:
//!
//! ```text
//! 0    path_at     u64     from paths_at
//! 8    path_len    u32
//! 12   record_at   u64
//! 20   record_len  u32     0: not stored (see "A record over the cap")
//! 24   key kind    u8      1: SHA-1, 2: SHA-256
//! 25   zero        [u8; 3]
//! 28   key         [u8; 32]  a SHA-1 id is followed by zeros
//! 60   hash        [u8; 32]  of the record; zeros when it is not stored
//! ```
//!
//! One record, of one file:
//!
//! ```text
//! path_len u32, path, key kind u8, key [u8; 32], digest [u8; 32],
//! rows u32,
//! rows    x { start u32, len u32, list u32, definition u8 }
//! ```
//!
//! `digest` is the BLAKE3 of the bytes that the file was bound to. A row is
//! a range of the file and the number of a place list, which is the row's
//! label; a range has a row for each different label that any of the commit's
//! indexes gives it, so that what they come to is decided when it is asked,
//! by the one function that decides for memory too. The rows are strictly
//! increasing.
//!
//! # The place lists
//!
//! What symbols are defined by is stored once, however many symbols and
//! files share it, so a file is no larger than its symbols, their places and
//! its rows together. One place, and one list:
//!
//! ```text
//! entry u32, start u32, len u32       a range of a directory entry's file
//!
//! 0    first       u32     its first place, counted from places_at
//! 4    count       u32     1 to MAX_PLACES + 1
//! 8    hash        [u8; 32]  of its places' bytes
//! ```
//!
//! The lists are back to back and all different. One of [`MAX_PLACES`] + 1 is
//! that of a symbol with more than [`MAX_PLACES`]: it is the first that many
//! of them, which is what it takes to say so, and each is looked for in the
//! caller's listing before it is said. Those come first, and lists are
//! otherwise in order of their hashes: the order says nothing that the
//! places do not. Only lists that a stored record refers to are there.
//!
//! # The name
//!
//! A file is named by a hash of its content: BLAKE3, in a domain of its own,
//! over the header and the BLAKE3 of the lists, of the entries, of the paths
//! and of the dropped paths. The lists and the entries hold the BLAKE3 of every list's places and
//! of every record, so the name fixes every byte of the file. It is not the hash of the bytes in a row, so that opening a
//! file can check its name by reading the directory only. One damaged
//! record is found when it is read and costs its own path only; one damaged
//! place list, the ranges that refer to it.
//!
//! # What it holds, and what it does not
//!
//! - `scheme` is a hash of this format's version, the rules of binding and
//!   the limits here. A file of another scheme is refused.
//! - `binding` is a hash of the repository id, the commit id and the
//!   listing's identity. Without it a file could answer for a fork or for a
//!   new commit with the same tree. It is one hash and none of the three as
//!   text, and each is known to whoever may ask.
//! - Per file that an index bound: its path, blob key and digest, its labelled
//!   ranges, and the place lists they refer to. All of these files are in the
//!   commit's listing.
//!
//! There is no document number of the engine's, so a compaction need not
//! rewrite a file. Nor is there anything of the indexes themselves: not
//! their hashes, names, roots, tools or number, no symbol or package name,
//! and nothing of what was refused, dropped or not kept, nor how much of it
//! there was. Who can see only a file's name would learn from it that one of
//! those had changed.
//!
//! The bytes are a function of the binding and the kept data alone. Indexes
//! that say the same count once, and nothing is in the order of an index.
//!
//! # A record over the cap
//!
//! A record over [`MAX_RECORD_BYTES`] is not stored. The file's labels are
//! lost then, and [`Written::not_stored`] counts it. Its entry stays: places
//! in it are places of other files' labels.
//!
//! The hash of its path is in the list of **dropped paths**, strictly
//! increasing, which is exactly that of the entries without a record; opening
//! a file checks that. A path that any file of a commit dropped has no label
//! from any of them: another file cannot know what the lost record said, and
//! it may have disagreed. Entries are of the commit's listing alone, so this
//! list is too, and says nothing of a file that the listing withholds.
//!
//! # Reading
//!
//! A file is input like any other: a wrong size, offset, length, order or
//! hash is an error and never a panic, and every read is checked against the
//! size the file had when it was opened. Opening reads the directory once,
//! through buffers. A lookup holds one record, then no more than two place
//! lists, a few paths and its answer. A file that is changed in place after it was opened can give
//! [`RecordError::Bad`] or, if both a record and its entry are rewritten,
//! other places: nothing here writes to a file under its final name.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lanternfish_core::{BlobKey, HashAlgo};
use lanternfish_nav::scip_store::MAX_ROOT_BYTES;

use super::{BoundFile, MAX_PLACES, Prepared, SCHEME, Said, Source, View, told};
#[cfg(any(test, feature = "test-seams"))]
use super::{Label, decide};
use crate::snapshot::fsync;
use crate::update::{test_fault, test_io_fault};

/// Most bytes of one record.
pub const MAX_RECORD_BYTES: usize = 4 << 20;
/// Most bytes of a prepared file. A starting value: nothing was measured on
/// real indexes for it yet.
pub const MAX_FILE_BYTES: u64 = 1 << 30;
/// Most bytes of a path: an index's root, a `/` and a document's path.
pub const MAX_PATH_BYTES: usize = MAX_ROOT_BYTES + 1 + 4096;
/// Most dropped paths of a file. More than a commit can have: the rows of
/// each take over 5 MB of [`MAX_COMMIT_BYTES`](super::MAX_COMMIT_BYTES).
pub const MAX_DROPPED: usize = 1024;
/// What the name of a file that is being written begins with: see
/// [`is_temp`].
const TMP_PREFIX: &str = ".lanternfish-tmp-";
/// How many hex digits it ends with.
const TMP_DIGITS: usize = 16;

/// What a prepared file begins with, and its name's extension. `LNFSSCP1` and
/// `.lfscip` are those of the [`table`](super::table).
const MAGIC: [u8; 8] = *b"LNFSPRP1";
pub(super) const EXTENSION: &str = "lfprep";
pub(super) const FORMAT: u32 = 3;
const HEADER_LEN: usize = 128;
const ENTRY_LEN: usize = 92;
/// A record's bytes besides its path and rows.
const RECORD_FIXED: usize = 4 + 1 + 32 + 32 + 4;
const ROW_LEN: usize = 13;
const LIST_LEN: usize = 40;
const PLACE_LEN: usize = 12;
const DROPPED_LEN: usize = 32;
/// Bytes read at once while the directory is checked, of each of its
/// parts.
pub(super) const BUFFER: usize = 64 << 10;

pub(super) fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

pub(super) fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

pub(super) fn hash_at(b: &[u8], at: usize) -> [u8; 32] {
    b[at..at + 32].try_into().expect("32 bytes")
}

// ------------------------------------------------------------------ hashes

pub(super) fn hash_fields(context: &str, fields: &[&[u8]]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key(context);
    for f in fields {
        h.update(&(f.len() as u64).to_le_bytes());
        h.update(f);
    }
    *h.finalize().as_bytes()
}

pub(super) fn scheme() -> [u8; 32] {
    hash_fields(
        "lanternfish scip prepared scheme v1",
        &[
            SCHEME.as_bytes(),
            &FORMAT.to_le_bytes(),
            &(MAX_PLACES as u64).to_le_bytes(),
            &(MAX_RECORD_BYTES as u64).to_le_bytes(),
        ],
    )
}

pub(super) fn binding(repo: &str, commit: &str, listing: &[u8; 32]) -> [u8; 32] {
    hash_fields(
        "lanternfish scip prepared binding v1",
        &[repo.as_bytes(), commit.as_bytes(), listing],
    )
}

fn record_hash(record: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish scip prepared record v1");
    h.update(record);
    *h.finalize().as_bytes()
}

fn list_hash(places: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish scip prepared list v1");
    h.update(places);
    *h.finalize().as_bytes()
}

/// What the list of dropped paths has for `path`.
fn dropped_hash(path: &str) -> [u8; 32] {
    let context = "lanternfish scip prepared dropped path v1";
    hash_fields(context, &[path.as_bytes()])
}

/// `directory` is the hashes of the lists, of the entries, of the paths and of
/// the dropped paths.
fn name_hash(header: &[u8], directory: &[blake3::Hash; 4]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish scip prepared file v1");
    h.update(header);
    for part in directory {
        h.update(part.as_bytes());
    }
    *h.finalize().as_bytes()
}

/// The file name of the prepared file whose name-hash is `name`.
pub fn file_name(name: &[u8; 32]) -> String {
    format!("{}.{EXTENSION}", blake3::Hash::from_bytes(*name).to_hex())
}

/// Whether `dir` lists `name` in another letter case, by the names as they are
/// listed: asking for the name says nothing where letter case does not count.
fn is_taken(dir: &Path, name: &str) -> io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let listed = entry?.file_name();
        if listed != name && listed.eq_ignore_ascii_case(name) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_hex(s: &str, digits: usize) -> bool {
    s.len() == digits && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `name` is one that [`file_name`] gives.
pub(super) fn is_file_name(name: &str) -> bool {
    let stem = name.strip_suffix(EXTENSION);
    let stem = stem.and_then(|s| s.strip_suffix('.'));
    stem.is_some_and(|s| is_hex(s, 64))
}

/// Whether `name` is one that [`temp_in`] gives a file on its way to
/// `target`.
pub(super) fn is_temp(name: &str, target: &str) -> bool {
    let rest = name.strip_prefix(TMP_PREFIX);
    let rest = rest.and_then(|s| s.strip_prefix(target));
    let rest = rest.and_then(|s| s.strip_prefix('-'));
    rest.is_some_and(|s| is_hex(s, TMP_DIGITS))
}

// ------------------------------------------------------ header, entry, list

struct Header {
    entries: u32,
    scheme: [u8; 32],
    binding: [u8; 32],
    entries_at: u64,
    paths_at: u64,
    file_len: u64,
    places_at: u64,
    lists_at: u64,
    lists: u32,
    dropped: u32,
}

impl Header {
    /// Where the dropped paths begin. `decode` has seen that it is within the
    /// file.
    fn dropped_at(&self) -> u64 {
        self.file_len - u64::from(self.dropped) * DROPPED_LEN as u64
    }

    fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0; HEADER_LEN];
        b[..8].copy_from_slice(&MAGIC);
        b[8..12].copy_from_slice(&FORMAT.to_le_bytes());
        b[12..16].copy_from_slice(&self.entries.to_le_bytes());
        b[16..48].copy_from_slice(&self.scheme);
        b[48..80].copy_from_slice(&self.binding);
        b[80..88].copy_from_slice(&self.entries_at.to_le_bytes());
        b[88..96].copy_from_slice(&self.paths_at.to_le_bytes());
        b[96..104].copy_from_slice(&self.file_len.to_le_bytes());
        b[104..112].copy_from_slice(&self.places_at.to_le_bytes());
        b[112..120].copy_from_slice(&self.lists_at.to_le_bytes());
        b[120..124].copy_from_slice(&self.lists.to_le_bytes());
        b[124..].copy_from_slice(&self.dropped.to_le_bytes());
        b
    }

    /// The header of a file of `len` bytes: what it says of the file's parts
    /// is within the file.
    fn decode(b: &[u8; HEADER_LEN], len: u64) -> Result<Header, &'static str> {
        if b[..8] != MAGIC {
            return Err("magic");
        }
        if u32_at(b, 8) != FORMAT {
            return Err("format");
        }
        let h = Header {
            entries: u32_at(b, 12),
            scheme: hash_at(b, 16),
            binding: hash_at(b, 48),
            entries_at: u64_at(b, 80),
            paths_at: u64_at(b, 88),
            file_len: u64_at(b, 96),
            places_at: u64_at(b, 104),
            lists_at: u64_at(b, 112),
            lists: u32_at(b, 120),
            dropped: u32_at(b, 124),
        };
        if h.scheme != scheme() {
            return Err("scheme");
        }
        if h.file_len != len {
            return Err("file length");
        }
        let end =
            |at: u64, n: u32, len: usize| u64::from(n).checked_mul(len as u64)?.checked_add(at);
        if h.places_at < HEADER_LEN as u64
            || h.lists_at < h.places_at
            || end(h.lists_at, h.lists, LIST_LEN) != Some(h.entries_at)
            || end(h.entries_at, h.entries, ENTRY_LEN) != Some(h.paths_at)
            || h.dropped as usize > MAX_DROPPED
            || end(h.paths_at, h.dropped, DROPPED_LEN).is_none_or(|e| e > len)
        {
            return Err("directory bounds");
        }
        Ok(h)
    }
}

/// A key as its kind and 32 bytes.
fn encode_key(key: &BlobKey) -> (u8, [u8; 32]) {
    let mut out = [0; 32];
    let digit = |c: u8| match c {
        b'0'..=b'9' => c - b'0',
        // A key's hex is lowercase.
        _ => c - b'a' + 10,
    };
    for (o, pair) in out.iter_mut().zip(key.oid().as_bytes().chunks_exact(2)) {
        *o = digit(pair[0]) << 4 | digit(pair[1]);
    }
    let kind = match key.algo() {
        HashAlgo::Sha1 => 1,
        HashAlgo::Sha256 => 2,
    };
    (kind, out)
}

fn decode_key(kind: u8, bytes: &[u8; 32]) -> Option<BlobKey> {
    let (algo, len) = match kind {
        1 => (HashAlgo::Sha1, 20),
        2 => (HashAlgo::Sha256, 32),
        _ => return None,
    };
    if bytes[len..].iter().any(|b| *b != 0) {
        return None;
    }
    let hex = blake3::Hash::from_bytes(*bytes).to_hex();
    BlobKey::new(algo, &hex[..len * 2]).ok()
}

/// One entry of the directory.
struct Entry {
    path_at: u64,
    path_len: u32,
    record_at: u64,
    record_len: u32,
    content_id: BlobKey,
    hash: [u8; 32],
}

impl Entry {
    fn encode(&self, out: &mut Vec<u8>) {
        let (kind, key) = encode_key(&self.content_id);
        out.extend(self.path_at.to_le_bytes());
        out.extend(self.path_len.to_le_bytes());
        out.extend(self.record_at.to_le_bytes());
        out.extend(self.record_len.to_le_bytes());
        out.extend([kind, 0, 0, 0]);
        out.extend(key);
        out.extend(self.hash);
    }

    fn decode(b: &[u8; ENTRY_LEN]) -> Option<Entry> {
        let e = Entry {
            path_at: u64_at(b, 0),
            path_len: u32_at(b, 8),
            record_at: u64_at(b, 12),
            record_len: u32_at(b, 20),
            content_id: decode_key(b[24], &hash_at(b, 28))?,
            hash: hash_at(b, 60),
        };
        let ok = b[25..28] == [0; 3]
            && (1..=MAX_PATH_BYTES).contains(&(e.path_len as usize))
            && e.record_len as usize <= MAX_RECORD_BYTES
            && (e.record_len > 0 || e.hash == [0; 32]);
        ok.then_some(e)
    }
}

/// One place list, as the directory has it.
struct ListEntry {
    first: u32,
    count: u32,
    hash: [u8; 32],
}

impl ListEntry {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend(self.first.to_le_bytes());
        out.extend(self.count.to_le_bytes());
        out.extend(self.hash);
    }

    fn decode(b: &[u8; LIST_LEN]) -> Option<ListEntry> {
        let l = ListEntry {
            first: u32_at(b, 0),
            count: u32_at(b, 4),
            hash: hash_at(b, 8),
        };
        (1..=MAX_PLACES + 1)
            .contains(&(l.count as usize))
            .then_some(l)
    }

    /// What the lists are in order of.
    fn order(&self) -> (bool, [u8; 32]) {
        (self.count as usize <= MAX_PLACES, self.hash)
    }
}

// ----------------------------------------------------------------- writing

/// Why a prepared file was not written.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// It would be over [`MAX_FILE_BYTES`] or have over [`MAX_DROPPED`]
    /// dropped paths, or a path is over [`MAX_PATH_BYTES`]. Seen before any file is made.
    #[error("the prepared file would be too large")]
    TooLarge,
    /// The caller has no room for a file of its size. Seen before any file is
    /// made.
    #[error("no room for the prepared file")]
    NoRoom,
    /// The directory lists the file's name in another letter case. Where that
    /// does not count, the rename would replace the other file. No file is left.
    #[error("the directory has a file of this name in another letter case")]
    NameTaken,
    /// No temporary file is left, unless it could not be removed. Under the
    /// final name there is nothing new, with one exception: when all that
    /// failed is the last step, the sync of the directory, the whole file is
    /// there, synced itself, and may be gone after a crash of the machine. It
    /// is not removed: it is what its name says, and the same file may have
    /// been there before. Writing again is safe and syncs again.
    #[error("writing a prepared file: {0:#}")]
    Io(#[from] anyhow::Error),
}

impl From<io::Error> for WriteError {
    fn from(e: io::Error) -> WriteError {
        WriteError::Io(e.into())
    }
}

/// A prepared file that was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    /// Its name-hash: it is at [`file_name`] of this.
    pub name: [u8; 32],
    pub bytes: u64,
    /// Files whose labels are lost because their record is over
    /// [`MAX_RECORD_BYTES`]. For the operator's log only, never to be served.
    pub not_stored: u64,
    /// Places and occurrences looked at to write it: no more than each place
    /// of a symbol once and each occurrence twice.
    pub steps: u64,
}

#[cfg(feature = "test-seams")]
thread_local! {
    static BYTES_WRITTEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The bytes of all prepared files that this thread has written (tests).
/// [`Prepared::write_file`] is the only thing that writes one.
#[cfg(feature = "test-seams")]
pub fn bytes_written_for_test() -> u64 {
    BYTES_WRITTEN.with(std::cell::Cell::get)
}

#[cfg(feature = "test-seams")]
thread_local! {
    static FILES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How often this thread has read and hashed a prepared file's directory
/// (tests). [`PreparedFile::check`] is the only thing that does, and nothing
/// reads a file's records before it.
#[cfg(feature = "test-seams")]
pub fn files_read_for_test() -> u64 {
    FILES_READ.with(std::cell::Cell::get)
}

/// A temporary file, removed unless it was renamed.
pub(super) struct Temp(Option<PathBuf>);

impl Temp {
    /// The file at `path`, which is this code's own.
    pub(super) fn of(path: PathBuf) -> Temp {
        Temp(Some(path))
    }

    pub(super) fn path(&self) -> &Path {
        self.0.as_deref().unwrap_or(Path::new(""))
    }

    /// Give the file its name, `to`.
    pub(super) fn rename(mut self, to: &Path) -> io::Result<()> {
        if let Some(path) = &self.0 {
            fs::rename(path, to)?;
        }
        self.0 = None;
        Ok(())
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// A new file in `dir` on its way to `target`, under a name that nothing else
/// has: a fixed prefix, `target` and a random suffix of fixed length. One that
/// a crash left behind is garbage, and [`is_temp`] knows it. A prepared file's
/// `target` is its extension: its name is a hash of what is yet to be written.
pub(super) fn temp_in(dir: &Path, target: &str) -> io::Result<(File, Temp)> {
    loop {
        let path = temp_name(dir, target);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((f, Temp(Some(path)))),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// A name in `dir` of the shape that [`is_temp`] knows.
pub(super) fn temp_name(dir: &Path, target: &str) -> PathBuf {
    // Its keys are random and differ at each call.
    let n = RandomState::new().hash_one(std::process::id());
    dir.join(format!("{TMP_PREFIX}{target}-{n:0TMP_DIGITS$x}"))
}

/// A place as it is stored: a directory entry, a start and a length.
type At = (u32, u32, u32);

/// One file as the commit's indexes bound it: which index, and as what.
type Bound<'a> = Vec<(usize, &'a BoundFile)>;

/// The different place lists of a [`Prepared`], in the order of the format.
struct Lists {
    /// The places of each, as they are stored, in no order.
    places: Vec<u8>,
    /// Each one's hash, and where in `places` it is.
    each: Vec<([u8; 32], Range<usize>)>,
    /// The list of each symbol of each index.
    of_symbol: Vec<Vec<u32>>,
}

/// A row: a start, a length, a list and whether it is a definition.
type Row = (u32, u32, u32, bool);

impl Prepared {
    /// Write the prepared file of this data into the directory `dir`, under
    /// the name of its content: a temporary file, synced and renamed. A file
    /// that has the name already is replaced; one that has it in another letter
    /// case is not, and then nothing is written.
    pub fn write_file(&self, dir: &Path) -> Result<Written, WriteError> {
        self.write_capped(dir, MAX_FILE_BYTES, &mut |_| true)
    }

    /// As [`write_file`](Self::write_file), if `has_room` for its size.
    pub(super) fn write_if(
        &self,
        dir: &Path,
        has_room: &mut dyn FnMut(u64) -> bool,
    ) -> Result<Written, WriteError> {
        self.write_capped(dir, MAX_FILE_BYTES, has_room)
    }

    /// As [`write_if`](Self::write_if), with a file of at most `cap` bytes.
    /// The size is known before anything is written.
    fn write_capped(
        &self,
        dir: &Path,
        cap: u64,
        has_room: &mut dyn FnMut(u64) -> bool,
    ) -> Result<Written, WriteError> {
        let mut files: BTreeMap<&str, Bound> = BTreeMap::new();
        for (i, (_, data)) in self.indexes.iter().enumerate() {
            for f in &data.files {
                files.entry(&f.path).or_default().push((i, f));
            }
        }
        let long = |p: &&str| !(1..=MAX_PATH_BYTES).contains(&p.len());
        if files.keys().any(long) {
            return Err(WriteError::TooLarge);
        }
        let number: HashMap<&str, u32> = files.keys().zip(0u32..).map(|(p, n)| (*p, n)).collect();
        let mut steps = 0;
        let lists = self.lists(&number, &mut steps);

        // Each record's length, 0 for one over the cap, and the lists that
        // the others refer to.
        let mut lens = Vec::with_capacity(files.len());
        let mut used = vec![false; lists.each.len()];
        for (path, bound) in &files {
            let rows = rows_of(bound, &lists, &mut steps);
            let len = RECORD_FIXED + path.len() + rows.len() * ROW_LEN;
            if len > MAX_RECORD_BYTES {
                lens.push(0);
                continue;
            }
            lens.push(len as u32);
            for r in rows {
                used[r.2 as usize] = true;
            }
        }
        // Of the listing's files alone: `prepare` binds no other.
        let mut dropped: Vec<[u8; 32]> = files
            .keys()
            .zip(&lens)
            .filter(|(_, len)| **len == 0)
            .map(|(path, _)| dropped_hash(path))
            .collect();
        dropped.sort_unstable();
        if dropped.len() > MAX_DROPPED {
            return Err(WriteError::TooLarge);
        }
        // The number of each list among those, which keeps their order.
        let mut kept = Vec::new();
        let mut table = Vec::new();
        let mut place = 0u64;
        let renumbered: Vec<u32> = used
            .iter()
            .zip(&lists.each)
            .map(|(used, (hash, at))| {
                let n = kept.len() as u32;
                if *used {
                    let count = at.len() / PLACE_LEN;
                    let entry = ListEntry {
                        // Whether it fits is seen below, by the file's size.
                        first: place as u32,
                        count: count as u32,
                        hash: *hash,
                    };
                    entry.encode(&mut table);
                    place += count as u64;
                    kept.push(at.clone());
                }
                n
            })
            .collect();

        let places_at = HEADER_LEN as u64 + lens.iter().map(|l| u64::from(*l)).sum::<u64>();
        let lists_at = places_at + place * PLACE_LEN as u64;
        let entries_at = lists_at + table.len() as u64;
        let paths_at = entries_at + (files.len() * ENTRY_LEN) as u64;
        let header = Header {
            entries: files.len() as u32,
            scheme: scheme(),
            binding: binding(&self.repo, &self.commit, &self.listing),
            entries_at,
            paths_at,
            file_len: paths_at
                + files.keys().map(|p| p.len() as u64).sum::<u64>()
                + (dropped.len() * DROPPED_LEN) as u64,
            places_at,
            lists_at,
            lists: kept.len() as u32,
            dropped: dropped.len() as u32,
        };
        if header.file_len > cap {
            return Err(WriteError::TooLarge);
        }
        if !has_room(header.file_len) {
            return Err(WriteError::NoRoom);
        }

        test_io_fault("scip_prepared_create")?;
        let (file, temp) = temp_in(dir, EXTENSION)?;
        let mut out = BufWriter::new(file);
        let encoded = header.encode();
        out.write_all(&encoded)?;
        let mut at = HEADER_LEN as u64;
        let (mut entries, mut paths) = (Vec::new(), Vec::new());
        for ((path, bound), len) in files.iter().zip(&lens) {
            let mut entry = Entry {
                path_at: paths.len() as u64,
                path_len: path.len() as u32,
                record_at: at,
                record_len: *len,
                content_id: bound[0].1.content_id.clone(),
                hash: [0; 32],
            };
            if *len > 0 {
                let mut rows = rows_of(bound, &lists, &mut steps);
                for r in &mut rows {
                    r.2 = renumbered[r.2 as usize];
                }
                let record = encode_record(path, bound[0].1, &rows);
                debug_assert_eq!(record.len(), *len as usize);
                entry.hash = record_hash(&record);
                out.write_all(&record)?;
                at += u64::from(*len);
            }
            entry.encode(&mut entries);
            paths.extend_from_slice(path.as_bytes());
        }
        for at in kept {
            out.write_all(&lists.places[at])?;
        }
        let dropped = dropped.concat();
        let directory = [&table, &entries, &paths, &dropped];
        for part in directory {
            out.write_all(part)?;
        }
        let file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
        file.sync_all()?;
        let name = name_hash(&encoded, &directory.map(|part| blake3::hash(part)));
        test_fault("scip_prepared_tmp_written");
        if is_taken(dir, &file_name(&name))? {
            return Err(WriteError::NameTaken);
        }
        test_io_fault("scip_prepared_rename")?;
        temp.rename(&dir.join(file_name(&name)))?;
        #[cfg(feature = "test-seams")]
        BYTES_WRITTEN.with(|n| n.set(n.get() + header.file_len));
        fsync(dir)?;
        Ok(Written {
            name,
            bytes: header.file_len,
            not_stored: u64::from(header.dropped),
            steps,
        })
    }

    /// The place list of every symbol, each made once. `number` is each
    /// path's place in the directory.
    fn lists(&self, number: &HashMap<&str, u32>, steps: &mut u64) -> Lists {
        let mut places = Vec::new();
        let mut each: Vec<([u8; 32], Range<usize>)> = Vec::new();
        let mut met: HashMap<[u8; 32], u32> = HashMap::new();
        let mut of_symbol = Vec::with_capacity(self.indexes.len());
        for (_, data) in &self.indexes {
            let entry: Vec<u32> = data.files.iter().map(|f| number[&*f.path]).collect();
            let mut of = Vec::with_capacity(data.definitions.len());
            for definitions in &data.definitions {
                let from = places.len();
                for d in told(definitions) {
                    for v in [entry[d.file as usize], d.start, d.len] {
                        places.extend(v.to_le_bytes());
                    }
                    *steps += 1;
                }
                let at = from..places.len();
                let hash = list_hash(&places[at.clone()]);
                let new = each.len() as u32;
                let n = *met.entry(hash).or_insert(new);
                if n == new {
                    each.push((hash, at));
                } else {
                    places.truncate(from);
                }
                of.push(n);
            }
            of_symbol.push(of);
        }
        // From the order in which they were met to that of the format.
        let mut order: Vec<u32> = (0..each.len() as u32).collect();
        order.sort_unstable_by_key(|n| {
            let (hash, at) = &each[*n as usize];
            (at.len() / PLACE_LEN <= MAX_PLACES, *hash)
        });
        let mut rank = vec![0; each.len()];
        for (n, met) in (0u32..).zip(&order) {
            rank[*met as usize] = n;
        }
        for n in of_symbol.iter_mut().flatten() {
            *n = rank[*n as usize];
        }
        let each = order.iter().map(|n| each[*n as usize].clone()).collect();
        Lists {
            places,
            each,
            of_symbol,
        }
    }
}

/// The rows of one file, in order: a range and list once, as a definition if
/// any is one.
fn rows_of(bound: &Bound, lists: &Lists, steps: &mut u64) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for (i, file) in bound {
        let of_symbol = &lists.of_symbol[*i];
        rows.extend(
            file.occurrences
                .iter()
                .map(|o| (o.start, o.len, of_symbol[o.symbol as usize], o.definition)),
        );
    }
    *steps += rows.len() as u64;
    rows.sort_unstable_by_key(|r| (r.0, r.1, r.2, !r.3));
    rows.dedup_by_key(|r| (r.0, r.1, r.2));
    rows
}

fn encode_record(path: &str, file: &BoundFile, rows: &[Row]) -> Vec<u8> {
    let (kind, key) = encode_key(&file.content_id);
    let mut out = Vec::with_capacity(RECORD_FIXED + path.len() + rows.len() * ROW_LEN);
    out.extend((path.len() as u32).to_le_bytes());
    out.extend(path.as_bytes());
    out.push(kind);
    out.extend(key);
    out.extend(file.digest);
    out.extend((rows.len() as u32).to_le_bytes());
    for (start, len, list, definition) in rows {
        for v in [start, len, list] {
            out.extend(v.to_le_bytes());
        }
        out.push(u8::from(*definition));
    }
    out
}

// ----------------------------------------------------------------- reading

/// Why a prepared file could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// It is no prepared file of the expected name, whole and of this scheme.
    /// The text is for the operator.
    #[error("invalid prepared file: {0}")]
    Invalid(&'static str),
    /// It could not be read, or is not there.
    #[error("reading a prepared file: {0}")]
    Io(#[from] io::Error),
}

/// Why nothing could be said about one path. Others may still answer.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// Its record, or a place list it refers to, is not what was written.
    #[error("a bad record in a prepared file")]
    Bad,
    #[error("reading a prepared file: {0}")]
    Io(#[from] io::Error),
}

/// What a prepared file has for a path.
enum Stored {
    /// No index bound a file there.
    None,
    /// Its record was over [`MAX_RECORD_BYTES`]: there are no labels.
    TooLarge,
    Record(Record),
}

/// What a prepared file has for a path, with no check of who asks (tests).
#[cfg(feature = "test-seams")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredForTest {
    None,
    TooLarge,
    Record {
        content_id: BlobKey,
        /// BLAKE3 of the bytes that were bound.
        digest: [u8; 32],
        /// Bytes of the record.
        bytes: usize,
        /// Each labelled range, in order, and whether it is a definition:
        /// once for each different label.
        ranges: Vec<(Range<usize>, bool)>,
    },
}

/// A read that did not give the bytes asked for.
pub(super) enum ReadError {
    /// They are not within the file.
    Outside,
    Io(io::Error),
}

impl From<ReadError> for OpenError {
    fn from(e: ReadError) -> OpenError {
        match e {
            ReadError::Outside => OpenError::Invalid("cut short"),
            ReadError::Io(e) => OpenError::Io(e),
        }
    }
}

impl From<ReadError> for RecordError {
    fn from(e: ReadError) -> RecordError {
        match e {
            ReadError::Outside => RecordError::Bad,
            ReadError::Io(e) => RecordError::Io(e),
        }
    }
}

/// Which file it is and when it was last changed. Whatever is written to a
/// file, or put in its place, has another: the system sets `ctime`, and no
/// call sets it back as one can `mtime`.
///
/// Two writes in place are not seen: one within the same tick of the system's
/// clock as the change before it, which leaves the file's times as they were;
/// and one while a [`Commit`](super::table::Commit) is held, whose files are
/// compared when it is made and not at each lookup. Both are outside what the
/// publisher does. A prepared file's name is the hash of what is in it, so
/// other content is a file of another name, and each is written under a
/// temporary name and renamed when it is whole: nothing writes to one that has
/// its final name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Stamp {
    file: (u64, u64),
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stamp {
    pub(super) fn of(about: &Metadata) -> Stamp {
        Stamp {
            file: (about.dev(), about.ino()),
            len: about.len(),
            mtime: (about.mtime(), about.mtime_nsec()),
            ctime: (about.ctime(), about.ctime_nsec()),
        }
    }

    /// Whether `other` is of the same file with the same size and time of its
    /// last write. Making or removing a link of a file sets `ctime` alone.
    pub(super) fn is_but_for_links(&self, other: &Stamp) -> bool {
        let ctime = self.ctime;
        *self == Stamp { ctime, ..*other }
    }
}

/// An open file and the size it had then. Every read is made here.
pub(super) struct Sized {
    file: File,
    len: u64,
    stamp: Stamp,
}

impl Sized {
    /// Open the regular file at `path`, of at most `cap` bytes. A link is not
    /// followed.
    pub(super) fn open(path: &Path, cap: u64) -> Result<Sized, OpenError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)?;
        let about = file.metadata()?;
        if !about.file_type().is_file() {
            return Err(OpenError::Invalid("no regular file"));
        }
        let len = about.len();
        if len > cap {
            return Err(OpenError::Invalid("too large"));
        }
        let stamp = Stamp::of(&about);
        Ok(Sized { file, len, stamp })
    }

    pub(super) fn stamp(&self) -> Stamp {
        self.stamp
    }

    /// The size the file had when it was opened.
    pub(super) fn len(&self) -> u64 {
        self.len
    }

    /// Whether it has the length and the time of the last write that it had
    /// when it was opened. Not `ctime`: a rename over the file or a link to it
    /// sets that and changes no byte of what is open here.
    pub(super) fn is_unwritten(&self) -> io::Result<bool> {
        let now = Stamp::of(&self.file.metadata()?);
        Ok((now.len, now.mtime) == (self.stamp.len, self.stamp.mtime))
    }

    /// Fill `buf` from `at`. Nothing is read that is not within the file.
    pub(super) fn read(&self, buf: &mut [u8], at: u64) -> Result<(), ReadError> {
        let end = at.checked_add(buf.len() as u64);
        if end.is_none_or(|end| end > self.len) {
            return Err(ReadError::Outside);
        }
        self.file
            .read_exact_at(buf, at)
            .map_err(|e| match e.kind() {
                // It is shorter by now.
                io::ErrorKind::UnexpectedEof => ReadError::Outside,
                _ => ReadError::Io(e),
            })
    }
}

/// The bytes `at..end` of a file, in order, hashed as they are read. It holds
/// no more than [`BUFFER`] of them.
pub(super) struct Stream<'a> {
    file: &'a Sized,
    at: u64,
    end: u64,
    buf: Vec<u8>,
    /// How much of `buf` was taken.
    taken: usize,
    hash: blake3::Hasher,
}

impl<'a> Stream<'a> {
    pub(super) fn new(file: &'a Sized, at: u64, end: u64) -> Stream<'a> {
        Stream {
            file,
            at,
            end,
            buf: Vec::new(),
            taken: 0,
            hash: blake3::Hasher::new(),
        }
    }

    /// The next `n` bytes, no more than [`BUFFER`].
    pub(super) fn next(&mut self, n: usize) -> Result<&[u8], ReadError> {
        if self.buf.len() - self.taken < n {
            self.buf.drain(..self.taken);
            self.taken = 0;
            let have = self.buf.len();
            let left = usize::try_from(self.end - self.at).unwrap_or(usize::MAX);
            let more = left.min(BUFFER - have);
            if have + more < n {
                return Err(ReadError::Outside);
            }
            self.buf.resize(have + more, 0);
            self.file.read(&mut self.buf[have..], self.at)?;
            self.at += more as u64;
            self.hash.update(&self.buf[have..]);
        }
        self.taken += n;
        Ok(&self.buf[self.taken - n..self.taken])
    }

    /// The hash of the bytes; none when some were not taken.
    pub(super) fn finish(self) -> Option<blake3::Hash> {
        (self.at == self.end && self.taken == self.buf.len()).then(|| self.hash.finalize())
    }
}

/// What checking a prepared file found in it.
pub(super) struct Checked {
    header: Header,
    /// The dropped paths, by hash: no more than [`MAX_DROPPED`].
    dropped: Vec<[u8; 32]>,
}

/// An open prepared file. `Debug` shows a count.
pub struct PreparedFile {
    file: Sized,
    checked: Arc<Checked>,
}

impl fmt::Debug for PreparedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedFile")
            .field("records", &self.checked.header.entries)
            .finish_non_exhaustive()
    }
}

/// One of the two files of [`PreparedFile::same_places`].
pub(super) enum Side {
    Own,
    Other,
}

impl PreparedFile {
    /// Open the file at `path`, whose name-hash is to be `name`, and
    /// [`check`](Self::check) it. A link is not followed.
    #[cfg(any(test, feature = "test-seams"))]
    pub(super) fn open(path: &Path, name: &[u8; 32]) -> Result<PreparedFile, OpenError> {
        PreparedFile::check(Sized::open(path, MAX_FILE_BYTES)?, name)
    }

    /// As a table opens it, with no table (tests).
    #[cfg(feature = "test-seams")]
    pub fn open_for_test(path: &Path, name: &[u8; 32]) -> Result<PreparedFile, OpenError> {
        PreparedFile::open(path, name)
    }

    /// `file` as the prepared file of the name-hash `name`. Its header, size
    /// and whole directory are read and checked, and that they are what the
    /// name says; its records and places are when they are read.
    pub(super) fn check(file: Sized, name: &[u8; 32]) -> Result<PreparedFile, OpenError> {
        #[cfg(feature = "test-seams")]
        FILES_READ.with(|n| n.set(n.get() + 1));
        let mut head = [0; HEADER_LEN];
        file.read(&mut head, 0)?;
        let header = Header::decode(&head, file.len).map_err(OpenError::Invalid)?;
        let (directory, dropped) = check_directory(&file, &header)?;
        if name_hash(&head, &directory) != *name {
            return Err(OpenError::Invalid("not what its name says"));
        }
        let checked = Arc::new(Checked { header, dropped });
        Ok(PreparedFile { file, checked })
    }

    /// `file`, whose [`Stamp`] is that of the one that was `checked`.
    pub(super) fn known(file: Sized, checked: Arc<Checked>) -> PreparedFile {
        PreparedFile { file, checked }
    }

    /// What it was found to be, and of which file.
    pub(super) fn checked(&self) -> (Stamp, Arc<Checked>) {
        (self.file.stamp, self.checked.clone())
    }

    fn header(&self) -> &Header {
        &self.checked.header
    }

    /// Whether the record of the file at `path` was over the cap.
    pub(super) fn dropped(&self, path: &str) -> bool {
        let dropped = &self.checked.dropped;
        dropped.binary_search(&dropped_hash(path)).is_ok()
    }

    /// What its header says it is of: see [`binding`].
    pub(super) fn binding(&self) -> &[u8; 32] {
        &self.header().binding
    }

    /// Whether `a`, a list of this file, and `b`, one of `other`, name the
    /// same places. The lists of both are in order of path. An error is with
    /// the file that it is of.
    pub(super) fn same_places(
        &self,
        a: &PlaceList,
        other: &PreparedFile,
        b: &PlaceList,
    ) -> Result<bool, (Side, RecordError)> {
        if a.places.len() != b.places.len() {
            return Ok(false);
        }
        // The entries whose paths were last found equal: a list may have all
        // of its places in one file.
        let mut equal = None;
        let (mut mine, mut theirs) = (String::new(), String::new());
        for (x, y) in a.places.iter().zip(&b.places) {
            if (x.1, x.2) != (y.1, y.2) {
                return Ok(false);
            }
            if equal == Some((x.0, y.0)) {
                continue;
            }
            self.entry(x.0, &mut mine).map_err(|e| (Side::Own, e))?;
            let entry = other.entry(y.0, &mut theirs);
            entry.map_err(|e| (Side::Other, e))?;
            if mine != theirs {
                return Ok(false);
            }
            equal = Some((x.0, y.0));
        }
        Ok(true)
    }

    /// What is stored for the file at `path`, with no check of who asks
    /// (tests).
    #[cfg(feature = "test-seams")]
    pub fn stored_for_test(&self, path: &str) -> Result<StoredForTest, RecordError> {
        Ok(match self.record(path)? {
            Stored::None => StoredForTest::None,
            Stored::TooLarge => StoredForTest::TooLarge,
            Stored::Record(r) => StoredForTest::Record {
                // The four bytes before the rows are their count.
                digest: hash_at(&r.bytes, r.rows.start - 4 - 32),
                bytes: r.bytes.len(),
                ranges: r
                    .rows_from(0)
                    .map(|(at, len, _, role)| (at as usize..at as usize + len as usize, role == 1))
                    .collect(),
                content_id: r.content_id,
            },
        })
    }

    /// What is stored for the file at `path`, with no check of who asks: see
    /// [`lookup_in`]. It holds that one record in memory.
    fn record(&self, path: &str) -> Result<Stored, RecordError> {
        let (mut low, mut high) = (0, self.header().entries);
        let mut found = String::new();
        while low < high {
            let middle = low + (high - low) / 2;
            let entry = self.entry(middle, &mut found)?;
            match found.as_str().cmp(path) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal if entry.record_len == 0 => return Ok(Stored::TooLarge),
                std::cmp::Ordering::Equal => {
                    let mut bytes = vec![0; entry.record_len as usize];
                    self.file.read(&mut bytes, entry.record_at)?;
                    if record_hash(&bytes) != entry.hash {
                        return Err(RecordError::Bad);
                    }
                    let record = Record::parse(bytes, path, &entry, self.header().lists);
                    return record.map(Stored::Record).ok_or(RecordError::Bad);
                }
            }
        }
        Ok(Stored::None)
    }

    /// Place list `n`, with no check of who asks.
    fn list(&self, n: u32) -> Result<PlaceList, RecordError> {
        let header = self.header();
        if n >= header.lists {
            return Err(RecordError::Bad);
        }
        let mut b = [0; LIST_LEN];
        // Within the lists, whose end is within the file.
        let at = header.lists_at + u64::from(n) * LIST_LEN as u64;
        self.file.read(&mut b, at)?;
        let entry = ListEntry::decode(&b).ok_or(RecordError::Bad)?;
        // At most a thousand and one: `decode` has seen to it.
        let mut bytes = vec![0; entry.count as usize * PLACE_LEN];
        let at = (u64::from(entry.first).checked_mul(PLACE_LEN as u64))
            .and_then(|from| from.checked_add(header.places_at))
            .ok_or(RecordError::Bad)?;
        let end = at.checked_add(bytes.len() as u64);
        if end.is_none_or(|end| end > header.lists_at) {
            return Err(RecordError::Bad);
        }
        self.file.read(&mut bytes, at)?;
        if list_hash(&bytes) != entry.hash {
            return Err(RecordError::Bad);
        }
        let places: Vec<At> = bytes
            .chunks_exact(PLACE_LEN)
            .map(|p| (u32_at(p, 0), u32_at(p, 4), u32_at(p, 8)))
            .collect();
        let sound = places.is_sorted_by(|a, b| a < b)
            && places.iter().all(|(entry, start, len)| {
                *entry < header.entries && start.checked_add(*len).is_some()
            });
        match sound {
            true => Ok(PlaceList { number: n, places }),
            false => Err(RecordError::Bad),
        }
    }

    /// Entry `n` of the directory, and its path in `path`.
    fn entry(&self, n: u32, path: &mut String) -> Result<Entry, RecordError> {
        if n >= self.header().entries {
            return Err(RecordError::Bad);
        }
        let mut b = [0; ENTRY_LEN];
        let at = self.header().entries_at + u64::from(n) * ENTRY_LEN as u64;
        self.file.read(&mut b, at)?;
        let entry = Entry::decode(&b).ok_or(RecordError::Bad)?;
        let at = self.header().paths_at.checked_add(entry.path_at);
        let mut bytes = std::mem::take(path).into_bytes();
        bytes.clear();
        bytes.resize(entry.path_len as usize, 0);
        self.file.read(&mut bytes, at.ok_or(RecordError::Bad)?)?;
        *path = String::from_utf8(bytes).map_err(|_| RecordError::Bad)?;
        Ok(entry)
    }
}

/// The hashes of a directory's four parts, and its dropped paths.
type Directory = ([blake3::Hash; 4], Vec<[u8; 32]>);

/// Check every list, entry, path and dropped path, and that each part of the
/// file is where the one before it ends.
fn check_directory(file: &Sized, header: &Header) -> Result<Directory, OpenError> {
    let bad = OpenError::Invalid;
    let mut lists = Stream::new(file, header.lists_at, header.entries_at);
    let mut place = 0u64;
    let mut last = None;
    for _ in 0..header.lists {
        let b = lists.next(LIST_LEN)?.try_into().expect("a list");
        let list = ListEntry::decode(b).ok_or(bad("place list"))?;
        if u64::from(list.first) != place {
            return Err(bad("place list offsets"));
        }
        place += u64::from(list.count);
        // So no two are the same places.
        let order = Some(list.order());
        if order <= last {
            return Err(bad("place list order"));
        }
        last = order;
    }
    // No overflow: 2^32 lists of a thousand and one places of 12 bytes.
    if header.places_at.checked_add(place * PLACE_LEN as u64) != Some(header.lists_at) {
        return Err(bad("places' length"));
    }
    let lists = lists.finish().ok_or(bad("directory length"))?;
    let mut entries = Stream::new(file, header.entries_at, header.paths_at);
    let mut paths = Stream::new(file, header.paths_at, header.dropped_at());
    let (mut path_at, mut record_at) = (0u64, HEADER_LEN as u64);
    let mut last = Vec::new();
    let mut without = Vec::new();
    for _ in 0..header.entries {
        let b = entries.next(ENTRY_LEN)?.try_into().expect("an entry");
        let entry = Entry::decode(b).ok_or(bad("directory entry"))?;
        if entry.path_at != path_at || entry.record_at != record_at {
            return Err(bad("directory offsets"));
        }
        path_at += u64::from(entry.path_len);
        record_at += u64::from(entry.record_len);
        let path = paths.next(entry.path_len as usize)?;
        // No path is empty, so the first is after none.
        if path <= &last[..] {
            return Err(bad("directory order"));
        }
        let Ok(text) = std::str::from_utf8(path) else {
            return Err(bad("a path that is not UTF-8"));
        };
        if entry.record_len == 0 {
            // So this is no longer than the header says.
            if without.len() == header.dropped as usize {
                return Err(bad("dropped paths"));
            }
            without.push(dropped_hash(text));
        }
        last.clear();
        last.extend_from_slice(path);
    }
    if record_at != header.places_at {
        return Err(bad("records' length"));
    }
    // The paths are different, so their hashes are.
    without.sort_unstable();
    let mut dropped = Stream::new(file, header.dropped_at(), header.file_len);
    for hash in &without {
        if dropped.next(DROPPED_LEN)? != hash {
            return Err(bad("dropped paths"));
        }
    }
    match (entries.finish(), paths.finish(), dropped.finish()) {
        (Some(e), Some(p), Some(d)) => Ok(([lists, e, p, d], without)),
        _ => Err(bad("directory length")),
    }
}

/// One file's record, checked.
struct Record {
    bytes: Vec<u8>,
    content_id: BlobKey,
    rows: Range<usize>,
}

impl Record {
    /// `bytes` as the record of `path`, whose directory entry is `entry`, in
    /// a file of `lists` place lists. None when it breaks any rule of the
    /// format.
    fn parse(bytes: Vec<u8>, path: &str, entry: &Entry, lists: u32) -> Option<Record> {
        let at = 4 + path.len();
        let fixed = bytes.get(..at + RECORD_FIXED - 4)?;
        if u32_at(fixed, 0) as usize != path.len() || &fixed[4..at] != path.as_bytes() {
            return None;
        }
        let content_id = decode_key(fixed[at], &hash_at(fixed, at + 1))?;
        let count = u32_at(fixed, at + 65) as usize;
        let rows = fixed.len()..fixed.len().checked_add(count.checked_mul(ROW_LEN)?)?;
        if content_id != entry.content_id || rows.end != bytes.len() {
            return None;
        }
        let record = Record {
            content_id,
            rows,
            bytes,
        };
        let mut last = None;
        let sound = record.rows_from(0).all(|(start, len, list, role)| {
            let after = last.replace((start, len, list)) < Some((start, len, list));
            after && role <= 1 && list < lists && start.checked_add(len).is_some()
        });
        sound.then_some(record)
    }

    /// The rows from the `n`th on.
    fn rows_from(&self, n: usize) -> impl Iterator<Item = (u32, u32, u32, u8)> {
        let rows = &self.bytes[self.rows.clone()][n * ROW_LEN..];
        rows.chunks_exact(ROW_LEN)
            .map(|r| (u32_at(r, 0), u32_at(r, 4), u32_at(r, 8), r[12]))
    }

    /// The first two lists of exactly `range`. No more can change what it
    /// comes to: they are different, and those of too many places are the
    /// first of all.
    fn lists_at(&self, range: &Range<usize>) -> Vec<u32> {
        let of = |r: (u32, u32, u32, u8)| (r.0 as usize, r.0 as usize + r.1 as usize);
        let wanted = (range.start, range.end);
        let (mut low, mut high) = (0, self.rows.len() / ROW_LEN);
        while low < high {
            let middle = low + (high - low) / 2;
            match self.rows_from(middle).next() {
                Some(r) if of(r) < wanted => low = middle + 1,
                _ => high = middle,
            }
        }
        let here = self.rows_from(low).take_while(|r| of(*r) == wanted);
        here.map(|r| r.2).take(2).collect()
    }
}

/// A place list, checked.
pub(super) struct PlaceList {
    number: u32,
    places: Vec<At>,
}

// ------------------------------------------------------------------ lookup

impl Source for PreparedFile {
    type Error = RecordError;
    type List<'a> = PlaceList;

    fn is_of(&self, view: View<'_>) -> bool {
        self.header().binding == binding(view.repo, view.commit, &view.listing.identity)
    }

    fn said(&self, path: &str, range: &Range<usize>) -> Result<Said<PlaceList>, RecordError> {
        let record = match self.record(path)? {
            Stored::Record(r) => r,
            Stored::None => return Ok(Said::default()),
            // The writer's count tells the operator.
            Stored::TooLarge => return Ok(Said::dropped()),
        };
        let lists = record.lists_at(range);
        let bound = vec![record.content_id];
        // Not held beside the lists.
        drop(record.bytes);
        let lists = lists.into_iter().map(|n| self.list(n));
        Ok(Said {
            bound,
            lists: lists.collect::<Result<_, _>>()?,
            dropped: false,
        })
    }

    fn too_many(&self, list: &PlaceList) -> bool {
        list.places.len() > MAX_PLACES
    }

    fn same(&self, a: &PlaceList, b: &PlaceList) -> Result<bool, RecordError> {
        // Opening the file has shown that all are different.
        Ok(a.number == b.number)
    }

    fn all(
        &self,
        list: &PlaceList,
        ok: &mut dyn FnMut(&str, &BlobKey, Range<usize>) -> bool,
    ) -> Result<bool, RecordError> {
        let mut path = String::new();
        // The entry whose path that is.
        let mut read: Option<(u32, Entry)> = None;
        for &(n, start, len) in &list.places {
            let entry = match read.take() {
                Some((of, e)) if of == n => e,
                _ => self.entry(n, &mut path)?,
            };
            let range = start as usize..start as usize + len as usize;
            let good = ok(&path, &entry.content_id, range);
            read = Some((n, entry));
            if !good {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// As [`lookup`](super::lookup), from a prepared file: the same answer as
/// from the data that the file was written from, except that a file whose
/// record was not stored has no labels.
///
/// The places of a label, and those that say that it has too many, are looked
/// for in `view`'s listing here as there, by the same function. An ordinary
/// build answers through a [`table`](super::table) only.
#[cfg(any(test, feature = "test-seams"))]
pub(super) fn lookup_in(
    file: &PreparedFile,
    view: View<'_>,
    path: &str,
    range: Range<usize>,
) -> Result<Label, RecordError> {
    decide(file, view, path, range)
}

/// [`lookup_in`], for tests outside this crate.
#[cfg(feature = "test-seams")]
pub fn lookup_in_for_test(
    file: &PreparedFile,
    view: View<'_>,
    path: &str,
    range: Range<usize>,
) -> Result<Label, RecordError> {
    lookup_in(file, view, path, range)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::{Definition, IndexData, Occurrence};
    use super::*;

    #[test]
    fn no_read_is_made_past_the_size_the_file_had() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        fs::write(&path, b"0123456789").unwrap();
        // The file has more by now, and is read no further for it.
        let file = Sized {
            file: File::open(&path).unwrap(),
            len: 4,
            stamp: Stamp::default(),
        };
        let read = |n: usize, at: u64| {
            let mut b = vec![0; n];
            file.read(&mut b, at).ok().map(|()| b)
        };
        assert_eq!(read(4, 0).as_deref(), Some(&b"0123"[..]));
        assert_eq!(read(0, 4).as_deref(), Some(&b""[..]));
        for (n, at) in [(5, 0), (1, 4), (1, 9), (1, u64::MAX), (0, u64::MAX)] {
            assert_eq!(read(n, at), None, "{n} {at}");
        }
    }

    #[test]
    fn no_path_that_an_index_can_name_is_too_long() {
        let document = lanternfish_nav::scip::ScipLimits::default().path_bytes;
        assert_eq!(MAX_PATH_BYTES, MAX_ROOT_BYTES + 1 + document);
    }

    /// What cleanup may remove is of the exact shapes that are written.
    #[test]
    fn a_temporary_name_has_one_shape() {
        let dir = tempfile::tempdir().unwrap();
        let made: Vec<_> = (0..3)
            .map(|_| temp_in(dir.path(), EXTENSION).unwrap())
            .collect();
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names.len(), 3);
        for name in &names {
            assert!(is_temp(name, EXTENSION), "{name}");
            assert!(!is_temp(name, "scip.lfscip") && !is_file_name(name));
            assert!(!is_temp(&name[..name.len() - 1], EXTENSION));
            assert!(!is_temp(&format!("{name}0"), EXTENSION));
            assert!(!is_temp(&name.replace("lfprep-", "lfprep-G"), EXTENSION));
        }
        drop(made);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

        let good = file_name(&[0xab; 32]);
        assert!(is_file_name(&good));
        for bad in [&good[1..], &format!("0{good}"), &good.replace('a', "A")] {
            assert!(!is_file_name(bad), "{bad}");
        }
        for bad in ["x.lfprep", ".lfprep", "lfprep", ""] {
            assert!(!is_file_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_key_is_the_same_after_its_bytes() {
        for hex in ["0123456789abcdef0123456789abcdef01234567", &"f0".repeat(32)] {
            let key: BlobKey = hex.parse().unwrap();
            let (kind, bytes) = encode_key(&key);
            assert_eq!(decode_key(kind, &bytes), Some(key));
        }
        // A kind that is none; a SHA-1 id with more after it.
        assert_eq!(decode_key(0, &[0; 32]), None);
        assert_eq!(decode_key(3, &[0; 32]), None);
        assert_eq!(decode_key(1, &[1; 32]), None);
    }

    /// The name is of this kind of file and of no other.
    #[test]
    fn a_prepared_file_has_its_own_magic_and_extension() {
        assert!(file_name(&[0; 32]).ends_with("00.lfprep"));
        let dir = tempfile::tempdir().unwrap();
        let written = shape(1, 1, 1).write_file(dir.path()).unwrap();
        let bytes = fs::read(dir.path().join(file_name(&written.name))).unwrap();
        assert_eq!(&bytes[..8], b"LNFSPRP1");
    }

    fn id(n: usize) -> BlobKey {
        BlobKey::sha1(&format!("{n:040x}")).unwrap()
    }

    fn of_files(files: Vec<BoundFile>, definitions: Vec<Vec<Definition>>) -> Prepared {
        let listed = files.iter().map(|f| (f.path.clone(), f.content_id.clone()));
        let listing = super::super::Listing::new(listed).unwrap();
        let data = IndexData {
            files,
            definitions,
            dropped: BTreeMap::new(),
            unkept: 0,
        };
        Prepared {
            repo: "r".into(),
            commit: "c".into(),
            listing: *listing.identity(),
            indexes: vec![("x.scip".into(), Arc::new(data))],
            refused: Vec::new(),
        }
    }

    fn file(path: String, n: usize, occurrences: Vec<Occurrence>) -> BoundFile {
        BoundFile {
            path,
            content_id: id(n),
            digest: [0; 32],
            occurrences,
        }
    }

    fn occurrence(start: usize, symbol: usize, definition: bool) -> Occurrence {
        Occurrence {
            start: start as u32,
            len: 1,
            symbol: symbol as u32,
            definition,
        }
    }

    /// `symbols` with `places` each of their own in one file, each used once
    /// in every one of `documents`.
    fn shape(symbols: usize, places: usize, documents: usize) -> Prepared {
        let at = |s: usize, p: usize| (s * places + p) * 2;
        let defined = (0..symbols).flat_map(|s| (0..places).map(move |p| (s, p)));
        let defined = defined.map(|(s, p)| occurrence(at(s, p), s, true));
        let mut files = vec![file("def".into(), 0, defined.collect())];
        for d in 0..documents {
            let used = (0..symbols).map(|s| occurrence(s * 2, s, false));
            files.push(file(format!("use{d:04}"), d + 1, used.collect()));
        }
        let place = |start: usize| Definition {
            file: 0,
            start: start as u32,
            len: 1,
        };
        let definitions = (0..symbols)
            .map(|s| (0..places).map(|p| place(at(s, p))).collect())
            .collect();
        of_files(files, definitions)
    }

    #[test]
    fn a_file_is_linear_in_symbols_places_and_rows() {
        const SYMBOLS: usize = 40;
        const PLACES: usize = 100;
        const DOCUMENTS: usize = 128;
        let p = shape(SYMBOLS, PLACES, DOCUMENTS);
        let dir = tempfile::tempdir().unwrap();
        let written = p.write_file(dir.path()).unwrap();
        let rows = SYMBOLS * PLACES + SYMBOLS * DOCUMENTS;
        let paths = "def".len() + DOCUMENTS * "use0000".len();
        // A path is in its record and in the directory.
        let want = HEADER_LEN
            + (DOCUMENTS + 1) * (RECORD_FIXED + ENTRY_LEN)
            + 2 * paths
            + rows * ROW_LEN
            + SYMBOLS * LIST_LEN
            + SYMBOLS * PLACES * PLACE_LEN;
        assert_eq!(written.bytes, want as u64);
        let on_disk = fs::metadata(dir.path().join(file_name(&written.name))).unwrap();
        assert_eq!(on_disk.len(), written.bytes);
        // With its places in every record it was over this.
        let repeated = SYMBOLS * PLACES * DOCUMENTS * PLACE_LEN;
        println!("{want} bytes; the places alone were {repeated}");
        assert!(want * 20 < repeated);

        // The cap is on that very number, and is seen before the directory
        // is touched: this one does not even exist.
        let none = dir.path().join("none");
        let capped = |dir: &Path, cap| p.write_capped(dir, cap, &mut |_| true);
        assert!(matches!(
            capped(&none, written.bytes - 1),
            Err(WriteError::TooLarge)
        ));
        assert!(matches!(
            capped(&none, written.bytes),
            Err(WriteError::Io(_))
        ));
        let empty = tempfile::tempdir().unwrap();
        assert!(capped(empty.path(), written.bytes - 1).is_err());
        assert_eq!(fs::read_dir(empty.path()).unwrap().count(), 0);
        assert_eq!(capped(empty.path(), written.bytes).unwrap(), written);
    }

    /// Symbols that share all of their places, used in many documents.
    #[test]
    fn a_symbols_places_are_looked_at_once_however_often_it_is_used() {
        const SYMBOLS: usize = 500;
        const PLACES: usize = 100;
        const DOCUMENTS: usize = 700;
        let mut files = vec![];
        let all = |starts: usize, definition| {
            (0..starts)
                .flat_map(move |p| (0..SYMBOLS).map(move |s| occurrence(p * 2, s, definition)))
        };
        files.push(file("def".into(), 0, all(PLACES, true).collect()));
        for d in 0..DOCUMENTS {
            files.push(file(format!("use{d:04}"), d + 1, all(1, false).collect()));
        }
        let place = |p: usize| Definition {
            file: 0,
            start: p as u32 * 2,
            len: 1,
        };
        let places: Vec<_> = (0..PLACES).map(place).collect();
        let p = of_files(files, vec![places; SYMBOLS]);
        let dir = tempfile::tempdir().unwrap();
        let written = p.write_file(dir.path()).unwrap();
        let occurrences = SYMBOLS * PLACES + SYMBOLS * DOCUMENTS;
        let bound = SYMBOLS * PLACES + 2 * occurrences;
        let each_time = SYMBOLS * PLACES * (DOCUMENTS + 1);
        println!("{} steps of {bound}; were {each_time}", written.steps);
        assert!(written.steps > 0 && written.steps <= bound as u64);
        // One list, however many symbols have it.
        let path = dir.path().join(file_name(&written.name));
        let file = PreparedFile::open(&path, &written.name).unwrap();
        assert_eq!(file.header().lists, 1);
    }

    /// A symbol that only a file without a stored record has.
    #[test]
    fn a_list_that_no_stored_record_refers_to_is_not_in_the_file() {
        let rows = MAX_RECORD_BYTES / ROW_LEN;
        let used = (0..rows).map(|i| occurrence(i * 2, 0, i == 0)).collect();
        let place = Definition {
            file: 0,
            start: 0,
            len: 1,
        };
        let p = of_files(vec![file("big".into(), 0, used)], vec![vec![place]]);
        let dir = tempfile::tempdir().unwrap();
        let written = p.write_file(dir.path()).unwrap();
        assert_eq!(written.not_stored, 1);
        let want = HEADER_LEN + ENTRY_LEN + 3 + DROPPED_LEN;
        assert_eq!(written.bytes as usize, want);
    }
}

//! The prepared file: what [`Preparer::prepare`](super::Preparer::prepare)
//! keeps for one commit, on disk, and a bounded reader of it.
//!
//! [`Prepared::write_file`] writes it, [`PreparedFile`] reads it, and
//! [`lookup_in`] answers from it as [`lookup`](super::lookup) does from
//! memory. Nothing names, publishes, shares or deletes these files yet.
//!
//! ```text
//! 0    magic       [u8; 8] = b"LNFSSCP1"
//! 8    format      u32     = 1
//! 12   entries     u32     how many directory entries
//! 16   scheme      [u8; 32]
//! 48   binding     [u8; 32]
//! 80   entries_at  u64
//! 88   paths_at    u64     = entries_at + 92 * entries
//! 96   file_len    u64
//! 104  records     back to back, up to entries_at
//!      entries     entries x 92 bytes
//!      paths       back to back, up to file_len
//! ```
//!
//! All integers are little-endian, all paths UTF-8, and the lengths of
//! records and paths are u32. The entries and the paths are the
//! **directory**, strictly increasing by path. One entry:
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
//! rows u32, labels u32, places u32,
//! rows    x { start u32, len u32, label u32, definition u8 }
//! labels  x { end u32 }
//! places  x { entry u32, start u32, len u32 }
//! ```
//!
//! `digest` is the BLAKE3 of the bytes that the file was bound to. A row is
//! a range of the file and one of its labels; a range has a row for each
//! different label that any of the commit's indexes gives it, so that what
//! they come to is decided when it is asked, by the one function that
//! decides for memory too. A label is the places from the end of the label
//! before it to its own. The first may be without places: it is that of a
//! symbol with more than [`MAX_PLACES`]. The labels are different, in the order
//! of their places, and so are the rows.
//! A place is a range of the file that a directory entry names.
//!
//! # The name
//!
//! A file is named by a hash of its content: BLAKE3, in a domain of its own,
//! over the header, the BLAKE3 of the entries and the BLAKE3 of the paths.
//! The entries hold the BLAKE3 of every record, so the name fixes every byte
//! of the file. It is not the hash of the bytes in a row, so that opening a
//! file can check its name by reading the directory only, and one damaged
//! record is found when it is read and costs its own path only.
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
//!   ranges, and the places they lead to. All of these files are in the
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
//! # Reading
//!
//! A file is input like any other: a wrong size, offset, length, order or
//! hash is an error and never a panic, and every read is checked against the
//! size the file had when it was opened. Opening reads the directory once,
//! through buffers. A lookup holds one record, a few paths and its answer. A
//! file that is changed in place after it was opened can give
//! [`RecordError::Bad`] or, if both a record and its entry are rewritten,
//! other places: nothing here writes to a file under its final name.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::ops::Range;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use lanternfish_core::{BlobKey, HashAlgo};
use lanternfish_nav::scip_store::MAX_ROOT_BYTES;

use super::{BoundFile, Label, MAX_PLACES, Prepared, SCHEME, Said, Source, View, decide};
use crate::snapshot::fsync;
use crate::update::{test_fault, test_io_fault};

/// Most bytes of one record.
pub const MAX_RECORD_BYTES: usize = 4 << 20;
/// Most bytes of a prepared file.
pub const MAX_FILE_BYTES: u64 = 4 << 30;
/// Most bytes of a path: an index's root, a `/` and a document's path.
pub const MAX_PATH_BYTES: usize = MAX_ROOT_BYTES + 1 + 4096;
/// The extension of a prepared file's name.
const EXTENSION: &str = "lfscip";
/// What the name of a file that is being written begins with. One that a
/// crash left behind is garbage.
pub const TMP_PREFIX: &str = ".prepared-";

const MAGIC: [u8; 8] = *b"LNFSSCP1";
const FORMAT: u32 = 1;
const HEADER_LEN: usize = 104;
const ENTRY_LEN: usize = 92;
/// A record's bytes besides its path, rows, labels and places.
const RECORD_FIXED: usize = 4 + 1 + 32 + 32 + 3 * 4;
const ROW_LEN: usize = 13;
const LABEL_LEN: usize = 4;
const PLACE_LEN: usize = 12;
/// Bytes read at once while the directory is checked, of its entries and of
/// its paths each.
const BUFFER: usize = 64 << 10;

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

fn hash_at(b: &[u8], at: usize) -> [u8; 32] {
    b[at..at + 32].try_into().expect("32 bytes")
}

// ------------------------------------------------------------------ hashes

fn hash_fields(context: &str, fields: &[&[u8]]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key(context);
    for f in fields {
        h.update(&(f.len() as u64).to_le_bytes());
        h.update(f);
    }
    *h.finalize().as_bytes()
}

fn scheme() -> [u8; 32] {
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

fn binding(repo: &str, commit: &str, listing: &[u8; 32]) -> [u8; 32] {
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

fn name_hash(header: &[u8], entries: &blake3::Hash, paths: &blake3::Hash) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish scip prepared file v1");
    h.update(header);
    h.update(entries.as_bytes());
    h.update(paths.as_bytes());
    *h.finalize().as_bytes()
}

/// The file name of the prepared file whose name-hash is `name`.
pub fn file_name(name: &[u8; 32]) -> String {
    format!("{}.{EXTENSION}", blake3::Hash::from_bytes(*name).to_hex())
}

// ------------------------------------------------------------ header, entry

struct Header {
    entries: u32,
    scheme: [u8; 32],
    binding: [u8; 32],
    entries_at: u64,
    paths_at: u64,
    file_len: u64,
}

impl Header {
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
        };
        if h.scheme != scheme() {
            return Err("scheme");
        }
        if h.file_len != len {
            return Err("file length");
        }
        let entries_end = (u64::from(h.entries))
            .checked_mul(ENTRY_LEN as u64)
            .and_then(|n| n.checked_add(h.entries_at));
        if h.entries_at < HEADER_LEN as u64 || entries_end != Some(h.paths_at) || h.paths_at > len {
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

// ----------------------------------------------------------------- writing

/// Why a prepared file was not written. Nothing is left under a final name.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// It would be over [`MAX_FILE_BYTES`], or a path is over
    /// [`MAX_PATH_BYTES`].
    #[error("the prepared file would be too large")]
    TooLarge,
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
}

/// A temporary file, removed unless it was renamed.
struct Temp(Option<PathBuf>);

impl Drop for Temp {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// A new file in `dir` under a name that nothing else has.
fn temp_in(dir: &Path) -> io::Result<(File, Temp)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{TMP_PREFIX}{}-{n}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((f, Temp(Some(path)))),
            // Left by a process that had this one's number.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// A place as it is stored: a directory entry, a start and a length.
type At = (u32, u32, u32);

/// One file as the commit's indexes bound it: which index, and as what.
type Bound<'a> = Vec<(usize, &'a BoundFile)>;

impl Prepared {
    /// Write the prepared file of this data into the directory `dir`, under
    /// the name of its content: a temporary file, synced and renamed. A file
    /// that has the name already is replaced.
    pub fn write_file(&self, dir: &Path) -> Result<Written, WriteError> {
        let mut files: BTreeMap<&str, Bound> = BTreeMap::new();
        for (i, (_, data)) in self.indexes.iter().enumerate() {
            for f in &data.files {
                files.entry(&f.path).or_default().push((i, f));
            }
        }
        let number: HashMap<&str, u32> = files.keys().zip(0u32..).map(|(p, n)| (*p, n)).collect();

        test_io_fault("scip_prepared_create")?;
        let (file, mut temp) = temp_in(dir)?;
        let mut out = BufWriter::new(file);
        out.write_all(&[0; HEADER_LEN])?;
        let mut at = HEADER_LEN as u64;
        let (mut entries, mut paths) = (Vec::new(), Vec::new());
        let mut not_stored = 0;
        for (path, bound) in &files {
            if !(1..=MAX_PATH_BYTES).contains(&path.len()) {
                return Err(WriteError::TooLarge);
            }
            let record = self.record_of(path, bound, &number);
            let mut entry = Entry {
                path_at: paths.len() as u64,
                path_len: path.len() as u32,
                record_at: at,
                record_len: 0,
                content_id: bound[0].1.content_id.clone(),
                hash: [0; 32],
            };
            match record {
                Some(record) => {
                    entry.record_len = record.len() as u32;
                    entry.hash = record_hash(&record);
                    at += record.len() as u64;
                    // Seen before it is written: no disk is filled for a
                    // file that comes to nothing.
                    if at > MAX_FILE_BYTES {
                        return Err(WriteError::TooLarge);
                    }
                    out.write_all(&record)?;
                }
                None => not_stored += 1,
            }
            entry.encode(&mut entries);
            paths.extend_from_slice(path.as_bytes());
        }
        let paths_at = at + entries.len() as u64;
        let header = Header {
            entries: files.len() as u32,
            scheme: scheme(),
            binding: binding(&self.repo, &self.commit, &self.listing),
            entries_at: at,
            paths_at,
            file_len: paths_at + paths.len() as u64,
        };
        if header.file_len > MAX_FILE_BYTES {
            return Err(WriteError::TooLarge);
        }
        out.write_all(&entries)?;
        out.write_all(&paths)?;
        let encoded = header.encode();
        out.seek(SeekFrom::Start(0))?;
        out.write_all(&encoded)?;
        let file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
        file.sync_all()?;
        let name = name_hash(&encoded, &blake3::hash(&entries), &blake3::hash(&paths));
        test_fault("scip_prepared_tmp_written");
        if let Some(tmp) = &temp.0 {
            fs::rename(tmp, dir.join(file_name(&name)))?;
        }
        temp.0 = None;
        fsync(dir)?;
        Ok(Written {
            name,
            bytes: header.file_len,
            not_stored,
        })
    }

    /// The record of the file at `path`; none when it is over the cap.
    /// `number` is each path's place in the directory.
    fn record_of(&self, path: &str, bound: &Bound, number: &HashMap<&str, u32>) -> Option<Vec<u8>> {
        // Each different label, with a number of the order in which it was
        // met; and each symbol's, so that a list is looked at once. An empty
        // list is one of too many places.
        let mut labels: BTreeMap<Vec<At>, u32> = BTreeMap::new();
        let mut places = 0;
        let mut rows: Vec<(u32, u32, u32, bool)> = Vec::new();
        for (i, file) in bound {
            let data = &self.indexes[*i].1;
            let mut of_symbol: HashMap<u32, u32> = HashMap::new();
            for o in &file.occurrences {
                let label = match of_symbol.get(&o.symbol) {
                    Some(l) => *l,
                    None => {
                        let definitions = &data.definitions[o.symbol as usize][..];
                        let few = Some(definitions).filter(|d| d.len() <= MAX_PLACES);
                        let list: Vec<At> = few
                            .unwrap_or_default()
                            .iter()
                            .map(|d| {
                                let file = &data.files[d.file as usize];
                                (number[file.path.as_str()], d.start, d.len)
                            })
                            .collect();
                        let (new, len) = (labels.len() as u32, list.len());
                        let label = *labels.entry(list).or_insert_with(|| {
                            places += len;
                            new
                        });
                        // Each label is in the record once, so no more of an
                        // oversized one is made.
                        if labels.len() * LABEL_LEN + places * PLACE_LEN > MAX_RECORD_BYTES {
                            return None;
                        }
                        of_symbol.insert(o.symbol, label);
                        label
                    }
                };
                rows.push((o.start, o.len, label, o.definition));
            }
        }
        // The labels in order of what they are.
        let mut order = vec![0u32; labels.len()];
        for (n, met) in (0u32..).zip(labels.values()) {
            order[*met as usize] = n;
        }
        for r in &mut rows {
            r.2 = order[r.2 as usize];
        }
        // A range and label is there once, as a definition if any is one.
        rows.sort_unstable_by_key(|r| (r.0, r.1, r.2, !r.3));
        rows.dedup_by_key(|r| (r.0, r.1, r.2));

        let len = RECORD_FIXED
            + path.len()
            + rows.len() * ROW_LEN
            + labels.len() * LABEL_LEN
            + places * PLACE_LEN;
        if len > MAX_RECORD_BYTES {
            return None;
        }
        let first = bound[0].1;
        let (kind, key) = encode_key(&first.content_id);
        let mut out = Vec::with_capacity(len);
        out.extend((path.len() as u32).to_le_bytes());
        out.extend(path.as_bytes());
        out.push(kind);
        out.extend(key);
        out.extend(first.digest);
        for n in [rows.len(), labels.len(), places] {
            out.extend((n as u32).to_le_bytes());
        }
        for (start, len, label, definition) in rows {
            for v in [start, len, label] {
                out.extend(v.to_le_bytes());
            }
            out.push(u8::from(definition));
        }
        let mut end = 0u32;
        for list in labels.keys() {
            end += list.len() as u32;
            out.extend(end.to_le_bytes());
        }
        for (entry, start, len) in labels.keys().flatten() {
            for v in [entry, start, len] {
                out.extend(v.to_le_bytes());
            }
        }
        debug_assert_eq!(out.len(), len);
        Some(out)
    }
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
    /// Its record is not what was written.
    #[error("a bad record in a prepared file")]
    Bad,
    #[error("reading a prepared file: {0}")]
    Io(#[from] io::Error),
}

/// What a prepared file has for a path.
#[derive(Debug)]
pub enum Stored {
    /// No index bound a file there.
    None,
    /// Its record was over [`MAX_RECORD_BYTES`]: there are no labels.
    TooLarge,
    Record(Record),
}

/// A read that did not give the bytes asked for.
enum ReadError {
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

/// An open file and the size it had then. Every read is made here.
struct Sized {
    file: File,
    len: u64,
}

impl Sized {
    /// Fill `buf` from `at`. Nothing is read that is not within the file.
    fn read(&self, buf: &mut [u8], at: u64) -> Result<(), ReadError> {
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

/// The bytes `at..end` of a file, in order, hashed as they are read.
struct Stream<'a> {
    file: &'a Sized,
    at: u64,
    end: u64,
    buf: Vec<u8>,
    /// How much of `buf` was taken.
    taken: usize,
    hash: blake3::Hasher,
}

impl<'a> Stream<'a> {
    fn new(file: &'a Sized, at: u64, end: u64) -> Stream<'a> {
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
    fn next(&mut self, n: usize) -> Result<&[u8], ReadError> {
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
    fn finish(self) -> Option<blake3::Hash> {
        (self.at == self.end && self.taken == self.buf.len()).then(|| self.hash.finalize())
    }
}

/// An open prepared file. `Debug` shows a count.
pub struct PreparedFile {
    file: Sized,
    header: Header,
}

impl fmt::Debug for PreparedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedFile")
            .field("records", &self.header.entries)
            .finish_non_exhaustive()
    }
}

impl PreparedFile {
    /// Open the file at `path`, whose name-hash is to be `name`. Its header,
    /// size and whole directory are checked, and that they are what the name
    /// says; its records are when they are read. A link is not followed.
    pub fn open(path: &Path, name: &[u8; 32]) -> Result<PreparedFile, OpenError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)?;
        let about = file.metadata()?;
        if !about.file_type().is_file() {
            return Err(OpenError::Invalid("no regular file"));
        }
        let file = Sized {
            file,
            len: about.len(),
        };
        if file.len > MAX_FILE_BYTES {
            return Err(OpenError::Invalid("too large"));
        }
        let mut head = [0; HEADER_LEN];
        file.read(&mut head, 0)?;
        let header = Header::decode(&head, file.len).map_err(OpenError::Invalid)?;
        let (entries, paths) = check_directory(&file, &header)?;
        if name_hash(&head, &entries, &paths) != *name {
            return Err(OpenError::Invalid("not what its name says"));
        }
        Ok(PreparedFile { file, header })
    }

    /// What is stored for the file at `path`, with no check of who asks: see
    /// [`lookup_in`]. It holds that one record in memory.
    pub fn record(&self, path: &str) -> Result<Stored, RecordError> {
        let (mut low, mut high) = (0, self.header.entries);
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
                    let record = Record::parse(bytes, path, &entry, self.header.entries);
                    return record.map(Stored::Record).ok_or(RecordError::Bad);
                }
            }
        }
        Ok(Stored::None)
    }

    /// Entry `n` of the directory, and its path in `path`.
    fn entry(&self, n: u32, path: &mut String) -> Result<Entry, RecordError> {
        if n >= self.header.entries {
            return Err(RecordError::Bad);
        }
        let mut b = [0; ENTRY_LEN];
        let at = self.header.entries_at + u64::from(n) * ENTRY_LEN as u64;
        self.file.read(&mut b, at)?;
        let entry = Entry::decode(&b).ok_or(RecordError::Bad)?;
        let at = self.header.paths_at.checked_add(entry.path_at);
        let mut bytes = std::mem::take(path).into_bytes();
        bytes.clear();
        bytes.resize(entry.path_len as usize, 0);
        self.file.read(&mut bytes, at.ok_or(RecordError::Bad)?)?;
        *path = String::from_utf8(bytes).map_err(|_| RecordError::Bad)?;
        Ok(entry)
    }
}

/// Check every entry and path, and that each part of the file is where the
/// one before it ends. The hashes of the entries and of the paths.
fn check_directory(
    file: &Sized,
    header: &Header,
) -> Result<(blake3::Hash, blake3::Hash), OpenError> {
    let bad = OpenError::Invalid;
    let mut entries = Stream::new(file, header.entries_at, header.paths_at);
    let mut paths = Stream::new(file, header.paths_at, header.file_len);
    let (mut path_at, mut record_at) = (0u64, HEADER_LEN as u64);
    let mut last = Vec::new();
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
        if std::str::from_utf8(path).is_err() {
            return Err(bad("a path that is not UTF-8"));
        }
        last.clear();
        last.extend_from_slice(path);
    }
    if record_at != header.entries_at {
        return Err(bad("records' length"));
    }
    match (entries.finish(), paths.finish()) {
        (Some(e), Some(p)) => Ok((e, p)),
        _ => Err(bad("directory length")),
    }
}

/// One file's record, checked. `Debug` shows counts.
pub struct Record {
    bytes: Vec<u8>,
    content_id: BlobKey,
    digest: [u8; 32],
    rows: Range<usize>,
    labels: Range<usize>,
    places: Range<usize>,
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record")
            .field("bytes", &self.bytes.len())
            .field("rows", &(self.rows.len() / ROW_LEN))
            .finish_non_exhaustive()
    }
}

impl Record {
    /// `bytes` as the record of `path`, whose directory entry is `entry` of
    /// `entries`. None when it breaks any rule of the format.
    fn parse(bytes: Vec<u8>, path: &str, entry: &Entry, entries: u32) -> Option<Record> {
        let at = 4 + path.len();
        let fixed = bytes.get(..at + RECORD_FIXED - 4)?;
        if u32_at(fixed, 0) as usize != path.len() || &fixed[4..at] != path.as_bytes() {
            return None;
        }
        let content_id = decode_key(fixed[at], &hash_at(fixed, at + 1))?;
        let count = |n: usize| u32_at(fixed, at + 65 + n * 4) as usize;
        // Three counts of at most 2^32, times 13 at most: far from a u64's end.
        let rows = fixed.len()..fixed.len().checked_add(count(0).checked_mul(ROW_LEN)?)?;
        let labels = rows.end..rows.end.checked_add(count(1).checked_mul(LABEL_LEN)?)?;
        let places = labels.end..labels.end.checked_add(count(2).checked_mul(PLACE_LEN)?)?;
        if content_id != entry.content_id || places.end != bytes.len() {
            return None;
        }
        let record = Record {
            digest: hash_at(&bytes, at + 33),
            content_id,
            rows,
            labels,
            places,
            bytes,
        };
        record.is_sound(entries).then_some(record)
    }

    /// Whether the rows, labels and places are as they are written.
    fn is_sound(&self, entries: u32) -> bool {
        let labels = self.labels.len() / LABEL_LEN;
        let places = self.places.len() / PLACE_LEN;
        let mut last = None;
        let rows = self.rows_from(0).all(|(start, len, label, role)| {
            let after = last.replace((start, len, label)) < Some((start, len, label));
            after && role <= 1 && (label as usize) < labels && start.checked_add(len).is_some()
        });
        let mut from = 0;
        let ends = (0..labels).all(|l| {
            let end = u32_at(&self.bytes[self.labels.clone()], l * LABEL_LEN) as usize;
            let ok = (from..=from + MAX_PLACES).contains(&end) && end <= places;
            from = end;
            ok
        });
        // In order, so different, and only the first can be without places.
        rows && ends
            && from == places
            && (1..labels as u32).all(|l| self.list(l - 1).lt(self.list(l)))
            && (0..places).all(|p| {
                let (entry, start, len) = self.place(p);
                entry < entries && start.checked_add(len).is_some()
            })
    }

    /// The rows from the `n`th on.
    fn rows_from(&self, n: usize) -> impl Iterator<Item = (u32, u32, u32, u8)> {
        let rows = &self.bytes[self.rows.clone()][n * ROW_LEN..];
        rows.chunks_exact(ROW_LEN)
            .map(|r| (u32_at(r, 0), u32_at(r, 4), u32_at(r, 8), r[12]))
    }

    fn place(&self, n: usize) -> At {
        let p = &self.bytes[self.places.clone()][n * PLACE_LEN..];
        (u32_at(p, 0), u32_at(p, 4), u32_at(p, 8))
    }

    /// Which places are those of `label`.
    fn places_of(&self, label: u32) -> Range<usize> {
        let ends = &self.bytes[self.labels.clone()];
        let end = |l: usize| u32_at(ends, l * LABEL_LEN) as usize;
        let label = label as usize;
        let from = label.checked_sub(1).map_or(0, end);
        from..end(label)
    }

    /// The places of `label`.
    fn list(&self, label: u32) -> impl Iterator<Item = At> {
        self.places_of(label).map(|p| self.place(p))
    }

    /// The first two labels of exactly `range`. No more can change what it
    /// comes to: labels are different, and the one of too many places is
    /// the first of all.
    fn labels_at(&self, range: &Range<usize>) -> Vec<u32> {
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

    /// The content id of the file that was bound.
    pub fn content_id(&self) -> &BlobKey {
        &self.content_id
    }

    /// BLAKE3 of the bytes that were bound.
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }

    /// Bytes of the record.
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// Each labelled range, in order, and whether it is a definition: once
    /// for each different label.
    pub fn ranges(&self) -> impl Iterator<Item = (Range<usize>, bool)> {
        self.rows_from(0)
            .map(|(start, len, _, role)| (start as usize..start as usize + len as usize, role == 1))
    }
}

// ------------------------------------------------------------------ lookup

impl Source for PreparedFile {
    type Error = RecordError;
    type List<'a> = (Rc<Record>, u32);

    fn is_of(&self, view: View<'_>) -> bool {
        self.header.binding == binding(view.repo, view.commit, &view.listing.identity)
    }

    fn said(
        &self,
        path: &str,
        range: &Range<usize>,
    ) -> Result<Said<(Rc<Record>, u32)>, RecordError> {
        let record = match self.record(path)? {
            Stored::Record(r) => Rc::new(r),
            // The writer's count tells the operator of the second.
            Stored::None | Stored::TooLarge => return Ok(Said::default()),
        };
        let labels = record.labels_at(range);
        Ok(Said {
            bound: vec![record.content_id.clone()],
            lists: labels.into_iter().map(|l| (record.clone(), l)).collect(),
        })
    }

    fn too_many(&self, (record, label): &(Rc<Record>, u32)) -> bool {
        record.places_of(*label).is_empty()
    }

    fn same(&self, a: &(Rc<Record>, u32), b: &(Rc<Record>, u32)) -> bool {
        a.0.list(a.1).eq(b.0.list(b.1))
    }

    fn all(
        &self,
        (record, label): &(Rc<Record>, u32),
        ok: &mut dyn FnMut(&str, &BlobKey, Range<usize>) -> bool,
    ) -> Result<bool, RecordError> {
        let mut path = String::new();
        // The entry whose path that is.
        let mut read: Option<(u32, Entry)> = None;
        for p in record.places_of(*label) {
            let (n, start, len) = record.place(p);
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
/// A label with too many places has none in the file, so their files are not
/// looked for in the listing again: `view` has the very listing that they
/// were bound in, or nothing is said at all.
pub fn lookup_in(
    file: &PreparedFile,
    view: View<'_>,
    path: &str,
    range: Range<usize>,
) -> Result<Label, RecordError> {
    decide(file, view, path, range)
}

#[cfg(test)]
mod tests {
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
}

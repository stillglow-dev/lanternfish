//! Precise navigation data: from an index store to the data of one commit
//! of one repository.
//!
//! [`Preparer::prepare`] reads the indexes that a store
//! ([`lanternfish_nav::scip_store`]) has for a commit and binds them to the
//! commit's files as a generation lists them. [`lookup`] says what a range
//! of a file is defined by. [`prepared`] is the same data on disk, and
//! [`table`] says which of those files serve which commits. [`publish`] puts
//! both in place with a segment. [`preparer`] decides what is prepared and
//! asked for. Nothing is served yet.
//!
//! # What holds
//!
//! - An index file is content of the commit it is filed under, disclosed to
//!   every reader of that commit, as a checked-in generated file would be.
//! - The result is a pure function of the accepted indexes' bytes and roots
//!   and the commit's [`Listing`]. No other repository or commit enters, nor
//!   the order in which things arrived, nor what was refused elsewhere. An
//!   index serves the commit it is filed under and no other, whatever their
//!   trees have in common.
//! - A definition's place is checked again when it is asked for: a path must
//!   be in the listing asked about, with the content id it was bound to.
//!   [`lookup`] is the only way to a place.
//! - No symbol string is kept. A symbol is a number, given in order of its
//!   definitions' places, and only symbols with a definition have one.
//!
//! # What is kept
//!
//! A document is of the file at the index's root plus its path, in the
//! listing and never in git: a file the generation withholds is no file. It
//! is dropped whole for the reasons in [`Dropped`], and the index is refused
//! for those in [`Refusal`].
//!
//! An occurrence is kept only if it is a whole token whose bytes are those
//! at a definition of its symbol, in a document of the same index file that
//! was bound; a `local` symbol means nothing outside its document. So an
//! alias has no label. A whole token is a longest run of ASCII letters,
//! digits, `_`, `$` and bytes over 0x7F; an operator is none.
//!
//! Where labels of one range name different places, in one index or in two,
//! there is no label.
//!
//! A bad index can put a wrong label on a row. It cannot add, remove or move
//! a row. **Known limit:** without the document's text, a document made from
//! a neighbouring commit can fit the file by chance of its ranges, and then
//! put the wrong definition on an equal name.
//!
//! # Reading, in this slice
//!
//! An index is read into memory once and hashed there, and those bytes are
//! what is decoded. That happens in this process, under the reader's limits
//! ([`ScipLimits`]), which count things and do not bound the decoder's
//! memory. A separate worker process, a spool file and staging on disk are
//! later slices.
//!
//! The unit of preparation, reuse and refusal is one whole index. Its bytes
//! are read and hashed every time, so that what is remembered never hides a
//! file that changed; only the decoding and binding are saved.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::fmt;
use std::io::Read;
use std::ops::Range;
use std::sync::{Arc, Weak};

use lanternfish_core::BlobKey;
use lanternfish_nav::scip::{
    self, DropReason, Lines, PositionEncoding, ScipDocument, ScipError, ScipLimits, TextEncoding,
    role,
};
use lanternfish_nav::scip_store::{self, DirStore, Found, ListedIndex, StoreError, Wait};
use sha2::{Digest, Sha256};

// Beside this file: this crate's sources are in one directory.
#[path = "scip_prepared.rs"]
pub mod prepared;
#[path = "scip_preparer.rs"]
pub mod preparer;
#[path = "scip_publish.rs"]
pub mod publish;
#[path = "scip_table.rs"]
pub mod table;

/// Most definitions of one index.
pub const MAX_DEFINITIONS: usize = 5_000_000;
/// Most bytes of prepared data of one commit.
pub const MAX_COMMIT_BYTES: usize = 1 << 30;
/// Most bytes of a file that a document is bound to.
pub const MAX_BLOB_BYTES: usize = 16 << 20;
/// Most places of one label. One with more is [`Label::TooMany`].
pub const MAX_PLACES: usize = 1000;

/// The rules above and their limits. A change to either is another scheme.
const SCHEME: &str = "scip-bind-2";

/// The limits of a preparation. Production uses the default ones only.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub reader: ScipLimits,
    pub definitions: usize,
    pub commit_bytes: usize,
    pub blob_bytes: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            reader: ScipLimits::default(),
            definitions: MAX_DEFINITIONS,
            commit_bytes: MAX_COMMIT_BYTES,
            blob_bytes: MAX_BLOB_BYTES,
        }
    }
}

// ----------------------------------------------------------------- listing

/// A commit's files in a generation, as (path, content id). What is in it
/// depends on the generation's content rules, never on a caller.
///
/// **The content id must be a content address:** one id, the same bytes, on
/// every read. What is remembered of an index is found again by the paths
/// and ids alone, and nothing is read then. [`BlobKey`] is that: git's object
/// id, a hash of the content (`crates/lanternfish-core/src/blob.rs:70`), which
/// a generation gives for a document as `Generation::blob_key`
/// (`crates/lanternfish-index/src/generation.rs:952`). An engine-local number
/// such as `BlobId` is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// (path, content id), by path.
    files: Vec<(String, BlobKey)>,
    identity: [u8; 32],
}

impl Listing {
    /// The listing of `files`, in any order; none when a path is there
    /// twice.
    pub fn new(files: impl IntoIterator<Item = (String, BlobKey)>) -> Option<Listing> {
        let mut files: Vec<_> = files.into_iter().collect();
        files.sort_unstable();
        if files.windows(2).any(|w| w[0].0 == w[1].0) {
            return None;
        }
        let mut h = blake3::Hasher::new_derive_key("lanternfish scip listing v1");
        h.update(&(files.len() as u64).to_le_bytes());
        for (path, content_id) in &files {
            for part in [path, &content_id.to_string()] {
                h.update(&(part.len() as u64).to_le_bytes());
                h.update(part.as_bytes());
            }
        }
        let identity = *h.finalize().as_bytes();
        Some(Listing { files, identity })
    }

    /// The content id of the file at `path`.
    pub fn content_id(&self, path: &str) -> Option<&BlobKey> {
        let at = self.files.binary_search_by(|f| f.0.as_str().cmp(path));
        at.ok().map(|i| &self.files[i].1)
    }

    /// A hash of every (path, content id), each length first.
    pub fn identity(&self) -> &[u8; 32] {
        &self.identity
    }
}

/// One commit of one repository as one generation lists it: what is prepared
/// and what is asked about. Make it once, from one row, and pass it whole:
/// its three parts belong together (see [`lookup`]).
#[derive(Debug, Clone, Copy)]
pub struct View<'a> {
    repo: &'a str,
    commit: &'a str,
    listing: &'a Listing,
}

impl<'a> View<'a> {
    /// `listing` is the generation's listing of `commit` in `repo`.
    pub fn new(repo: &'a str, commit: &'a str, listing: &'a Listing) -> View<'a> {
        View {
            repo,
            commit,
            listing,
        }
    }
}

// ----------------------------------------------------------------- results

/// Why a document of an index is not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Dropped {
    /// The listing has no file at its path.
    NoFile,
    /// It has a text, and that is not the file.
    OtherText,
    /// A range that is none, or does not land in the file.
    BadRange,
    /// It does not say what its positions count, and a range is after a
    /// character that the encodings count differently. Where every encoding
    /// fails the range, it is [`Dropped::BadRange`].
    UnknownEncoding,
    /// A range on a line that is not UTF-8, counted in UTF-16 or UTF-32.
    NotUtf8,
    /// A range that indexers count differently: on the first line after a
    /// byte-order mark, or on or after a line with a lone `\r`, U+0085,
    /// U+2028 or U+2029.
    LineConvention,
    /// Over a limit of one document or of its file.
    TooMany,
    BadPath,
    DuplicatePath,
    BadSymbol,
    BadEncoding,
}

/// Why a whole index is not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusal {
    /// Its bytes are no SCIP index.
    NotAnIndex,
    /// It says its files are UTF-16, or something the schema does not name.
    TextEncoding,
    /// More than one in ten of its documents that have a file are
    /// [`Dropped::OtherText`] or [`Dropped::BadRange`]: it is of other files.
    Stale,
    /// Over a limit of a whole index.
    TooLarge,
}

/// Why nothing of a commit is used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// Its indexes come to more than [`MAX_COMMIT_BYTES`]. With the name and
    /// reason of each index refused before that was seen.
    TooLarge(Vec<(String, Refusal)>),
    /// Every index was refused: each one's name and why.
    Indexes(Vec<(String, Refusal)>),
}

/// What a commit's indexes came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// There is no index for this commit.
    None,
    /// The store's copy is not whole, or not yet.
    Waiting(Wait),
    Refused(Refused),
    Prepared(Prepared),
}

/// Why nothing could be said about a commit.
#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error("the index store: {0:?}")]
    Store(StoreError),
    /// A listed blob could not be read, or one content id had two contents.
    #[error("a listed blob: {0}")]
    Blob(anyhow::Error),
}

/// One kept occurrence: a byte range of its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Occurrence {
    pub start: u32,
    pub len: u32,
    /// An index into [`IndexData::definitions`].
    pub symbol: u32,
    pub definition: bool,
}

/// A file that a document was bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundFile {
    pub path: String,
    pub content_id: BlobKey,
    /// BLAKE3 of the bytes it was bound to.
    pub digest: [u8; 32],
    /// Sorted; a range and symbol once.
    pub occurrences: Vec<Occurrence>,
}

/// Where a symbol is defined: a range of [`IndexData::files`]`[file]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Definition {
    pub file: u32,
    pub start: u32,
    pub len: u32,
}

/// What is kept of one index.
#[derive(Debug, PartialEq, Eq)]
pub struct IndexData {
    /// By path.
    pub files: Vec<BoundFile>,
    /// Each symbol's definitions, in order.
    pub definitions: Vec<Vec<Definition>>,
    /// Documents not used, by reason. For the operator's log only, never to
    /// be served: [`Dropped::NoFile`] counts files that are withheld.
    pub dropped: BTreeMap<Dropped, u64>,
    /// Occurrences of bound documents that are not kept. For the operator's
    /// log only, as `dropped` is.
    pub unkept: u64,
}

impl IndexData {
    fn file(&self, path: &str) -> Option<&BoundFile> {
        let at = self.files.binary_search_by(|f| f.path.as_str().cmp(path));
        at.ok().map(|i| &self.files[i])
    }

    /// The memory this takes, near enough, and the same for equal data.
    fn bytes(&self) -> usize {
        let files = self.files.iter().map(|f| {
            size_of::<BoundFile>()
                + f.path.len()
                + f.content_id.oid().len()
                + f.occurrences.len() * size_of::<Occurrence>()
        });
        let definitions = self
            .definitions
            .iter()
            .map(|d| size_of::<Vec<Definition>>() + d.len() * size_of::<Definition>());
        files.sum::<usize>() + definitions.sum::<usize>()
    }
}

/// The precise data of one commit of one repository. Its places come out of
/// [`lookup`] only; `Debug` shows counts.
#[derive(Clone, PartialEq, Eq)]
pub struct Prepared {
    repo: String,
    commit: String,
    listing: [u8; 32],
    indexes: Vec<(String, Arc<IndexData>)>,
    refused: Vec<(String, Refusal)>,
}

impl Prepared {
    /// The indexes used, by name, with every path and place and no check of
    /// the listing (tests).
    #[cfg(feature = "test-seams")]
    pub fn indexes(&self) -> impl Iterator<Item = (&str, &IndexData)> {
        self.indexes.iter().map(|(n, d)| (n.as_str(), &**d))
    }

    /// How many documents of each index used were dropped, by reason. For
    /// the operator's log only, never to be served: [`Dropped::NoFile`]
    /// counts files that are withheld.
    pub fn dropped(&self) -> impl Iterator<Item = (&str, &BTreeMap<Dropped, u64>)> {
        self.indexes.iter().map(|(n, d)| (n.as_str(), &d.dropped))
    }

    /// BLAKE3 of the bytes that the file at `path` was bound to; none when no
    /// index bound it or `view` is not what was prepared.
    pub fn content_digest(&self, view: View<'_>, path: &str) -> Option<&[u8; 32]> {
        if !self.is_of(view) {
            return None;
        }
        self.indexes
            .iter()
            .find_map(|(_, d)| d.file(path))
            .map(|f| &f.digest)
    }

    /// Whether each content id was bound to the same bytes everywhere, in
    /// data made now and in data that was held.
    fn one_content_per_id(&self) -> bool {
        let mut seen: HashMap<&BlobKey, &[u8; 32]> = HashMap::new();
        let mut files = self.indexes.iter().flat_map(|(_, d)| &d.files);
        files.all(|f| *seen.entry(&f.content_id).or_insert(&f.digest) == &f.digest)
    }

    /// The indexes not used, by name.
    pub fn refused(&self) -> &[(String, Refusal)] {
        &self.refused
    }
}

impl fmt::Debug for Prepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prepared")
            .field("indexes", &self.indexes.len())
            .field("refused", &self.refused.len())
            .finish_non_exhaustive()
    }
}

/// What a call of [`Preparer::prepare`] found out on the way, for the
/// operator's log. It depends on symbols' names, so it is no part of
/// [`Prepared`] and is never stored or served.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The indexes that this call bound, by name. One whose data was still
    /// held is not here.
    pub bound: Vec<IndexReport>,
}

/// One index in a [`Report`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexReport {
    pub name: String,
    /// Kept definitions whose bytes are not their symbol's own name.
    pub renamed: u64,
    /// Bytes of tokens that were hashed: at most those of the files.
    pub token_bytes: u64,
}

// --------------------------------------------------------------- preparing

/// Reads a listed index whole, as [`scip_store::Commit::read`] does.
type ReadIndex<'a> = dyn FnMut(&ListedIndex) -> Result<Option<Vec<u8>>, StoreError> + 'a;

/// Everything one index's data depends on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    repo: String,
    commit: String,
    sha256: [u8; 32],
    root: String,
    scheme: &'static str,
    listing: [u8; 32],
}

/// Everything the refusal of a whole commit depends on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CommitKey {
    repo: String,
    commit: String,
    scheme: &'static str,
    listing: [u8; 32],
    /// Each index's name, size, hash and root, by name.
    indexes: Vec<(String, u64, [u8; 32], String)>,
}

/// Prepares commits. It remembers, in memory, which indexes and commits were
/// refused, and shares the data of those that are still held somewhere.
/// `Debug` shows counts: the keys name every repository.
#[derive(Default)]
pub struct Preparer {
    limits: Limits,
    refused: HashMap<Key, Refusal>,
    /// The commits over [`Limits::commit_bytes`], with the indexes refused
    /// before that was seen.
    over: HashMap<CommitKey, Vec<(String, Refusal)>>,
    prepared: HashMap<Key, Weak<IndexData>>,
}

impl fmt::Debug for Preparer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Preparer")
            .field("refused", &self.refused.len())
            .field("over", &self.over.len())
            .field("prepared", &self.prepared.len())
            .finish_non_exhaustive()
    }
}

impl Preparer {
    pub fn new() -> Preparer {
        Preparer::default()
    }

    /// With other limits than production's (tests).
    #[cfg(feature = "test-seams")]
    pub fn with_limits(limits: Limits) -> Preparer {
        Preparer {
            limits,
            ..Preparer::default()
        }
    }

    /// Forget what was remembered of `commit` of `repo`. The caller says so
    /// when it no longer serves the commit: nothing else bounds the memory.
    pub fn forget(&mut self, repo: &str, commit: &str) {
        let other = |k: &Key| k.repo != repo || k.commit != commit;
        self.refused.retain(|k, _| other(k));
        self.prepared.retain(|k, _| other(k));
        self.over
            .retain(|k, _| k.repo != repo || k.commit != commit);
    }

    /// The precise data of `view`, and what the operator may log of making
    /// it.
    ///
    /// `read_blob` opens the content of a listed id, which must be the same
    /// bytes every time ([`Listing`]): data that is still held is given again
    /// without reading any. No more than one byte over [`MAX_BLOB_BYTES`] is
    /// read of it.
    pub fn prepare<R: Read>(
        &mut self,
        store: &DirStore,
        view: View<'_>,
        read_blob: impl FnMut(&BlobKey) -> anyhow::Result<R>,
    ) -> Result<(Outcome, Report), PrepareError> {
        let found = store.commit(view.repo, view.commit);
        let filed = match found.map_err(PrepareError::Store)? {
            Found::None => return Ok((Outcome::None, Report::default())),
            Found::Waiting(w) => return Ok((Outcome::Waiting(w), Report::default())),
            Found::Ready(c) => c,
        };
        let mut read_index = |index: &ListedIndex| filed.read(&index.name);
        self.prepare_filed(&filed, view, &mut read_index, read_blob)
    }

    /// As [`prepare`](Self::prepare), of what the store gave for the commit:
    /// `filed`, whose files `read_index` reads as [`scip_store::Commit::read`]
    /// does. So the caller knows which manifest the data is of.
    fn prepare_filed<R: Read>(
        &mut self,
        filed: &scip_store::Commit,
        view: View<'_>,
        read_index: &mut ReadIndex<'_>,
        mut read_blob: impl FnMut(&BlobKey) -> anyhow::Result<R>,
    ) -> Result<(Outcome, Report), PrepareError> {
        let most = self.limits.blob_bytes as u64;
        let mut read = |id: &BlobKey| {
            let mut bytes = Vec::new();
            let blob = read_blob(id)?;
            blob.take(most.saturating_add(1)).read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        let mut report = Report::default();
        let outcome = self.outcome(filed, view, read_index, &mut read, &mut report)?;
        Ok((outcome, report))
    }

    fn outcome(
        &mut self,
        filed: &scip_store::Commit,
        view: View<'_>,
        read_index: &mut ReadIndex<'_>,
        read_blob: &mut dyn FnMut(&BlobKey) -> anyhow::Result<Vec<u8>>,
        report: &mut Report,
    ) -> Result<Outcome, PrepareError> {
        let View {
            repo,
            commit,
            listing,
        } = view;
        let key = CommitKey {
            repo: repo.to_string(),
            commit: commit.to_string(),
            scheme: SCHEME,
            listing: listing.identity,
            indexes: filed
                .indexes()
                .map(|i| (i.name.clone(), i.bytes, i.sha256, i.root.clone()))
                .collect(),
        };
        // The files are still read below: one may have changed.
        let known = self.over.get(&key).cloned();
        let mut out = Prepared {
            repo: repo.to_string(),
            commit: commit.to_string(),
            listing: listing.identity,
            indexes: Vec::new(),
            refused: Vec::new(),
        };
        let mut bytes_kept = 0usize;
        let mut over = known.is_some();
        for index in filed.indexes() {
            if index.bytes > self.limits.reader.index_bytes as u64 {
                // Not read, so not hashed: nothing of it is used.
                out.refused.push((index.name.clone(), Refusal::TooLarge));
                continue;
            }
            // One read: what is hashed here is what is decoded below.
            let bytes = read_index(index).map_err(PrepareError::Store)?;
            let whole = bytes.filter(|b| Sha256::digest(b)[..] == index.sha256);
            let Some(bytes) = whole else {
                return Ok(Outcome::Waiting(Wait::NotWhole));
            };
            // A commit over its limit still waits for the files after.
            if over {
                continue;
            }
            match self.index(view, index, &bytes, read_blob, report)? {
                Ok(data) => {
                    bytes_kept = bytes_kept.saturating_add(data.bytes());
                    out.indexes.push((index.name.clone(), data));
                    if bytes_kept > self.limits.commit_bytes {
                        over = true;
                        out.indexes.clear();
                    }
                }
                Err(why) => out.refused.push((index.name.clone(), why)),
            }
        }
        Ok(if over {
            let refused = known.unwrap_or(out.refused);
            self.over.insert(key, refused.clone());
            Outcome::Refused(Refused::TooLarge(refused))
        } else if !out.indexes.is_empty() {
            if !out.one_content_per_id() {
                let e = anyhow::anyhow!("one content id with two contents");
                return Err(PrepareError::Blob(e));
            }
            Outcome::Prepared(out)
        } else if !out.refused.is_empty() {
            Outcome::Refused(Refused::Indexes(out.refused))
        } else {
            // A manifest without an index.
            Outcome::None
        })
    }

    /// One index, whose `bytes` are those its manifest names.
    fn index(
        &mut self,
        view: View<'_>,
        index: &ListedIndex,
        bytes: &[u8],
        read_blob: &mut dyn FnMut(&BlobKey) -> anyhow::Result<Vec<u8>>,
        report: &mut Report,
    ) -> Result<Result<Arc<IndexData>, Refusal>, PrepareError> {
        let key = Key {
            repo: view.repo.to_string(),
            commit: view.commit.to_string(),
            sha256: index.sha256,
            root: index.root.clone(),
            scheme: SCHEME,
            listing: view.listing.identity,
        };
        if let Some(why) = self.refused.get(&key) {
            return Ok(Err(*why));
        }
        if let Some(data) = self.prepared.get(&key).and_then(Weak::upgrade) {
            return Ok(Ok(data));
        }
        let made = bind_index(bytes, &index.root, view.listing, &self.limits, read_blob)
            .map_err(PrepareError::Blob)?;
        Ok(match made {
            Ok((data, made)) => {
                report.bound.push(IndexReport {
                    name: index.name.clone(),
                    ..made
                });
                let data = Arc::new(data);
                self.prepared.retain(|_, d| d.strong_count() > 0);
                self.prepared.insert(key, Arc::downgrade(&data));
                Ok(data)
            }
            Err(why) => {
                self.refused.insert(key, why);
                Err(why)
            }
        })
    }
}

/// An occurrence that is a whole token, before its symbol's definitions are
/// known. `symbol` and `token` are numbers of this one index.
struct Row {
    start: u32,
    len: u32,
    symbol: u32,
    token: u32,
    definition: bool,
}

/// The symbols and tokens of one index, as numbers.
#[derive(Default)]
struct Names {
    /// Of symbols that mean the same in every document.
    global: HashMap<String, u32>,
    /// Each symbol's own name, where it has one.
    own: Vec<Option<String>>,
    tokens: HashMap<Box<[u8]>, u32>,
    /// Bytes of tokens looked up, each hashed and compared once then.
    token_bytes: u64,
}

impl Names {
    /// The number of `symbol`; `local` has those of the document at hand.
    fn symbol<'d>(&mut self, symbol: &'d str, local: &mut HashMap<&'d str, u32>) -> u32 {
        let new = self.own.len() as u32;
        let known = if is_local(symbol) {
            local.get(symbol)
        } else {
            self.global.get(symbol)
        };
        if let Some(n) = known {
            return *n;
        }
        if is_local(symbol) {
            local.insert(symbol, new);
        } else {
            self.global.insert(symbol.to_string(), new);
        }
        self.own.push(own_name(symbol));
        new
    }

    fn token(&mut self, token: &[u8]) -> u32 {
        self.token_bytes += token.len() as u64;
        if let Some(n) = self.tokens.get(token) {
            return *n;
        }
        let new = self.tokens.len() as u32;
        self.tokens.insert(token.into(), new);
        new
    }
}

/// A document bound, with the rows that may be kept.
struct BoundDoc {
    path: String,
    content_id: BlobKey,
    digest: [u8; 32],
    rows: Vec<Row>,
}

/// Bind an index made in `root` to the files of `listing`. The report has no
/// name yet.
fn bind_index(
    bytes: &[u8],
    root: &str,
    listing: &Listing,
    limits: &Limits,
    read_blob: &mut dyn FnMut(&BlobKey) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<Result<(IndexData, IndexReport), Refusal>> {
    let read = match scip::read(bytes, &limits.reader) {
        Ok(r) => r,
        Err(ScipError::TooLarge(_)) => return Ok(Err(Refusal::TooLarge)),
        Err(_) => return Ok(Err(Refusal::NotAnIndex)),
    };
    if matches!(
        read.text_encoding,
        TextEncoding::Utf16 | TextEncoding::Unknown
    ) {
        return Ok(Err(Refusal::TextEncoding));
    }
    let definitions = read
        .documents
        .iter()
        .flat_map(|d| &d.occurrences)
        .filter(|o| o.roles & role::DEFINITION != 0);
    if definitions.count() > limits.definitions {
        return Ok(Err(Refusal::TooLarge));
    }

    let place = |path: &str| match root {
        "" => path.to_string(),
        _ => format!("{root}/{path}"),
    };
    let mut dropped: BTreeMap<Dropped, u64> = BTreeMap::new();
    let (mut with_file, mut of_other_files) = (0u64, 0u64);
    let mut drop = |why: Dropped, has_file: bool| {
        *dropped.entry(why).or_default() += 1;
        if has_file {
            with_file += 1;
            of_other_files += u64::from(matches!(why, Dropped::OtherText | Dropped::BadRange));
        }
    };
    for d in &read.dropped {
        let why = match d.reason {
            DropReason::BadPath => Dropped::BadPath,
            DropReason::DuplicatePath => Dropped::DuplicatePath,
            DropReason::BadRange => Dropped::BadRange,
            DropReason::BadSymbol => Dropped::BadSymbol,
            DropReason::BadEncoding => Dropped::BadEncoding,
            DropReason::TooMany => Dropped::TooMany,
        };
        let path = d.path.as_deref().filter(|_| why != Dropped::BadPath);
        match path.map(|p| listing.content_id(&place(p))) {
            Some(None) => drop(Dropped::NoFile, false),
            Some(Some(_)) => drop(why, true),
            None => drop(why, false),
        }
    }

    let mut names = Names::default();
    let mut unkept = 0u64;
    let mut bound: Vec<BoundDoc> = Vec::new();
    for doc in read.documents {
        let path = place(&doc.path);
        let Some(content_id) = listing.content_id(&path) else {
            drop(Dropped::NoFile, false);
            continue;
        };
        let content = read_blob(content_id)?;
        match bind_document(&doc, &content, limits, &mut names) {
            Ok(rows) => {
                unkept += (doc.occurrences.len() - rows.len()) as u64;
                bound.push(BoundDoc {
                    path,
                    content_id: content_id.clone(),
                    digest: *blake3::hash(&content).as_bytes(),
                    rows,
                });
            }
            Err(why) => drop(why, true),
        }
    }
    with_file += bound.len() as u64;
    if of_other_files * 10 > with_file {
        return Ok(Err(Refusal::Stale));
    }
    bound.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(Ok(keep(bound, names, dropped, unkept)))
}

/// The rows of `doc` that are whole tokens of `content`.
fn bind_document(
    doc: &ScipDocument,
    content: &[u8],
    limits: &Limits,
    names: &mut Names,
) -> Result<Vec<Row>, Dropped> {
    if content.len() > limits.blob_bytes {
        return Err(Dropped::TooMany);
    }
    let symbols: HashSet<&str> = doc.occurrences.iter().map(|o| o.symbol.as_str()).collect();
    if symbols.len() > limits.reader.doc_symbols {
        return Err(Dropped::TooMany);
    }
    if doc.text.is_some_and(|t| !t.is(content)) {
        return Err(Dropped::OtherText);
    }
    check_lines(doc, content)?;
    let mut at = Vec::with_capacity(doc.occurrences.len());
    for (i, r) in byte_ranges(doc, content)?.into_iter().enumerate() {
        at.push((r.start, r.end, i));
    }
    at.sort_unstable();
    let mut local = HashMap::new();
    let mut rows = Vec::new();
    // The token at the last start looked at: each is scanned once, however
    // many ranges begin there, and numbered once, however many are all of it.
    let mut run = 0..0;
    let mut number = None;
    for (start, end, i) in at {
        if run.start != start || run.is_empty() {
            run = start..token_end(content, start);
            number = None;
        }
        if run.is_empty() || run.end != end {
            continue;
        }
        let o = &doc.occurrences[i];
        rows.push(Row {
            // In range: a blob is far under 4 GiB.
            start: start as u32,
            len: (end - start) as u32,
            symbol: names.symbol(&o.symbol, &mut local),
            token: *number.get_or_insert_with(|| names.token(&content[start..end])),
            definition: o.roles & role::DEFINITION != 0,
        });
    }
    Ok(rows)
}

/// The byte range of each occurrence of `doc`, or why one has none.
fn byte_ranges(doc: &ScipDocument, content: &[u8]) -> Result<Vec<Range<usize>>, Dropped> {
    let lines = Lines::new(content);
    let all = || doc.occurrences.iter().map(|o| o.range);
    let placed = lines.ranges(doc.encoding, all());
    if doc.encoding == PositionEncoding::Unspecified && placed.contains(&None) {
        // Would each that has no place have one, had the encoding been said?
        let mut lands: Vec<bool> = placed.iter().map(Option::is_some).collect();
        for encoding in [
            PositionEncoding::Utf8,
            PositionEncoding::Utf16,
            PositionEncoding::Utf32,
        ] {
            for (lands, r) in lands.iter_mut().zip(lines.ranges(encoding, all())) {
                *lands |= r.is_some();
            }
        }
        return Err(if lands.contains(&false) {
            Dropped::BadRange
        } else {
            Dropped::UnknownEncoding
        });
    }
    let placed: Option<Vec<_>> = placed.into_iter().collect();
    placed.ok_or(Dropped::BadRange)
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || !b.is_ascii()
}

/// The end of the token that begins at `start`; `start` when none does.
fn token_end(content: &[u8], start: usize) -> usize {
    if start > 0 && is_token_byte(content[start - 1]) {
        return start;
    }
    let len = content[start..].iter().take_while(|b| is_token_byte(**b));
    start + len.count()
}

/// Whether every range of `doc` is on lines that are counted one way.
fn check_lines(doc: &ScipDocument, content: &[u8]) -> Result<(), Dropped> {
    let units = matches!(
        doc.encoding,
        PositionEncoding::Utf16 | PositionEncoding::Utf32
    );
    // The first line with a break that some indexers count, and the lines
    // that are not UTF-8.
    let mut odd: Option<u32> = None;
    let mut not_utf8: HashSet<u32> = HashSet::new();
    let mut lines = content.split(|b| *b == b'\n').enumerate().peekable();
    while let Some((n, line)) = lines.next() {
        // The `\r` of a `\r\n`; at the end of the file it is a lone one.
        let line = match line.strip_suffix(b"\r") {
            Some(l) if lines.peek().is_some() => l,
            _ => line,
        };
        if odd.is_none() && has_other_break(line) {
            odd = Some(n as u32);
        }
        if units && std::str::from_utf8(line).is_err() {
            not_utf8.insert(n as u32);
        }
    }
    let marked = content.starts_with(b"\xef\xbb\xbf");
    let mut ranges = doc.occurrences.iter().map(|o| o.range);
    if ranges
        .clone()
        .any(|r| marked && r.start_line == 0 || odd.is_some_and(|l| r.end_line >= l))
    {
        return Err(Dropped::LineConvention);
    }
    if ranges.any(|r| not_utf8.contains(&r.start_line) || not_utf8.contains(&r.end_line)) {
        return Err(Dropped::NotUtf8);
    }
    Ok(())
}

/// Whether `line` has a `\r`, U+0085, U+2028 or U+2029.
fn has_other_break(line: &[u8]) -> bool {
    line.iter().enumerate().any(|(i, b)| match b {
        b'\r' => true,
        0xc2 => line.get(i + 1) == Some(&0x85),
        0xe2 => matches!(line.get(i + 1..i + 3), Some([0x80, 0xa8 | 0xa9])),
        _ => false,
    })
}

/// Keep the rows whose symbol is defined at an equal token, and number the
/// symbols by their definitions' places. `bound` is in order of path.
fn keep(
    bound: Vec<BoundDoc>,
    names: Names,
    dropped: BTreeMap<Dropped, u64>,
    mut unkept: u64,
) -> (IndexData, IndexReport) {
    let at_row = |file: usize, r: &Row| Definition {
        file: file as u32,
        start: r.start,
        len: r.len,
    };
    let mut defined: HashSet<(u32, u32)> = HashSet::new();
    let mut places: HashMap<u32, Vec<Definition>> = HashMap::new();
    for (file, doc) in bound.iter().enumerate() {
        for r in doc.rows.iter().filter(|r| r.definition) {
            defined.insert((r.symbol, r.token));
            places.entry(r.symbol).or_default().push(at_row(file, r));
        }
    }
    let mut token_text: Vec<&[u8]> = vec![b""; names.tokens.len()];
    for (text, n) in &names.tokens {
        token_text[*n as usize] = text;
    }
    let mut renamed = 0;
    for (symbol, token) in bound
        .iter()
        .flat_map(|b| &b.rows)
        .filter(|r| r.definition)
        .map(|r| (r.symbol, r.token))
    {
        let own = names.own[symbol as usize].as_ref();
        renamed += u64::from(own.is_some_and(|n| n.as_bytes() != token_text[token as usize]));
    }
    // Rows come in order of place, so each list is sorted.
    let mut order: Vec<(Vec<Definition>, Vec<Definition>, u32)> = places
        .into_iter()
        .map(|(symbol, mut at)| {
            at.dedup();
            (at, Vec::new(), symbol)
        })
        .collect();
    order.sort_unstable();
    // Symbols defined at the same places are told apart by where else they
    // are, never by their names or by their order in the index. Those that
    // are at the same places everywhere give the same data either way.
    let mut tied: HashMap<u32, Vec<Definition>> = order
        .chunk_by(|a, b| a.0 == b.0)
        .filter(|same| same.len() > 1)
        .flatten()
        .map(|o| (o.2, Vec::new()))
        .collect();
    if !tied.is_empty() {
        for (file, doc) in bound.iter().enumerate() {
            for r in &doc.rows {
                if defined.contains(&(r.symbol, r.token))
                    && let Some(at) = tied.get_mut(&r.symbol)
                {
                    at.push(at_row(file, r));
                }
            }
        }
        for o in &mut order {
            if let Some(mut at) = tied.remove(&o.2) {
                at.dedup();
                o.1 = at;
            }
        }
        order.sort_unstable();
    }
    let mut number: HashMap<u32, u32> = HashMap::with_capacity(order.len());
    let mut definitions = Vec::with_capacity(order.len());
    for (n, (at, _, symbol)) in order.into_iter().enumerate() {
        number.insert(symbol, n as u32);
        definitions.push(at);
    }
    let files = bound
        .into_iter()
        .map(|doc| {
            let mut occurrences: Vec<Occurrence> = Vec::new();
            for r in doc.rows {
                if !defined.contains(&(r.symbol, r.token)) {
                    unkept += 1;
                    continue;
                }
                occurrences.push(Occurrence {
                    start: r.start,
                    len: r.len,
                    symbol: number[&r.symbol],
                    definition: r.definition,
                });
            }
            // A symbol twice at one range is there once, as its definition
            // if either is one.
            occurrences.sort_unstable_by_key(|o| (o.start, o.len, o.symbol, !o.definition));
            occurrences.dedup_by_key(|o| (o.start, o.len, o.symbol));
            occurrences.shrink_to_fit();
            BoundFile {
                path: doc.path,
                content_id: doc.content_id,
                digest: doc.digest,
                occurrences,
            }
        })
        .collect();
    let data = IndexData {
        files,
        definitions,
        dropped,
        unkept,
    };
    let report = IndexReport {
        name: String::new(),
        renamed,
        token_bytes: names.token_bytes,
    };
    (data, report)
}

fn is_local(symbol: &str) -> bool {
    symbol.starts_with("local ")
}

/// The name in a symbol's last descriptor (the grammar in `scip.proto`);
/// none for a `local` symbol and for one that is not of the grammar.
fn own_name(symbol: &str) -> Option<String> {
    if is_local(symbol) {
        return None;
    }
    // The scheme and the package's manager, name and version, each up to a
    // space; two spaces are one in the text.
    let mut rest = symbol;
    for _ in 0..4 {
        loop {
            let at = rest.find(' ')?;
            rest = &rest[at + 1..];
            match rest.strip_prefix(' ') {
                Some(r) => rest = r,
                None => break,
            }
        }
    }
    let mut last = None;
    while let Some(first) = rest.chars().next() {
        let (name, after) = match first {
            '[' | '(' => {
                let (name, after) = identifier(&rest[1..])?;
                (
                    name,
                    after.strip_prefix(if first == '[' { ']' } else { ')' })?,
                )
            }
            _ => {
                let (name, after) = identifier(rest)?;
                let end = match after.strip_prefix('(') {
                    Some(method) => method.split_once(')')?.1.strip_prefix('.')?,
                    None => after.strip_prefix(['/', '#', '.', ':', '!'])?,
                };
                (name, end)
            }
        };
        last = Some(name);
        rest = after;
    }
    last
}

/// The identifier `s` begins with, unescaped, and what follows it.
fn identifier(s: &str) -> Option<(String, &str)> {
    let Some(mut rest) = s.strip_prefix('`') else {
        let simple = |c: char| c.is_ascii_alphanumeric() || "_+-$".contains(c);
        let end = s.find(|c| !simple(c)).unwrap_or(s.len());
        return (end > 0).then(|| (s[..end].to_string(), &s[end..]));
    };
    let mut name = String::new();
    loop {
        let (part, after) = rest.split_once('`')?;
        name.push_str(part);
        match after.strip_prefix('`') {
            Some(more) => {
                name.push('`');
                rest = more;
            }
            None => return Some((name, after)),
        }
    }
}

// ------------------------------------------------------------------ lookup

/// A definition's place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub path: String,
    pub range: Range<usize>,
}

/// What the precise data says about a range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Label {
    /// There is no precise data for it, or its labels disagree.
    None,
    /// The definitions of what is there, by path and place; never empty.
    Places(Vec<Place>),
    /// It has more than [`MAX_PLACES`] definitions: none is given.
    TooMany,
}

/// The definitions of what is at exactly `range` of `path`.
///
/// [`Label::None`] also when `prepared` is of another repository, commit or
/// listing than `view`, and when the file or one of the definitions' files is
/// not the one it was bound to.
///
/// Silence is not disagreement: where one index labels the range and another
/// bound the same file and says nothing of the range, the label is given.
/// Two labels that name different places are a disagreement.
///
/// # What `view` must be
///
/// This cannot see a ref, and cannot tell a wrong commit from a right one.
/// For a row of a result the caller passes
///
/// - the row's repository;
/// - the commit that the row's **own** ref stands at in the generation that
///   gave the row: not another ref's that has the same file, and not what the
///   ref stands at by now;
/// - **that** generation's listing of **that** commit.
///
/// Whether the reader may see the row, and each place's path at that ref, is
/// settled by the caller too, as for any other row.
pub fn lookup(prepared: &Prepared, view: View<'_>, path: &str, range: Range<usize>) -> Label {
    match decide(prepared, view, path, range) {
        Ok(label) => label,
        Err(e) => match e {},
    }
}

/// What a source has for a range of a file.
struct Said<L> {
    /// The content ids that the file was bound to; empty when it was not.
    bound: Vec<BlobKey>,
    /// The definitions of what is there, once for each symbol or label. Two
    /// may be the same.
    lists: Vec<L>,
    /// What was said of the file was lost, in whole or in part: it could have
    /// disagreed with the rest, so there is no label.
    dropped: bool,
}

impl<L> Default for Said<L> {
    fn default() -> Said<L> {
        Said {
            bound: Vec::new(),
            lists: Vec::new(),
            dropped: false,
        }
    }
}

impl<L> Said<L> {
    fn dropped() -> Said<L> {
        Said {
            dropped: true,
            ..Said::default()
        }
    }
}

/// What of a symbol's definitions is looked at: all of them, or as many of the
/// first as show that there are more than [`MAX_PLACES`].
fn told(definitions: &[Definition]) -> &[Definition] {
    &definitions[..definitions.len().min(MAX_PLACES + 1)]
}

/// Where [`decide`] has its data from: memory, a prepared file, or the files
/// that a table names for a commit. A source only says what is there. What
/// that comes to is not for it to judge.
trait Source {
    type Error;
    /// The definitions of one symbol.
    type List<'a>
    where
        Self: 'a;

    /// Whether this is the data of `view`.
    fn is_of(&self, view: View<'_>) -> bool;

    /// What there is at exactly `range` of `path`.
    fn said(&self, path: &str, range: &Range<usize>) -> Result<Said<Self::List<'_>>, Self::Error>;

    /// Whether `list` has more than [`MAX_PLACES`].
    fn too_many(&self, list: &Self::List<'_>) -> bool;

    /// Whether two lists name the same places.
    fn same(&self, a: &Self::List<'_>, b: &Self::List<'_>) -> Result<bool, Self::Error>;

    /// Whether `ok` holds for every place of `list` that the source has, each
    /// as its file's path and content id and its range. It stops at the first
    /// that is not.
    fn all(
        &self,
        list: &Self::List<'_>,
        ok: &mut dyn FnMut(&str, &BlobKey, Range<usize>) -> bool,
    ) -> Result<bool, Self::Error>;
}

/// The one place where what is there becomes a label: [`lookup`] says how.
fn decide<S: Source>(
    source: &S,
    view: View<'_>,
    path: &str,
    range: Range<usize>,
) -> Result<Label, S::Error> {
    if !source.is_of(view) {
        return Ok(Label::None);
    }
    let still = |path: &str, id: &BlobKey| view.listing.content_id(path) == Some(id);
    let said = source.said(path, &range)?;
    if said.dropped {
        return Ok(Label::None);
    }
    if !said.bound.iter().all(|id| still(path, id)) {
        return Ok(Label::None);
    }
    // Too many of one is too many, whatever else is there: but only when the
    // places that show it are of files that are listed.
    let mut too_many = false;
    for list in said.lists.iter().filter(|l| source.too_many(l)) {
        // They may all be in one file: it is looked for once.
        let mut seen: Option<String> = None;
        let mut listed = |path: &str, id: &BlobKey, _| {
            seen.as_deref() == Some(path)
                || still(path, id) && {
                    seen = Some(path.to_string());
                    true
                }
        };
        if !source.all(list, &mut listed)? {
            return Ok(Label::None);
        }
        too_many = true;
    }
    if too_many {
        return Ok(Label::TooMany);
    }
    // Compared before any place is made: there may be many at one range.
    let Some((first, others)) = said.lists.split_first() else {
        return Ok(Label::None);
    };
    for other in others {
        if !source.same(first, other)? {
            return Ok(Label::None);
        }
    }
    let mut places = Vec::new();
    let all = source.all(first, &mut |path, id, range| {
        places.push(Place {
            path: path.to_string(),
            range,
        });
        still(path, id)
    })?;
    Ok(match all && !places.is_empty() {
        true => Label::Places(places),
        false => Label::None,
    })
}

impl Source for Prepared {
    type Error = Infallible;
    type List<'a> = (&'a IndexData, &'a [Definition]);

    fn is_of(&self, view: View<'_>) -> bool {
        self.repo == view.repo
            && self.commit == view.commit
            && self.listing == view.listing.identity
    }

    fn said(&self, path: &str, range: &Range<usize>) -> Result<Said<Self::List<'_>>, Infallible> {
        let mut said = Said::default();
        for (_, data) in &self.indexes {
            let Some(file) = data.file(path) else {
                continue;
            };
            said.bound.push(file.content_id.clone());
            let of = |o: &Occurrence| (o.start as usize, o.start as usize + o.len as usize);
            let wanted = (range.start, range.end);
            let first = file.occurrences.partition_point(|o| of(o) < wanted);
            let here = file.occurrences[first..].iter();
            said.lists.extend(
                here.take_while(|o| of(o) == wanted)
                    .map(|o| (&**data, told(&data.definitions[o.symbol as usize]))),
            );
        }
        Ok(said)
    }

    fn too_many(&self, (_, list): &Self::List<'_>) -> bool {
        list.len() > MAX_PLACES
    }

    fn same(&self, a: &Self::List<'_>, b: &Self::List<'_>) -> Result<bool, Infallible> {
        if std::ptr::eq(a.0, b.0) {
            return Ok(a.1 == b.1);
        }
        let same = a.1.len() == b.1.len()
            && a.1.iter().zip(b.1).all(|(x, y)| {
                (x.start, x.len) == (y.start, y.len)
                    && a.0.files[x.file as usize].path == b.0.files[y.file as usize].path
            });
        Ok(same)
    }

    fn all(
        &self,
        (data, list): &Self::List<'_>,
        ok: &mut dyn FnMut(&str, &BlobKey, Range<usize>) -> bool,
    ) -> Result<bool, Infallible> {
        Ok(list.iter().all(|d| {
            let file = &data.files[d.file as usize];
            let range = d.start as usize..d.start as usize + d.len as usize;
            ok(&file.path, &file.content_id, range)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::prepared::{PreparedFile, lookup_in};
    use super::*;

    /// What `prepared` says of the first byte of `use`: in memory, and the
    /// same from its prepared file.
    fn label(prepared: &Prepared, view: View<'_>) -> Label {
        let dir = tempfile::tempdir().unwrap();
        let written = prepared.write_file(dir.path()).unwrap();
        let path = dir.path().join(prepared::file_name(&written.name));
        let file = PreparedFile::open(&path, &written.name).unwrap();
        let on_disk = lookup_in(&file, view, "use", 0..1).unwrap();
        assert_eq!(on_disk, lookup(prepared, view, "use", 0..1));
        on_disk
    }

    #[test]
    fn a_symbols_own_name_is_its_last_descriptors() {
        let of = |s: &str| own_name(s);
        for (symbol, name) in [
            ("scip-go gomod example.com/lib v1 lib/Open().", "Open"),
            ("s . . . a/B#c(+1).", "c"),
            ("s . . . a/B#", "B"),
            ("s . . . a/B#field.", "field"),
            ("s . . . f().(arg)", "arg"),
            ("s . . . F#[T]", "T"),
            ("s . . . m!", "m"),
            ("s . . . `a ``b`` c`/`x.y`:", "x.y"),
            ("s  t m two  words v1 `it's`.", "it's"),
        ] {
            assert_eq!(of(symbol).as_deref(), Some(name), "{symbol}");
        }
        for none in [
            "",
            "local 1",
            "s . . .",
            "s . . . ",
            "s . . . a",
            "s . . . `a/",
        ] {
            assert_eq!(of(none), None, "{none}");
        }
    }

    /// The identity of a listing already covers this; the blobs are checked
    /// all the same.
    #[test]
    fn a_place_is_served_only_with_the_blob_it_was_bound_to() {
        let id = |n: &str| BlobKey::sha1(&n.repeat(40)).unwrap();
        let file = |path: &str, n: &str, definition| BoundFile {
            path: path.into(),
            content_id: id(n),
            digest: [0; 32],
            occurrences: vec![Occurrence {
                start: 0,
                len: 1,
                symbol: 0,
                definition,
            }],
        };
        let data = IndexData {
            files: vec![file("def", "1", true), file("use", "2", false)],
            definitions: vec![vec![Definition {
                file: 0,
                start: 0,
                len: 1,
            }]],
            dropped: BTreeMap::new(),
            unkept: 0,
        };
        let data = Arc::new(data);
        let found = |def: &str, used: &str| {
            let files = [("def", def), ("use", used)];
            let listing = Listing::new(files.map(|(p, n)| (p.to_string(), id(n)))).unwrap();
            let prepared = Prepared {
                repo: "r".into(),
                commit: "c".into(),
                listing: listing.identity,
                indexes: vec![("x.scip".into(), data.clone())],
                refused: Vec::new(),
            };
            let view = View::new("r", "c", &listing);
            label(&prepared, view)
        };
        let def = Place {
            path: "def".into(),
            range: 0..1,
        };
        assert_eq!(found("1", "2"), Label::Places(vec![def]));
        assert_eq!(found("3", "2"), Label::None);
        assert_eq!(found("1", "3"), Label::None);
    }

    /// That a label has too many places says that there are definitions: only
    /// of files that are listed.
    #[test]
    fn too_many_places_are_not_told_of_a_file_outside_the_listing() {
        let id = |n: &str| BlobKey::sha1(&n.repeat(40)).unwrap();
        let file = |path: &str, n: &str, occurrences| BoundFile {
            path: path.into(),
            content_id: id(n),
            digest: [0; 32],
            occurrences,
        };
        let used = Occurrence {
            start: 0,
            len: 1,
            symbol: 0,
            definition: false,
        };
        let at = |file: u32, start: u32| Definition {
            file,
            start,
            len: 1,
        };
        // All but the last are in `def`.
        let mut definitions: Vec<_> = (0..MAX_PLACES as u32).map(|i| at(0, i)).collect();
        definitions.push(at(1, 0));
        let data = Arc::new(IndexData {
            files: vec![
                file("def", "1", Vec::new()),
                file("last", "2", Vec::new()),
                file("use", "3", vec![used]),
            ],
            definitions: vec![definitions],
            dropped: BTreeMap::new(),
            unkept: 0,
        });
        let found = |files: &[(&str, &str)]| {
            let listing = Listing::new(files.iter().map(|(p, n)| (p.to_string(), id(n)))).unwrap();
            let prepared = Prepared {
                repo: "r".into(),
                commit: "c".into(),
                listing: listing.identity,
                indexes: vec![("x.scip".into(), data.clone())],
                refused: Vec::new(),
            };
            label(&prepared, View::new("r", "c", &listing))
        };
        let all = [("def", "1"), ("last", "2"), ("use", "3")];
        assert_eq!(found(&all), Label::TooMany);
        assert_eq!(found(&all[1..]), Label::None);
        assert_eq!(found(&[all[0], all[2]]), Label::None);
        assert_eq!(found(&[all[0], ("last", "4"), all[2]]), Label::None);
    }
}

//! Precise navigation data: from an index store to the data of one commit
//! of one repository.
//!
//! [`Preparer::prepare`] reads the indexes that a store
//! ([`lanternfish_nav::scip_store`]) has for a commit and binds them to the
//! commit's files as a generation lists them. [`lookup`] says what a range
//! of a file is defined by. Nothing is served, stored or published yet.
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
//!   be in the listing asked about, with the blob it was bound to.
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
use std::ops::Range;
use std::sync::{Arc, Weak};

use lanternfish_nav::scip::{
    self, DropReason, Lines, PositionEncoding, ScipDocument, ScipError, ScipLimits, TextEncoding,
    role,
};
use lanternfish_nav::scip_store::{DirStore, Found, ListedIndex, StoreError, Wait};
use sha2::{Digest, Sha256};

/// Most definitions of one index.
pub const MAX_DEFINITIONS: usize = 5_000_000;
/// Most bytes of prepared data of one commit.
pub const MAX_COMMIT_BYTES: usize = 1 << 30;
/// Most bytes of a file that a document is bound to.
pub const MAX_BLOB_BYTES: usize = 16 << 20;

/// The rules above and their limits. A change to either is another scheme.
const SCHEME: &str = "scip-bind-1";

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

/// A commit's files in a generation, as (path, blob). What is in it depends
/// on the generation's content rules, never on a caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// By path.
    files: Vec<(String, String)>,
    identity: [u8; 32],
}

impl Listing {
    /// The listing of `files`, in any order; none when a path is there
    /// twice.
    pub fn new(files: impl IntoIterator<Item = (String, String)>) -> Option<Listing> {
        let mut files: Vec<_> = files.into_iter().collect();
        files.sort_unstable();
        if files.windows(2).any(|w| w[0].0 == w[1].0) {
            return None;
        }
        let mut h = blake3::Hasher::new_derive_key("lanternfish scip listing v1");
        h.update(&(files.len() as u64).to_le_bytes());
        for part in files.iter().flat_map(|(path, blob)| [path, blob]) {
            h.update(&(part.len() as u64).to_le_bytes());
            h.update(part.as_bytes());
        }
        let identity = *h.finalize().as_bytes();
        Some(Listing { files, identity })
    }

    /// The blob at `path`.
    pub fn blob(&self, path: &str) -> Option<&str> {
        let at = self.files.binary_search_by(|f| f.0.as_str().cmp(path));
        at.ok().map(|i| self.files[i].1.as_str())
    }

    /// A hash of every (path, blob), each length first.
    pub fn identity(&self) -> &[u8; 32] {
        &self.identity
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
    /// Its indexes come to more than [`MAX_COMMIT_BYTES`].
    TooLarge,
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
    /// A listed blob could not be read.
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
    pub blob: String,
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
    /// Documents not used, by reason.
    pub dropped: BTreeMap<Dropped, u64>,
    /// Occurrences of bound documents that are not kept.
    pub unkept: u64,
    /// Kept definitions whose bytes are not their symbol's own name.
    pub renamed: u64,
}

impl IndexData {
    /// The memory this takes, near enough, and the same for equal data.
    fn bytes(&self) -> usize {
        let files = self.files.iter().map(|f| {
            size_of::<BoundFile>()
                + f.path.len()
                + f.blob.len()
                + f.occurrences.len() * size_of::<Occurrence>()
        });
        let definitions = self
            .definitions
            .iter()
            .map(|d| size_of::<Vec<Definition>>() + d.len() * size_of::<Definition>());
        files.sum::<usize>() + definitions.sum::<usize>()
    }
}

/// The precise data of one commit of one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    repo: String,
    commit: String,
    listing: [u8; 32],
    indexes: Vec<(String, Arc<IndexData>)>,
    refused: Vec<(String, Refusal)>,
}

impl Prepared {
    /// The indexes used, by name.
    pub fn indexes(&self) -> impl Iterator<Item = (&str, &IndexData)> {
        self.indexes.iter().map(|(n, d)| (n.as_str(), &**d))
    }

    /// The indexes not used, by name.
    pub fn refused(&self) -> &[(String, Refusal)] {
        &self.refused
    }
}

// --------------------------------------------------------------- preparing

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

/// Prepares commits. It remembers, in memory, which indexes were refused,
/// and shares the data of those that are still held somewhere.
#[derive(Debug, Default)]
pub struct Preparer {
    limits: Limits,
    refused: HashMap<Key, Refusal>,
    prepared: HashMap<Key, Weak<IndexData>>,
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
    }

    /// The precise data of `commit` of `repo`, whose files are `listing`.
    /// `read_blob` gives the bytes of a listed blob.
    pub fn prepare(
        &mut self,
        store: &DirStore,
        repo: &str,
        commit: &str,
        listing: &Listing,
        mut read_blob: impl FnMut(&str) -> anyhow::Result<Vec<u8>>,
    ) -> Result<Outcome, PrepareError> {
        let filed = match store.commit(repo, commit).map_err(PrepareError::Store)? {
            Found::None => return Ok(Outcome::None),
            Found::Waiting(w) => return Ok(Outcome::Waiting(w)),
            Found::Ready(c) => c,
        };
        let mut out = Prepared {
            repo: repo.to_string(),
            commit: commit.to_string(),
            listing: listing.identity,
            indexes: Vec::new(),
            refused: Vec::new(),
        };
        let mut bytes_kept = 0usize;
        let mut over = false;
        for index in filed.indexes() {
            if index.bytes > self.limits.reader.index_bytes as u64 {
                // Not read, so not hashed: nothing of it is used.
                out.refused.push((index.name.clone(), Refusal::TooLarge));
                continue;
            }
            // One read: what is hashed here is what is decoded below.
            let bytes = filed.read(&index.name).map_err(PrepareError::Store)?;
            let whole = bytes.filter(|b| Sha256::digest(b)[..] == index.sha256);
            let Some(bytes) = whole else {
                return Ok(Outcome::Waiting(Wait::NotWhole));
            };
            // A commit over its limit still waits for the files after.
            if over {
                continue;
            }
            match self.index(repo, commit, index, &bytes, listing, &mut read_blob)? {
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
            Outcome::Refused(Refused::TooLarge)
        } else if !out.indexes.is_empty() {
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
        repo: &str,
        commit: &str,
        index: &ListedIndex,
        bytes: &[u8],
        listing: &Listing,
        read_blob: &mut dyn FnMut(&str) -> anyhow::Result<Vec<u8>>,
    ) -> Result<Result<Arc<IndexData>, Refusal>, PrepareError> {
        let key = Key {
            repo: repo.to_string(),
            commit: commit.to_string(),
            sha256: index.sha256,
            root: index.root.clone(),
            scheme: SCHEME,
            listing: listing.identity,
        };
        if let Some(why) = self.refused.get(&key) {
            return Ok(Err(*why));
        }
        if let Some(data) = self.prepared.get(&key).and_then(Weak::upgrade) {
            return Ok(Ok(data));
        }
        let made = bind_index(bytes, &index.root, listing, &self.limits, read_blob)
            .map_err(PrepareError::Blob)?;
        Ok(match made {
            Ok(data) => {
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
        if let Some(n) = self.tokens.get(token) {
            return *n;
        }
        let new = self.tokens.len() as u32;
        self.tokens.insert(token.into(), new);
        new
    }
}

/// Bind an index made in `root` to the files of `listing`.
fn bind_index(
    bytes: &[u8],
    root: &str,
    listing: &Listing,
    limits: &Limits,
    read_blob: &mut dyn FnMut(&str) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<Result<IndexData, Refusal>> {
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
        match path.map(|p| listing.blob(&place(p))) {
            Some(None) => drop(Dropped::NoFile, false),
            Some(Some(_)) => drop(why, true),
            None => drop(why, false),
        }
    }

    let mut names = Names::default();
    let mut unkept = 0u64;
    // The documents bound, with the rows that may be kept.
    let mut bound: Vec<(String, String, Vec<Row>)> = Vec::new();
    for doc in read.documents {
        let path = place(&doc.path);
        let Some(blob) = listing.blob(&path) else {
            drop(Dropped::NoFile, false);
            continue;
        };
        let content = read_blob(blob)?;
        match bind_document(&doc, &content, limits, &mut names) {
            Ok(rows) => {
                unkept += (doc.occurrences.len() - rows.len()) as u64;
                bound.push((path, blob.to_string(), rows));
            }
            Err(why) => drop(why, true),
        }
    }
    with_file += bound.len() as u64;
    if of_other_files * 10 > with_file {
        return Ok(Err(Refusal::Stale));
    }
    bound.sort_unstable_by(|a, b| a.0.cmp(&b.0));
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
    let ranges = Lines::new(content).ranges(doc.encoding, doc.occurrences.iter().map(|o| o.range));
    let mut at = Vec::with_capacity(ranges.len());
    for (i, r) in ranges.into_iter().enumerate() {
        let r = r.ok_or(Dropped::BadRange)?;
        at.push((r.start, r.end, i));
    }
    at.sort_unstable();
    let mut local = HashMap::new();
    let mut rows = Vec::new();
    // The token at the last start looked at: each is scanned once, however
    // many ranges begin there.
    let mut run = 0..0;
    for (start, end, i) in at {
        if run.start != start || run.is_empty() {
            run = start..token_end(content, start);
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
            token: names.token(&content[start..end]),
            definition: o.roles & role::DEFINITION != 0,
        });
    }
    Ok(rows)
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
    bound: Vec<(String, String, Vec<Row>)>,
    names: Names,
    dropped: BTreeMap<Dropped, u64>,
    mut unkept: u64,
) -> IndexData {
    let at_row = |file: usize, r: &Row| Definition {
        file: file as u32,
        start: r.start,
        len: r.len,
    };
    let mut defined: HashSet<(u32, u32)> = HashSet::new();
    let mut places: HashMap<u32, Vec<Definition>> = HashMap::new();
    for (file, (_, _, rows)) in bound.iter().enumerate() {
        for r in rows.iter().filter(|r| r.definition) {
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
        .flat_map(|b| &b.2)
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
        for (file, (_, _, rows)) in bound.iter().enumerate() {
            for r in rows {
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
        .map(|(path, blob, rows)| {
            let mut occurrences: Vec<Occurrence> = Vec::new();
            for r in rows {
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
                path,
                blob,
                occurrences,
            }
        })
        .collect();
    IndexData {
        files,
        definitions,
        dropped,
        unkept,
        renamed,
    }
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

/// The definitions of what is at exactly `range` of `path`, by path and
/// place. Empty when there is no precise data for it: also when `prepared`
/// is of another repository, commit or listing, and when the file or one of
/// the definitions' files is not the one it was bound to.
pub fn lookup(
    prepared: &Prepared,
    repo: &str,
    commit: &str,
    listing: &Listing,
    path: &str,
    range: Range<usize>,
) -> Vec<Place> {
    if prepared.repo != repo || prepared.commit != commit || prepared.listing != listing.identity {
        return Vec::new();
    }
    let still = |f: &BoundFile| listing.blob(&f.path) == Some(f.blob.as_str());
    let mut label: Option<Vec<Place>> = None;
    for (_, data) in &prepared.indexes {
        let Ok(file) = data.files.binary_search_by(|f| f.path.as_str().cmp(path)) else {
            continue;
        };
        let file = &data.files[file];
        if !still(file) {
            return Vec::new();
        }
        let of = |o: &Occurrence| (o.start as usize, o.start as usize + o.len as usize);
        let wanted = (range.start, range.end);
        let first = file.occurrences.partition_point(|o| of(o) < wanted);
        for o in file.occurrences[first..]
            .iter()
            .take_while(|o| of(o) == wanted)
        {
            let mut places = Vec::new();
            for d in &data.definitions[o.symbol as usize] {
                let at = &data.files[d.file as usize];
                if !still(at) {
                    return Vec::new();
                }
                places.push(Place {
                    path: at.path.clone(),
                    range: d.start as usize..d.start as usize + d.len as usize,
                });
            }
            match &label {
                Some(l) if *l != places => return Vec::new(),
                _ => label = Some(places),
            }
        }
    }
    label.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let file = |path: &str, blob: &str, definition| BoundFile {
            path: path.into(),
            blob: blob.into(),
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
            renamed: 0,
        };
        let data = Arc::new(data);
        let found = |def: &str, used: &str| {
            let files = [("def", def), ("use", used)];
            let listing = Listing::new(files.map(|(p, b)| (p.to_string(), b.to_string()))).unwrap();
            let prepared = Prepared {
                repo: "r".into(),
                commit: "c".into(),
                listing: listing.identity,
                indexes: vec![("x.scip".into(), data.clone())],
                refused: Vec::new(),
            };
            lookup(&prepared, "r", "c", &listing, "use", 0..1).len()
        };
        assert_eq!(found("1", "2"), 1);
        assert_eq!(found("other", "2"), 0);
        assert_eq!(found("1", "other"), 0);
    }
}

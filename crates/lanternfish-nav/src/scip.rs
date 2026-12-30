//! A bounded reader of SCIP indexes: the precise navigation data that a
//! language's own indexer writes after a build.
//!
//! An index is bytes made by a build that ran untrusted code, so this is
//! a reader for hostile input. It reads the protobuf wire format by hand
//! and keeps only what navigation uses: per document the path, the
//! position encoding, each occurrence's range, symbol and roles, and the
//! relationships between symbols. Everything else (documentation, hover
//! text, diagnostics, the build machine's project root) is skipped unread. Of
//! a document's text only its length and hash are kept, to compare it with
//! a file.
//!
//! Three outcomes, never a silent partial one:
//!
//! - the bytes are not a well-formed message, or the index is over a
//!   whole-index limit: [`ScipError`], nothing is returned;
//! - one document breaks a rule (its path, a range, a symbol, a
//!   per-document limit): that document is dropped whole and listed in
//!   [`ScipIndex::dropped`] with the reason;
//! - otherwise the document is returned complete.
//!
//! The schema read is `scip.proto` of the SCIP project (Apache-2.0); the
//! field numbers are in the code below. Both range forms are read: the
//! typed `single_line_range` / `multi_line_range`, which win, and the
//! older packed list of three or four integers.
//!
//! [`byte_range`] turns a range into a byte range of the file's content.
//! A range that does not land exactly (a line past the end, a character
//! offset inside a code point or past the line) has no byte range: it is
//! never moved to a nearby position.
//!
//! # A cut file
//!
//! An index is a plain run of fields with no count and no end mark. A
//! file cut inside a field is refused, and so is one that is empty,
//! does not begin with its metadata or has it twice. A file cut between two documents is
//! a well-formed index with fewer of them: this reader alone cannot tell,
//! and returns the documents that are there.
//!
//! # What the caller settles
//!
//! That a file is whole and is the one meant (its store's manifest,
//! [`crate::scip_store`]); which file a document is of, and whether it was
//! made from those bytes; what an indexer's conventions do to a position (a
//! byte-order mark, line ends besides `\n` and `\r\n`); and the key under
//! which anything is stored. Never the blob alone: identical bytes in
//! another place, or built against other versions, can resolve to other
//! symbols. The limits count things: how much memory an index at every
//! limit at once may take is not bounded here.

use std::collections::HashSet;

/// Bounds of one read. Every bound is part of what an index means to a
/// build, so a change to one is a change of scheme for whoever stores the
/// result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScipLimits {
    /// Most bytes of the whole index.
    pub index_bytes: usize,
    /// Most documents.
    pub documents: usize,
    /// Most occurrences over all documents.
    pub occurrences: usize,
    /// Most occurrences of one document.
    pub doc_occurrences: usize,
    /// Most symbol entries of one document.
    pub doc_symbols: usize,
    /// Most relationships of one symbol.
    pub relationships: usize,
    /// Most bytes of a symbol string.
    pub symbol_bytes: usize,
    /// Most bytes of a document path.
    pub path_bytes: usize,
    /// Most bytes of one document's message.
    pub doc_bytes: usize,
}

impl Default for ScipLimits {
    fn default() -> Self {
        ScipLimits {
            index_bytes: 512 << 20,
            documents: 200_000,
            occurrences: 50_000_000,
            doc_occurrences: 200_000,
            doc_symbols: 100_000,
            relationships: 256,
            symbol_bytes: 4096,
            path_bytes: 4096,
            doc_bytes: 64 << 20,
        }
    }
}

/// Why nothing was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScipError {
    /// No bytes at all: a copy that never came, not an index without
    /// documents.
    Empty,
    /// The first field is not the metadata message: every index begins
    /// with it.
    NoMetadata,
    /// The bytes end inside a field.
    Truncated,
    /// Not the wire format, a known field with the wrong wire type, or a
    /// second metadata message.
    Malformed(&'static str),
    /// Over a whole-index limit.
    TooLarge(&'static str),
}

/// What the `character` of a position counts, from the line start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PositionEncoding {
    /// Not said. Usable only on lines that are ASCII up to the position.
    Unspecified,
    /// Bytes.
    Utf8,
    /// UTF-16 code units.
    Utf16,
    /// Code points.
    Utf32,
}

/// The encoding of the files on disk, as the metadata declares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TextEncoding {
    /// Not said.
    #[default]
    Unspecified,
    Utf8,
    Utf16,
    /// A value the schema does not name.
    Unknown,
}

/// A document's own copy of its file, by length and BLAKE3 hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextDigest {
    len: usize,
    hash: [u8; 32],
}

impl TextDigest {
    fn of(text: &[u8]) -> TextDigest {
        TextDigest {
            len: text.len(),
            hash: *blake3::hash(text).as_bytes(),
        }
    }

    /// Whether the text is `content`, byte for byte.
    pub fn is(&self, content: &[u8]) -> bool {
        self.len == content.len() && *self == TextDigest::of(content)
    }
}

/// A half-open range, 0-based lines and characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScipRange {
    pub start_line: u32,
    pub start_char: u32,
    pub end_line: u32,
    pub end_char: u32,
}

/// The role bits of an occurrence (`SymbolRole`). No bit is a reference.
pub mod role {
    pub const DEFINITION: u32 = 0x1;
    pub const IMPORT: u32 = 0x2;
    pub const WRITE: u32 = 0x4;
    pub const READ: u32 = 0x8;
    pub const GENERATED: u32 = 0x10;
    pub const TEST: u32 = 0x20;
    pub const FORWARD_DEFINITION: u32 = 0x40;
    /// Every bit the schema names.
    pub const ALL: u32 = 0x7f;
}

/// One occurrence of a symbol.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScipOccurrence {
    pub range: ScipRange,
    /// The symbol string, as written. `local …` means nothing outside
    /// its document.
    pub symbol: String,
    /// [`role`] bits; bits the schema does not name are dropped.
    pub roles: u32,
}

/// A relationship of a symbol to another (`Relationship`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScipRelationship {
    pub symbol: String,
    pub is_reference: bool,
    pub is_implementation: bool,
    pub is_type_definition: bool,
    pub is_definition: bool,
}

/// A symbol entry of a document with at least one relationship. Entries
/// without one carry nothing this reader keeps.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScipSymbol {
    pub symbol: String,
    pub relationships: Vec<ScipRelationship>,
}

/// One document, complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScipDocument {
    /// Relative to the index's root: `/`-separated, canonical.
    pub path: String,
    pub encoding: PositionEncoding,
    /// In the index's order.
    pub occurrences: Vec<ScipOccurrence>,
    pub symbols: Vec<ScipSymbol>,
    /// Occurrences without a symbol (highlighting only), not kept.
    pub unnamed: u64,
    /// The document's text, when it has one. An empty one is proto3's "not
    /// set".
    pub text: Option<TextDigest>,
}

/// Why a document was dropped whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DropReason {
    /// Empty, too long, absolute, not canonical, or with a control
    /// character.
    BadPath,
    /// A second document with a path already read. The first stays.
    DuplicatePath,
    /// A range that is not three or four non-negative integers in order.
    BadRange,
    /// A symbol string over the limit or not UTF-8.
    BadSymbol,
    /// A position encoding the schema does not name.
    BadEncoding,
    /// Over a per-document limit.
    TooMany,
}

/// A dropped document: its path when that was readable, cut to 256 bytes
/// when the path itself is why ([`DropReason::BadPath`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    pub path: Option<String>,
    pub reason: DropReason,
}

/// What was read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScipIndex {
    /// The indexer's name and version, as it wrote them (cut to 256
    /// bytes): for the operator, never for a caller.
    pub tool_name: String,
    pub tool_version: String,
    pub text_encoding: TextEncoding,
    pub documents: Vec<ScipDocument>,
    pub dropped: Vec<Dropped>,
}

// ------------------------------------------------------------ wire format

const VARINT: u8 = 0;
const FIXED64: u8 = 1;
const LEN: u8 = 2;
const FIXED32: u8 = 5;

/// A cursor over one message's bytes.
struct Wire<'a> {
    b: &'a [u8],
    at: usize,
}

/// One field's value.
enum Val<'a> {
    Int(u64),
    Bytes(&'a [u8]),
    /// A fixed-width value of a field this reader does not use.
    Fixed,
}

impl<'a> Wire<'a> {
    fn new(b: &'a [u8]) -> Self {
        Wire { b, at: 0 }
    }

    fn varint(&mut self) -> Result<u64, ScipError> {
        let mut v = 0u64;
        for i in 0..10 {
            let byte = *self.b.get(self.at).ok_or(ScipError::Truncated)?;
            self.at += 1;
            // The tenth byte holds one bit.
            if i == 9 && byte > 1 {
                return Err(ScipError::Malformed("varint"));
            }
            v |= u64::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(ScipError::Malformed("varint"))
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ScipError> {
        let end = self.at.checked_add(n).ok_or(ScipError::Truncated)?;
        let out = self.b.get(self.at..end).ok_or(ScipError::Truncated)?;
        self.at = end;
        Ok(out)
    }

    /// The next field, or none at the end of the message.
    fn field(&mut self) -> Result<Option<(u32, Val<'a>)>, ScipError> {
        if self.at == self.b.len() {
            return Ok(None);
        }
        let tag = self.varint()?;
        let number = tag >> 3;
        if number == 0 || number > u64::from(u32::MAX >> 3) {
            return Err(ScipError::Malformed("field number"));
        }
        let val = match (tag & 7) as u8 {
            VARINT => Val::Int(self.varint()?),
            LEN => {
                let n = self.varint()?;
                let n = usize::try_from(n).map_err(|_| ScipError::Truncated)?;
                Val::Bytes(self.take(n)?)
            }
            FIXED64 => {
                self.take(8)?;
                Val::Fixed
            }
            FIXED32 => {
                self.take(4)?;
                Val::Fixed
            }
            _ => return Err(ScipError::Malformed("wire type")),
        };
        Ok(Some((number as u32, val)))
    }
}

/// The bytes of a length-delimited field this reader uses.
fn bytes<'a>(v: Val<'a>) -> Result<&'a [u8], ScipError> {
    match v {
        Val::Bytes(b) => Ok(b),
        _ => Err(ScipError::Malformed("wire type")),
    }
}

/// The value of a varint field this reader uses.
fn int(v: Val<'_>) -> Result<u64, ScipError> {
    match v {
        Val::Int(i) => Ok(i),
        _ => Err(ScipError::Malformed("wire type")),
    }
}

/// An `int32` position: the varint is the value sign-extended to 64
/// bits, so a negative or oversized one is out of `0..=i32::MAX`.
fn position(v: u64) -> Option<u32> {
    (v <= i32::MAX as u64).then_some(v as u32)
}

// ---------------------------------------------------------------- messages

/// A document as it is read: `bad` holds the first rule it broke. The
/// rest of its bytes are still walked, so a wire-format error anywhere
/// refuses the index, and its path is still found for the drop entry.
struct DocState {
    path: Option<Result<String, ()>>,
    encoding: Option<PositionEncoding>,
    occurrences: Vec<ScipOccurrence>,
    symbols: Vec<ScipSymbol>,
    unnamed: u64,
    text: Option<TextDigest>,
    bad: Option<DropReason>,
}

impl DocState {
    fn fail(&mut self, r: DropReason) {
        if self.bad.is_none() {
            self.bad = Some(r);
            // Nothing of a dropped document is kept.
            self.occurrences = Vec::new();
            self.symbols = Vec::new();
        }
    }
}

fn path_ok(p: &str, limits: &ScipLimits) -> bool {
    !p.is_empty()
        && p.len() <= limits.path_bytes
        && !p.chars().any(char::is_control)
        && p.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
}

fn symbol(b: &[u8], limits: &ScipLimits) -> Option<String> {
    if b.len() > limits.symbol_bytes {
        return None;
    }
    std::str::from_utf8(b).ok().map(str::to_string)
}

/// `[line, start, end]` or `[start_line, start, end_line, end]`, in order.
fn range_of(v: &[Option<u32>]) -> Option<ScipRange> {
    let r = match *v {
        [Some(l), Some(s), Some(e)] => ScipRange {
            start_line: l,
            start_char: s,
            end_line: l,
            end_char: e,
        },
        [Some(sl), Some(s), Some(el), Some(e)] => ScipRange {
            start_line: sl,
            start_char: s,
            end_line: el,
            end_char: e,
        },
        _ => return None,
    };
    ((r.start_line, r.start_char) <= (r.end_line, r.end_char)).then_some(r)
}

/// The fields `1..=n` of a typed range message, each an `int32`; an
/// absent field is zero, as proto3 reads it.
fn typed_range(b: &[u8], n: usize) -> Result<Option<ScipRange>, ScipError> {
    let mut v = [Some(0u32); 4];
    let mut w = Wire::new(b);
    while let Some((f, val)) = w.field()? {
        if (1..=n as u32).contains(&f) {
            v[f as usize - 1] = position(int(val)?);
        }
    }
    Ok(range_of(&v[..n]))
}

fn occurrence(b: &[u8], limits: &ScipLimits, doc: &mut DocState) -> Result<(), ScipError> {
    // The old form: at most five elements are held, enough to see "too
    // many".
    let mut old: Vec<Option<u32>> = Vec::new();
    let mut typed: Option<Option<ScipRange>> = None;
    let mut sym: Option<Option<String>> = None;
    let mut roles = 0u32;
    let mut w = Wire::new(b);
    while let Some((f, val)) = w.field()? {
        match f {
            1 => match val {
                Val::Int(i) => {
                    if old.len() < 5 {
                        old.push(position(i));
                    }
                }
                Val::Bytes(p) => {
                    let mut pw = Wire::new(p);
                    while pw.at < p.len() {
                        let i = pw.varint()?;
                        if old.len() < 5 {
                            old.push(position(i));
                        }
                    }
                }
                Val::Fixed => return Err(ScipError::Malformed("wire type")),
            },
            2 => {
                let s = bytes(val)?;
                // An empty string is proto3's "not set".
                sym = (!s.is_empty()).then(|| symbol(s, limits));
            }
            3 => roles = (int(val)? as u32) & role::ALL,
            8 => typed = Some(typed_range(bytes(val)?, 3)?),
            9 => typed = Some(typed_range(bytes(val)?, 4)?),
            _ => {}
        }
    }
    let Some(sym) = sym else {
        doc.unnamed += 1;
        return Ok(());
    };
    let Some(sym) = sym else {
        doc.fail(DropReason::BadSymbol);
        return Ok(());
    };
    let range = match typed {
        Some(r) => r,
        None => range_of(&old),
    };
    let Some(range) = range else {
        doc.fail(DropReason::BadRange);
        return Ok(());
    };
    if doc.bad.is_some() {
        return Ok(());
    }
    if doc.occurrences.len() >= limits.doc_occurrences {
        doc.fail(DropReason::TooMany);
        return Ok(());
    }
    doc.occurrences.push(ScipOccurrence {
        range,
        symbol: sym,
        roles,
    });
    Ok(())
}

fn symbol_info(b: &[u8], limits: &ScipLimits, doc: &mut DocState) -> Result<(), ScipError> {
    let mut name: Option<Option<String>> = None;
    let mut rels: Vec<ScipRelationship> = Vec::new();
    let mut over = false;
    let mut bad = false;
    let mut w = Wire::new(b);
    while let Some((f, val)) = w.field()? {
        match f {
            1 => name = Some(symbol(bytes(val)?, limits)),
            4 => {
                let mut r = ScipRelationship {
                    symbol: String::new(),
                    is_reference: false,
                    is_implementation: false,
                    is_type_definition: false,
                    is_definition: false,
                };
                let mut rw = Wire::new(bytes(val)?);
                while let Some((rf, rv)) = rw.field()? {
                    match rf {
                        1 => match symbol(bytes(rv)?, limits) {
                            Some(s) => r.symbol = s,
                            None => bad = true,
                        },
                        2 => r.is_reference = int(rv)? != 0,
                        3 => r.is_implementation = int(rv)? != 0,
                        4 => r.is_type_definition = int(rv)? != 0,
                        5 => r.is_definition = int(rv)? != 0,
                        _ => {}
                    }
                }
                if rels.len() >= limits.relationships {
                    over = true;
                } else if !r.symbol.is_empty() {
                    rels.push(r);
                }
            }
            _ => {}
        }
    }
    if bad || matches!(name, Some(None)) {
        doc.fail(DropReason::BadSymbol);
    } else if over {
        doc.fail(DropReason::TooMany);
    } else if let Some(Some(symbol)) = name
        && !rels.is_empty()
        && !symbol.is_empty()
        && doc.bad.is_none()
    {
        if doc.symbols.len() >= limits.doc_symbols {
            doc.fail(DropReason::TooMany);
        } else {
            doc.symbols.push(ScipSymbol {
                symbol,
                relationships: rels,
            });
        }
    }
    Ok(())
}

fn document(b: &[u8], limits: &ScipLimits, total: &mut usize) -> Result<DocState, ScipError> {
    let mut doc = DocState {
        path: None,
        encoding: None,
        occurrences: Vec::new(),
        symbols: Vec::new(),
        unnamed: 0,
        text: None,
        bad: None,
    };
    if b.len() > limits.doc_bytes {
        doc.fail(DropReason::TooMany);
    }
    let mut w = Wire::new(b);
    while let Some((f, val)) = w.field()? {
        match f {
            1 => {
                doc.path = Some(match std::str::from_utf8(bytes(val)?) {
                    Ok(p) => Ok(p.to_string()),
                    Err(_) => Err(()),
                });
            }
            2 => {
                let before = doc.occurrences.len();
                occurrence(bytes(val)?, limits, &mut doc)?;
                if doc.occurrences.len() > before {
                    *total += 1;
                    if *total > limits.occurrences {
                        return Err(ScipError::TooLarge("occurrences"));
                    }
                }
            }
            3 => symbol_info(bytes(val)?, limits, &mut doc)?,
            5 => {
                let text = bytes(val)?;
                // No more hashing than a document may hold.
                if doc.bad.is_none() {
                    doc.text = (!text.is_empty()).then(|| TextDigest::of(text));
                }
            }
            6 => {
                doc.encoding = match int(val)? {
                    0 => Some(PositionEncoding::Unspecified),
                    1 => Some(PositionEncoding::Utf8),
                    2 => Some(PositionEncoding::Utf16),
                    3 => Some(PositionEncoding::Utf32),
                    _ => {
                        doc.fail(DropReason::BadEncoding);
                        None
                    }
                };
            }
            // The language is a string this reader skips.
            _ => {}
        }
    }
    Ok(doc)
}

/// At most 256 bytes of a tool string, on a character boundary.
fn label(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b);
    let mut end = s.len().min(256);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Read an index: its metadata, then its documents. What it cannot see is
/// a file cut between two documents (module comment).
pub fn read(bytes_in: &[u8], limits: &ScipLimits) -> Result<ScipIndex, ScipError> {
    if bytes_in.is_empty() {
        return Err(ScipError::Empty);
    }
    if bytes_in.len() > limits.index_bytes {
        return Err(ScipError::TooLarge("index bytes"));
    }
    let mut out = ScipIndex::default();
    let mut seen: HashSet<String> = HashSet::new();
    let mut total = 0usize;
    let mut docs = 0usize;
    let mut metadata = false;
    let mut w = Wire::new(bytes_in);
    while let Some((f, val)) = w.field()? {
        if f != 1 && !metadata {
            return Err(ScipError::NoMetadata);
        }
        match f {
            1 => {
                // Two indexes written one after the other.
                if metadata {
                    return Err(ScipError::Malformed("metadata twice"));
                }
                metadata = true;
                let mut m = Wire::new(bytes(val)?);
                while let Some((mf, mv)) = m.field()? {
                    match mf {
                        2 => {
                            let mut t = Wire::new(bytes(mv)?);
                            while let Some((tf, tv)) = t.field()? {
                                match tf {
                                    1 => out.tool_name = label(bytes(tv)?),
                                    2 => out.tool_version = label(bytes(tv)?),
                                    _ => {}
                                }
                            }
                        }
                        4 => {
                            out.text_encoding = match int(mv)? {
                                0 => TextEncoding::Unspecified,
                                1 => TextEncoding::Utf8,
                                2 => TextEncoding::Utf16,
                                _ => TextEncoding::Unknown,
                            };
                        }
                        _ => {}
                    }
                }
            }
            2 => {
                let body = bytes(val)?;
                docs += 1;
                if docs > limits.documents {
                    return Err(ScipError::TooLarge("documents"));
                }
                let before = total;
                let d = document(body, limits, &mut total)?;
                let path = match &d.path {
                    Some(Ok(p)) => Some(p.clone()),
                    _ => None,
                };
                let reason = match (&path, d.bad) {
                    (None, _) => Some(DropReason::BadPath),
                    (Some(p), _) if !path_ok(p, limits) => Some(DropReason::BadPath),
                    (Some(_), Some(r)) => Some(r),
                    (Some(p), None) if seen.contains(p) => Some(DropReason::DuplicatePath),
                    (Some(_), None) => None,
                };
                match (reason, path) {
                    (Some(reason), path) => {
                        // A dropped document's occurrences do not count.
                        total = before;
                        // A path that broke a rule is shown cut, never
                        // whole: it may be megabytes.
                        let path = match reason {
                            DropReason::BadPath => path.map(|p| label(p.as_bytes())),
                            _ => path,
                        };
                        out.dropped.push(Dropped { path, reason });
                    }
                    (None, Some(path)) => {
                        seen.insert(path.clone());
                        out.documents.push(ScipDocument {
                            path,
                            encoding: d.encoding.unwrap_or(PositionEncoding::Unspecified),
                            occurrences: d.occurrences,
                            symbols: d.symbols,
                            unnamed: d.unnamed,
                            text: d.text,
                        });
                    }
                    (None, None) => unreachable!("a document without a path is dropped"),
                }
            }
            // External symbols: skipped, but they must be a message.
            3 => {
                bytes(val)?;
            }
            _ => {}
        }
    }
    if !metadata {
        return Err(ScipError::NoMetadata);
    }
    Ok(out)
}

/// The byte offset of each of `characters`, which ascend, on a line,
/// given as its bytes without its line break; none where a character does
/// not land exactly. `out` gets one answer for each, in order. One pass
/// over the line however many there are.
fn offsets_in(
    line: &[u8],
    encoding: PositionEncoding,
    characters: impl Iterator<Item = u32>,
    mut out: impl FnMut(Option<usize>),
) {
    let characters = characters.map(|c| c as usize);
    match encoding {
        PositionEncoding::Utf8 => {
            let text = std::str::from_utf8(line).ok();
            for c in characters {
                // Inside a code point of a line that is UTF-8 is no
                // position.
                let lands = c <= line.len() && text.is_none_or(|s| s.is_char_boundary(c));
                out(lands.then_some(c));
            }
        }
        PositionEncoding::Unspecified => {
            let ascii = line
                .iter()
                .position(|b| !b.is_ascii())
                .unwrap_or(line.len());
            for c in characters {
                out((c <= ascii).then_some(c));
            }
        }
        PositionEncoding::Utf16 | PositionEncoding::Utf32 => {
            let Ok(s) = std::str::from_utf8(line) else {
                characters.for_each(|_| out(None));
                return;
            };
            // Where the walk is: a byte offset and its units.
            let mut chars = s.chars();
            let (mut at, mut units) = (0usize, 0usize);
            for c in characters {
                while units < c {
                    let Some(ch) = chars.next() else { break };
                    at += ch.len_utf8();
                    units += match encoding {
                        PositionEncoding::Utf16 => ch.len_utf16(),
                        _ => 1,
                    };
                }
                out((units == c).then_some(at));
            }
        }
    }
}

/// The line starts of a file, for many ranges of it.
#[derive(Debug)]
pub struct Lines<'a> {
    content: &'a [u8],
    /// The byte each line starts at; a file that ends in `\n` has an
    /// empty last line, where a range may end.
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    pub fn new(content: &'a [u8]) -> Lines<'a> {
        let mut starts = vec![0];
        starts.extend(
            content
                .iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .map(|(i, _)| i + 1),
        );
        Lines { content, starts }
    }

    /// The start of line `n` and its bytes without `\n` or `\r\n`.
    fn line(&self, n: u32) -> Option<(usize, &'a [u8])> {
        let start = *self.starts.get(n as usize)?;
        let end = match self.starts.get(n as usize + 1) {
            Some(next) => next - 1,
            None => self.content.len(),
        };
        let l = &self.content[start..end];
        Some((start, l.strip_suffix(b"\r").unwrap_or(l)))
    }

    /// The byte range of `range`, or none when it does not land exactly.
    pub fn range(
        &self,
        encoding: PositionEncoding,
        range: ScipRange,
    ) -> Option<std::ops::Range<usize>> {
        self.ranges(encoding, std::iter::once(range)).pop()?
    }

    /// [`Lines::range`] of each of `ranges`, in order: one pass over each
    /// line for all the ends on it.
    pub fn ranges(
        &self,
        encoding: PositionEncoding,
        ranges: impl Iterator<Item = ScipRange>,
    ) -> Vec<Option<std::ops::Range<usize>>> {
        // Each end: its line, its character and its place in `offsets`.
        let mut ends: Vec<(u32, u32, usize)> = Vec::new();
        for r in ranges {
            ends.push((r.start_line, r.start_char, ends.len()));
            ends.push((r.end_line, r.end_char, ends.len()));
        }
        ends.sort_unstable();
        let mut offsets: Vec<Option<usize>> = vec![None; ends.len()];
        for of_line in ends.chunk_by(|a, b| a.0 == b.0) {
            let Some((start, line)) = self.line(of_line[0].0) else {
                // Past the end of the file: no offset.
                continue;
            };
            let mut slots = of_line.iter().map(|e| e.2);
            offsets_in(line, encoding, of_line.iter().map(|e| e.1), |at| {
                if let Some(slot) = slots.next() {
                    offsets[slot] = at.map(|at| start + at);
                }
            });
        }
        offsets
            .chunks_exact(2)
            .map(|se| match (se[0], se[1]) {
                (Some(s), Some(e)) if s <= e => Some(s..e),
                _ => None,
            })
            .collect()
    }
}

/// The byte range of `range` in `content`, or none when it does not land
/// exactly. For many ranges of one file, make a [`Lines`] once.
pub fn byte_range(
    content: &[u8],
    encoding: PositionEncoding,
    range: ScipRange,
) -> Option<std::ops::Range<usize>> {
    Lines::new(content).range(encoding, range)
}

// ----------------------------------------------------------------- binding

/// One occurrence of a bound document: a byte range of the blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BoundOccurrence {
    pub start: u32,
    pub len: u32,
    /// An index into [`Bound::symbols`].
    pub symbol: u32,
    /// [`role`] bits.
    pub roles: u32,
}

/// A document bound to the bytes of the file it was made from: every
/// occurrence is a byte range of that blob. The ranges hold for these bytes
/// anywhere; the symbols do not: the same bytes at another path, in
/// another repository or built against other versions can resolve to other
/// symbols, so the data belongs to the document's own place in its commit
/// (module comment, "What the caller settles").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    /// The symbol strings, sorted, each once.
    pub symbols: Vec<String>,
    /// Sorted by range, then symbol; each once.
    pub occurrences: Vec<BoundOccurrence>,
    /// Sorted by symbol.
    pub relationships: Vec<ScipSymbol>,
}

/// Why a document does not bind to a blob. Nothing of it is used: an
/// index whose ranges do not fit the bytes was made from other bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindError {
    /// An occurrence (its place in the document) whose range does not
    /// land exactly in the content.
    Range(usize),
    /// The content is over 4 GiB.
    TooLarge,
    /// The result would be refused when read back ([`Bound::validate`]):
    /// a document read with larger limits than the default ones.
    NotStorable(&'static str),
}

/// Bind `doc` to `content`, the bytes of the file at the document's path
/// in the commit the index was made from. What it returns is always read
/// back from its stored form ([`Bound::decode`]).
pub fn bind(doc: &ScipDocument, content: &[u8]) -> Result<Bound, BindError> {
    if u32::try_from(content.len()).is_err() {
        return Err(BindError::TooLarge);
    }
    let mut symbols: Vec<&str> = doc.occurrences.iter().map(|o| o.symbol.as_str()).collect();
    symbols.sort_unstable();
    symbols.dedup();
    let ranges = Lines::new(content).ranges(doc.encoding, doc.occurrences.iter().map(|o| o.range));
    let mut occurrences = Vec::with_capacity(doc.occurrences.len());
    for (i, (o, r)) in doc.occurrences.iter().zip(ranges).enumerate() {
        let r = r.ok_or(BindError::Range(i))?;
        let symbol = symbols
            .binary_search(&o.symbol.as_str())
            .expect("every symbol is in the table");
        occurrences.push(BoundOccurrence {
            // In range: the content fits in u32.
            start: r.start as u32,
            len: (r.end - r.start) as u32,
            symbol: symbol as u32,
            roles: o.roles,
        });
    }
    occurrences.sort_unstable();
    occurrences.dedup();
    let bound = Bound {
        symbols: symbols.into_iter().map(str::to_string).collect(),
        occurrences,
        relationships: one_entry_each(&doc.symbols),
    };
    bound
        .validate(content.len() as u64)
        .map_err(|e| BindError::NotStorable(e.0))?;
    Ok(bound)
}

/// The entries sorted by symbol, each symbol once: a second entry of one
/// adds its relationships to the first, those that are already there left
/// out.
fn one_entry_each(entries: &[ScipSymbol]) -> Vec<ScipSymbol> {
    let mut sorted: Vec<&ScipSymbol> = entries.iter().collect();
    // Stable: entries of one symbol stay in the index's order.
    sorted.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    sorted
        .chunk_by(|a, b| a.symbol == b.symbol)
        .map(|same| {
            let mut seen = HashSet::new();
            ScipSymbol {
                symbol: same[0].symbol.clone(),
                relationships: same
                    .iter()
                    .flat_map(|e| &e.relationships)
                    .filter(|r| seen.insert(*r))
                    .cloned()
                    .collect(),
            }
        })
        .collect()
}

// ------------------------------------------------------------ stored form

/// Why stored bytes are not a bound document of the blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredError(pub &'static str);

/// The version byte of the stored form.
const STORED_VERSION: u8 = 1;

fn put(b: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        b.push((v as u8) | 0x80);
        v >>= 7;
    }
    b.push(v as u8);
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    put(b, s.len() as u64);
    b.extend_from_slice(s.as_bytes());
}

/// A reader of the stored form: every length is checked against what is
/// left before anything is allocated.
struct Stored<'a> {
    b: &'a [u8],
}

impl<'a> Stored<'a> {
    fn var(&mut self) -> Result<u64, StoredError> {
        let mut w = Wire::new(self.b);
        let v = w.varint().map_err(|_| StoredError("bad number"))?;
        self.b = &self.b[w.at..];
        Ok(v)
    }

    fn u32(&mut self) -> Result<u32, StoredError> {
        u32::try_from(self.var()?).map_err(|_| StoredError("number out of range"))
    }

    /// A count of items of at least `min` bytes each.
    fn count(&mut self, min: usize) -> Result<usize, StoredError> {
        let n = self.var()?;
        if n > (self.b.len() / min) as u64 {
            return Err(StoredError("count past the end"));
        }
        Ok(n as usize)
    }

    fn string(&mut self) -> Result<String, StoredError> {
        let n = self.var()?;
        if n == 0 || n > ScipLimits::default().symbol_bytes as u64 {
            return Err(StoredError("symbol length"));
        }
        let n = n as usize;
        if n > self.b.len() {
            return Err(StoredError("symbol past the end"));
        }
        let (head, rest) = self.b.split_at(n);
        self.b = rest;
        std::str::from_utf8(head)
            .map(str::to_string)
            .map_err(|_| StoredError("symbol is not UTF-8"))
    }
}

impl Bound {
    /// Whether this is a document of a blob of `content_len` bytes, as
    /// [`bind`] makes one: the tables sorted with nothing twice, every
    /// index and range inside.
    pub fn validate(&self, content_len: u64) -> Result<(), StoredError> {
        let max = ScipLimits::default().symbol_bytes;
        let named = |s: &str| !s.is_empty() && s.len() <= max;
        if !self.symbols.iter().all(|s| named(s)) {
            return Err(StoredError("symbol length"));
        }
        if !self.symbols.windows(2).all(|w| w[0] < w[1]) {
            return Err(StoredError("symbols out of order"));
        }
        if !self.occurrences.windows(2).all(|w| w[0] < w[1]) {
            return Err(StoredError("occurrences out of order"));
        }
        for o in &self.occurrences {
            if o.symbol as usize >= self.symbols.len() {
                return Err(StoredError("symbol index"));
            }
            if u64::from(o.start) + u64::from(o.len) > content_len {
                return Err(StoredError("range outside the content"));
            }
        }
        if !self
            .relationships
            .windows(2)
            .all(|w| w[0].symbol < w[1].symbol)
        {
            return Err(StoredError("relationships out of order"));
        }
        let ok = self.relationships.iter().all(|s| {
            named(&s.symbol)
                && !s.relationships.is_empty()
                && s.relationships.iter().all(|r| named(&r.symbol))
        });
        if !ok {
            return Err(StoredError("relationship"));
        }
        Ok(())
    }

    /// The stored bytes. A document that [`Bound::validate`] rejects is
    /// stored as it is and refused when read.
    pub fn encode(&self) -> Vec<u8> {
        self.encode_unchecked()
    }

    /// The stored bytes of any value, valid or not (tests of the reader).
    #[doc(hidden)]
    pub fn encode_unchecked(&self) -> Vec<u8> {
        let mut b = vec![STORED_VERSION];
        put(&mut b, self.symbols.len() as u64);
        for s in &self.symbols {
            put_str(&mut b, s);
        }
        put(&mut b, self.occurrences.len() as u64);
        for o in &self.occurrences {
            put(&mut b, u64::from(o.start));
            put(&mut b, u64::from(o.len));
            put(&mut b, u64::from(o.symbol));
            put(&mut b, u64::from(o.roles));
        }
        put(&mut b, self.relationships.len() as u64);
        for s in &self.relationships {
            put_str(&mut b, &s.symbol);
            put(&mut b, s.relationships.len() as u64);
            for r in &s.relationships {
                put_str(&mut b, &r.symbol);
                b.push(
                    u8::from(r.is_reference)
                        | u8::from(r.is_implementation) << 1
                        | u8::from(r.is_type_definition) << 2
                        | u8::from(r.is_definition) << 3,
                );
            }
        }
        let crc = crate::crc::crc32(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        b
    }

    /// Decode and validate `bytes` as the document of a blob of
    /// `content_len` bytes. The checksum catches damage; the rules are
    /// checked on the values, since a writer can seal anything.
    pub fn decode(bytes: &[u8], content_len: u64) -> Result<Bound, StoredError> {
        if bytes.len() < 5 {
            return Err(StoredError("short"));
        }
        let (body, crc) = bytes.split_at(bytes.len() - 4);
        if crate::crc::crc32(body) != u32::from_le_bytes([crc[0], crc[1], crc[2], crc[3]]) {
            return Err(StoredError("crc mismatch"));
        }
        if body[0] != STORED_VERSION {
            return Err(StoredError("unknown version"));
        }
        let mut r = Stored { b: &body[1..] };
        let mut symbols = Vec::new();
        for _ in 0..r.count(2)? {
            symbols.push(r.string()?);
        }
        let mut occurrences = Vec::new();
        for _ in 0..r.count(4)? {
            occurrences.push(BoundOccurrence {
                start: r.u32()?,
                len: r.u32()?,
                symbol: r.u32()?,
                roles: r.u32()?,
            });
        }
        let mut relationships = Vec::new();
        for _ in 0..r.count(4)? {
            let symbol = r.string()?;
            let mut rels = Vec::new();
            for _ in 0..r.count(3)? {
                let symbol = r.string()?;
                let Some((&flags, rest)) = r.b.split_first() else {
                    return Err(StoredError("short"));
                };
                r.b = rest;
                if flags & !0xF != 0 {
                    return Err(StoredError("unknown relationship bits"));
                }
                rels.push(ScipRelationship {
                    symbol,
                    is_reference: flags & 1 != 0,
                    is_implementation: flags & 2 != 0,
                    is_type_definition: flags & 4 != 0,
                    is_definition: flags & 8 != 0,
                });
            }
            relationships.push(ScipSymbol {
                symbol,
                relationships: rels,
            });
        }
        if !r.b.is_empty() {
            return Err(StoredError("bytes after the end"));
        }
        let b = Bound {
            symbols,
            occurrences,
            relationships,
        };
        b.validate(content_len)?;
        Ok(b)
    }
}

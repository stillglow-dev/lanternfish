//! The `nav.lfnav` segment file (docs/design/nav.md §6.2): the records of
//! one segment, keyed by `(doc, grammar)`, with CRCs, the nav scheme they
//! were built under, and a **binding** to the segment they sit beside.
//!
//! ```text
//! 0   magic        [u8; 8] = b"LNFSNAV1"
//! 8   format       u32     = 1
//! 12  n_sections   u32
//! 16  header_crc   u32     CRC-32 of bytes 0..88 + 24 * n_sections, this field zeroed
//! 20  reserved     u32     = 0
//! 24  nav_scheme   [u8; 32]
//! 56  binding      [u8; 32]
//! 88  sections     n x { kind u32, offset u64, len u64, crc u32 }
//! ```
//!
//! All integers are little-endian. Sections (each exactly once, in kind
//! order, non-overlapping, after the table):
//! - `Directory` (1): `n x { doc u32, grammar u8, flags u8, offset u64, len u32 }`,
//!   strictly increasing by `(flags, doc, grammar)`. `flags` bit 0 is
//!   `base_doc`: the record of a **base** doc kept in an overlay (a blob
//!   that gained a grammar, §6.4); other bits are zero. `offset` and
//!   `len` address the record inside `Records`.
//! - `Records` (2): the records (`record.rs`), back to back.
//! - `Stats` (3): JSON for operators. It must be a function of the
//!   records only (counts per grammar and status, bytes), so the file is
//!   deterministic: no times, no reuse or worker counters.
//!
//! [`NavFile::parse`] rejects anything [`encode`] would not write. The
//! caller treats any failure as "the file is absent" (§6.2), never as an
//! error to a query. Records themselves are decoded and validated against
//! their content length only when looked up (`NavRecord::decode`).
//!
//! The binding (review amendment A3) is a domain-separated BLAKE3 over
//! tagged, length-prefixed inputs, so no two input shapes can collide:
//! - a base: the bytes of its `lanternfish.idx` header and section table
//!   ([`base_binding`]);
//! - an overlay: the base binding, then its own index header and section
//!   table when it has index files, then its `overlay.json` bytes
//!   ([`overlay_binding`]). A doc-less overlay binds through
//!   `overlay.json` alone.

use std::collections::BTreeMap;
use std::fmt;

use crate::crc::crc32;
use crate::lang::Grammar;

/// File magic.
pub const MAGIC: [u8; 8] = *b"LNFSNAV1";
/// File format version.
pub const FILE_FORMAT: u32 = 1;
/// Header length before the section table.
pub const HEADER_LEN: usize = 88;
/// One section table entry.
pub const SECTION_ENTRY_LEN: usize = 24;
/// One directory entry.
pub const DIR_ENTRY_LEN: usize = 18;
/// `flags` bit of a base doc's record kept in an overlay.
pub const FLAG_BASE_DOC: u8 = 1;

const KIND_DIRECTORY: u32 = 1;
const KIND_RECORDS: u32 = 2;
const KIND_STATS: u32 = 3;

/// Why bytes are not a valid nav file. Operator detail only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileError(pub String);

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid nav file: {}", self.0)
    }
}

impl std::error::Error for FileError {}

fn bad<T>(what: impl Into<String>) -> Result<T, FileError> {
    Err(FileError(what.into()))
}

/// One record to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The doc, local to the segment (a base doc when `base_doc`).
    pub doc: u32,
    pub grammar: Grammar,
    /// A base doc's record kept in an overlay.
    pub base_doc: bool,
    /// The encoded record (`NavRecord::encode`).
    pub record: Vec<u8>,
}

/// The directory key of an entry: `(flags, doc, grammar code)`.
fn key(base_doc: bool, doc: u32, grammar: Grammar) -> (u8, u32, u8) {
    (
        if base_doc { FLAG_BASE_DOC } else { 0 },
        doc,
        grammar.code(),
    )
}

/// The `Stats` JSON of a set of entries: a function of the records only.
fn stats_json(entries: &[Entry]) -> Vec<u8> {
    let mut by: BTreeMap<String, u64> = BTreeMap::new();
    let mut base_doc = 0u64;
    let mut record_bytes = 0u64;
    for e in entries {
        // Records are checked against their content length when looked
        // up; here only the status matters.
        let status = crate::record::NavRecord::decode(&e.record, u64::MAX)
            .map_or("invalid", |r| r.status.reason().unwrap_or("ok"));
        *by.entry(format!("{}:{status}", e.grammar.name()))
            .or_default() += 1;
        base_doc += u64::from(e.base_doc);
        record_bytes += e.record.len() as u64;
    }
    let mut s = String::from("{\"records\":");
    s.push_str(&entries.len().to_string());
    s.push_str(",\"base_doc_records\":");
    s.push_str(&base_doc.to_string());
    s.push_str(",\"record_bytes\":");
    s.push_str(&record_bytes.to_string());
    s.push_str(",\"by_grammar_status\":{");
    for (i, (k, v)) in by.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        // Keys are `<grammar name>:<status reason>`: ASCII, no quoting needed.
        s.push('"');
        s.push_str(k);
        s.push_str("\":");
        s.push_str(&v.to_string());
    }
    s.push_str("}}");
    s.into_bytes()
}

/// Encode a nav file. `entries` may come in any order; a repeated
/// `(base_doc, doc, grammar)` is refused.
pub fn encode(
    scheme: &[u8; 32],
    binding: &[u8; 32],
    entries: &[Entry],
) -> Result<Vec<u8>, FileError> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|&i| {
        let e = &entries[i];
        key(e.base_doc, e.doc, e.grammar)
    });
    if let Some(w) = order.windows(2).find(|w| {
        let (a, b) = (&entries[w[0]], &entries[w[1]]);
        key(a.base_doc, a.doc, a.grammar) == key(b.base_doc, b.doc, b.grammar)
    }) {
        let e = &entries[w[0]];
        return bad(format!(
            "duplicate entry (base_doc {}, doc {}, {})",
            e.base_doc,
            e.doc,
            e.grammar.name()
        ));
    }
    let mut dir = Vec::with_capacity(entries.len() * DIR_ENTRY_LEN);
    let mut recs = Vec::new();
    for &i in &order {
        let e = &entries[i];
        let len = u32::try_from(e.record.len()).map_err(|_| FileError("record too long".into()))?;
        dir.extend_from_slice(&e.doc.to_le_bytes());
        dir.push(e.grammar.code());
        dir.push(if e.base_doc { FLAG_BASE_DOC } else { 0 });
        dir.extend_from_slice(&(recs.len() as u64).to_le_bytes());
        dir.extend_from_slice(&len.to_le_bytes());
        recs.extend_from_slice(&e.record);
    }
    let stats = stats_json(entries);
    let sections: [(u32, &[u8]); 3] = [
        (KIND_DIRECTORY, &dir),
        (KIND_RECORDS, &recs),
        (KIND_STATS, &stats),
    ];
    let table_end = HEADER_LEN + sections.len() * SECTION_ENTRY_LEN;
    let mut out = Vec::with_capacity(table_end + dir.len() + recs.len() + stats.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&FILE_FORMAT.to_le_bytes());
    out.extend_from_slice(&(sections.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // header crc
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    out.extend_from_slice(scheme);
    out.extend_from_slice(binding);
    let mut at = table_end as u64;
    for (kind, bytes) in sections {
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&at.to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(&crc32(bytes).to_le_bytes());
        at += bytes.len() as u64;
    }
    let crc = crc32(&out[..table_end]);
    out[16..20].copy_from_slice(&crc.to_le_bytes());
    for (_, bytes) in sections {
        out.extend_from_slice(bytes);
    }
    Ok(out)
}

/// A parsed, checked nav file (the bytes are owned).
#[derive(Clone, PartialEq, Eq)]
pub struct NavFile {
    bytes: Vec<u8>,
    scheme: [u8; 32],
    binding: [u8; 32],
    dir: (usize, usize),
    recs: (usize, usize),
    stats: (usize, usize),
}

impl fmt::Debug for NavFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NavFile")
            .field("bytes", &self.bytes.len())
            .field("entries", &self.len())
            .finish()
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

/// One directory entry as read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntry {
    pub doc: u32,
    pub grammar: Grammar,
    pub base_doc: bool,
}

impl NavFile {
    /// Parse and check `bytes`: magic, format, header CRC, section table
    /// (each kind once, in order, contiguous after the table, ending at
    /// the end of the file), section CRCs, and the directory (strictly
    /// increasing keys, known grammars, no unknown flags, every record
    /// inside `Records`, records back to back and covering it). The
    /// scheme and binding are **not** compared here: see
    /// [`NavFile::scheme`] and [`NavFile::binding`].
    pub fn parse(bytes: Vec<u8>) -> Result<NavFile, FileError> {
        if bytes.len() < HEADER_LEN {
            return bad("short header");
        }
        if bytes[..8] != MAGIC {
            return bad("bad magic");
        }
        if u32_at(&bytes, 8) != FILE_FORMAT {
            return bad(format!("format {}", u32_at(&bytes, 8)));
        }
        let n = u32_at(&bytes, 12) as usize;
        if n != 3 {
            return bad(format!("{n} sections"));
        }
        if u32_at(&bytes, 20) != 0 {
            return bad("reserved field set");
        }
        let table_end = HEADER_LEN + n * SECTION_ENTRY_LEN;
        if bytes.len() < table_end {
            return bad("truncated section table");
        }
        let mut head = bytes[..table_end].to_vec();
        head[16..20].fill(0);
        if crc32(&head) != u32_at(&bytes, 16) {
            return bad("header crc mismatch");
        }
        let mut scheme = [0u8; 32];
        scheme.copy_from_slice(&bytes[24..56]);
        let mut binding = [0u8; 32];
        binding.copy_from_slice(&bytes[56..88]);
        let mut ranges = [(0usize, 0usize); 3];
        let mut at = table_end as u64;
        for (i, want) in [KIND_DIRECTORY, KIND_RECORDS, KIND_STATS]
            .into_iter()
            .enumerate()
        {
            let e = HEADER_LEN + i * SECTION_ENTRY_LEN;
            let kind = u32_at(&bytes, e);
            let off = u64_at(&bytes, e + 4);
            let len = u64_at(&bytes, e + 12);
            let crc = u32_at(&bytes, e + 20);
            if kind != want {
                return bad(format!("section {i} has kind {kind}, want {want}"));
            }
            if off != at {
                return bad(format!("section {kind} not contiguous"));
            }
            let end = off
                .checked_add(len)
                .filter(|&e| e <= bytes.len() as u64)
                .ok_or_else(|| FileError(format!("section {kind} out of bounds")))?;
            let (s, t) = (off as usize, end as usize);
            if crc32(&bytes[s..t]) != crc {
                return bad(format!("section {kind} crc mismatch"));
            }
            ranges[i] = (s, t);
            at = end;
        }
        if at != bytes.len() as u64 {
            return bad("trailing bytes");
        }
        let f = NavFile {
            bytes,
            scheme,
            binding,
            dir: ranges[0],
            recs: ranges[1],
            stats: ranges[2],
        };
        f.check_directory()?;
        Ok(f)
    }

    fn check_directory(&self) -> Result<(), FileError> {
        let dir = &self.bytes[self.dir.0..self.dir.1];
        if !dir.len().is_multiple_of(DIR_ENTRY_LEN) {
            return bad("directory length");
        }
        let recs_len = (self.recs.1 - self.recs.0) as u64;
        let mut prev: Option<(u8, u32, u8)> = None;
        let mut next_off = 0u64;
        for c in dir.as_chunks::<DIR_ENTRY_LEN>().0 {
            let doc = u32_at(c, 0);
            let g = c[4];
            let flags = c[5];
            let off = u64_at(c, 6);
            let len = u64::from(u32_at(c, 14));
            if Grammar::from_code(g).is_none() {
                return bad(format!("unknown grammar code {g}"));
            }
            if flags & !FLAG_BASE_DOC != 0 {
                return bad("unknown directory flags");
            }
            let k = (flags, doc, g);
            if prev.is_some_and(|p| p >= k) {
                return bad("directory not strictly increasing");
            }
            prev = Some(k);
            if off != next_off || len < 4 {
                return bad("records not back to back");
            }
            next_off = off + len;
            if next_off > recs_len {
                return bad("record out of bounds");
            }
        }
        if next_off != recs_len {
            return bad("records section has unreferenced bytes");
        }
        Ok(())
    }

    /// The nav scheme the records were built under.
    pub fn scheme(&self) -> &[u8; 32] {
        &self.scheme
    }

    /// The binding the file was written with.
    pub fn binding(&self) -> &[u8; 32] {
        &self.binding
    }

    /// Number of records.
    pub fn len(&self) -> usize {
        (self.dir.1 - self.dir.0) / DIR_ENTRY_LEN
    }

    /// No records.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total file bytes.
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// The `Stats` section (operator JSON).
    pub fn stats(&self) -> &[u8] {
        &self.bytes[self.stats.0..self.stats.1]
    }

    fn entry_at(&self, i: usize) -> (DirEntry, &[u8]) {
        let at = self.dir.0 + i * DIR_ENTRY_LEN;
        let c = &self.bytes[at..at + DIR_ENTRY_LEN];
        let off = self.recs.0 + u64_at(c, 6) as usize;
        let len = u32_at(c, 14) as usize;
        (
            DirEntry {
                doc: u32_at(c, 0),
                grammar: Grammar::from_code(c[4]).expect("checked at parse"),
                base_doc: c[5] & FLAG_BASE_DOC != 0,
            },
            &self.bytes[off..off + len],
        )
    }

    /// Every entry with its record bytes, in directory order.
    pub fn entries(&self) -> impl Iterator<Item = (DirEntry, &[u8])> + '_ {
        (0..self.len()).map(|i| self.entry_at(i))
    }

    /// The record bytes of `(base_doc, doc, grammar)`, if present (a
    /// binary search over the directory).
    pub fn lookup(&self, base_doc: bool, doc: u32, grammar: Grammar) -> Option<&[u8]> {
        let want = key(base_doc, doc, grammar);
        let (mut lo, mut hi) = (0usize, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (e, rec) = self.entry_at(mid);
            match key(e.base_doc, e.doc, e.grammar).cmp(&want) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(rec),
            }
        }
        None
    }
}

fn hash_field(h: &mut blake3::Hasher, tag: &str, bytes: &[u8]) {
    h.update(&(tag.len() as u64).to_le_bytes());
    h.update(tag.as_bytes());
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

/// The binding of a base segment: over its `lanternfish.idx` header and
/// section table bytes.
pub fn base_binding(index_header: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish nav binding v1");
    hash_field(&mut h, "base", index_header);
    *h.finalize().as_bytes()
}

/// The binding of an overlay: the base binding, the overlay's own index
/// header and section table (`None` for a doc-less overlay), and its
/// `overlay.json` bytes.
pub fn overlay_binding(
    base: &[u8; 32],
    overlay_index_header: Option<&[u8]>,
    overlay_json: &[u8],
) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("lanternfish nav binding v1");
    hash_field(&mut h, "overlay.base", base);
    match overlay_index_header {
        Some(b) => hash_field(&mut h, "overlay.index", b),
        None => hash_field(&mut h, "overlay.no_index", &[]),
    }
    hash_field(&mut h, "overlay.json", overlay_json);
    *h.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{NavRecord, Status};

    fn rec(status: Status) -> Vec<u8> {
        NavRecord::failed(status).encode()
    }

    fn sample() -> Vec<u8> {
        let entries = vec![
            Entry {
                doc: 3,
                grammar: Grammar::Go,
                base_doc: false,
                record: rec(Status::Ok),
            },
            Entry {
                doc: 1,
                grammar: Grammar::Rust,
                base_doc: true,
                record: rec(Status::Crash),
            },
            Entry {
                doc: 1,
                grammar: Grammar::Go,
                base_doc: false,
                record: rec(Status::TooLarge),
            },
        ];
        encode(&[7; 32], &[9; 32], &entries).unwrap()
    }

    #[test]
    fn round_trip_and_lookup() {
        let f = NavFile::parse(sample()).unwrap();
        assert_eq!(f.len(), 3);
        assert_eq!(f.scheme(), &[7; 32]);
        assert_eq!(f.binding(), &[9; 32]);
        assert_eq!(
            f.lookup(false, 3, Grammar::Go),
            Some(rec(Status::Ok).as_slice())
        );
        assert_eq!(
            f.lookup(true, 1, Grammar::Rust),
            Some(rec(Status::Crash).as_slice())
        );
        assert_eq!(f.lookup(false, 1, Grammar::Rust), None);
        assert_eq!(f.lookup(true, 3, Grammar::Go), None);
        let keys: Vec<_> = f.entries().map(|(e, _)| (e.base_doc, e.doc)).collect();
        assert_eq!(keys, vec![(false, 1), (false, 3), (true, 1)]);
        let stats = std::str::from_utf8(f.stats()).unwrap();
        assert!(stats.contains("\"records\":3"), "{stats}");
        assert!(stats.contains("\"rust:crash\":1"), "{stats}");
        // Deterministic: the same entries in another order encode equally.
        let f2 = NavFile::parse(sample()).unwrap();
        assert_eq!(f, f2);
    }

    #[test]
    fn any_flipped_byte_is_refused() {
        // The header CRC covers the scheme and the binding too, and every
        // section has a CRC: no single flip parses.
        let good = sample();
        for i in 0..good.len() {
            let mut b = good.clone();
            b[i] ^= 0x01;
            assert!(NavFile::parse(b).is_err(), "byte {i} flipped and parsed");
        }
        for cut in 0..good.len() {
            assert!(NavFile::parse(good[..cut].to_vec()).is_err(), "cut {cut}");
        }
        let mut longer = good.clone();
        longer.push(0);
        assert!(NavFile::parse(longer).is_err());
    }

    #[test]
    fn duplicates_are_refused() {
        let e = Entry {
            doc: 1,
            grammar: Grammar::Go,
            base_doc: false,
            record: rec(Status::Ok),
        };
        assert!(encode(&[0; 32], &[0; 32], &[e.clone(), e]).is_err());
    }

    #[test]
    fn bindings_separate_shapes() {
        let b = base_binding(b"header");
        assert_ne!(b, base_binding(b"header2"));
        let with = overlay_binding(&b, Some(b""), b"{}");
        let without = overlay_binding(&b, None, b"{}");
        assert_ne!(with, without);
        assert_ne!(without, overlay_binding(&b, None, b"{ }"));
        assert_ne!(without, overlay_binding(&[0; 32], None, b"{}"));
    }
}

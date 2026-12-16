//! On-disk layout of a spike index directory.
//!
//! ```text
//! <index_dir>/lanternfish.idx    header + section table + metadata sections (mmapped)
//! <index_dir>/content.bin    raw unique-blob content, concatenated (mmapped)
//! ```
//!
//! `lanternfish.idx` header (little-endian):
//!
//! ```text
//! 0   magic        [u8; 8] = b"LNFSHIDX"
//! 8   format       u32     = FORMAT_VERSION (7; 5 before per-document sums)
//! 12  fold_mode    u32     = fold::FOLD_MODE_ASCII_LOWER
//! 16  gram_len     u32     = 3
//! 20  n_sections   u32
//! 24  header_crc   u32     CRC-32 of the header and section table, this field zeroed
//! 28  reserved     u32
//! 32  n_sections x { kind u32, flags u32, offset u64, len u64, crc u32, reserved u32 }
//! ```
//!
//! Format **v2** (sparse n-grams, `docs/design/sparse-grams.md` section 5.2)
//! has `format = FORMAT_VERSION_V2` (8; 6 before per-document sums), `gram_len` = the minimum gram length (3), and 24 more
//! header bytes before the section table:
//!
//! ```text
//! 32  gram_scheme_id     u32   scheme::SCHEME_SPARSE
//! 36  max_ngram_len      u32
//! 40  key_width          u32   8
//! 44  prune_df           u32   0 = no pruning (the only value accepted)
//! 48  weight_table_hash  u64
//! 56  n_sections x { ... as above }
//! ```
//!
//! v2 adds a [`SectionKind::WeightTable`] section (the exact table bytes,
//! hashed again on open) and 32-byte gram entries for `u64` keys
//! ([`GRAM_ENTRY_LEN_U64`]). Trigram indexes are still written as v1.
//!
//! **Occurrences are a tree catalog** ([`crate::catalog`], lever P2.5):
//! content-addressed tree nodes, a root node per ref and a ref-independent
//! path index, in the `Cat*` sections. Formats 3 (trigram) and 4 (sparse)
//! held a flat `(doc, ref, path)` list instead (`OccIndex` and `Occs`, kinds
//! 5 and 6, now retired); such an index fails to open with a "rebuild the
//! index" error ([`FLAT_OCCURRENCE_ERROR`]).
//!
//! Every section carries its own CRC-32. Sections flagged
//! [`FLAG_EXTERNAL`] live in their own file (offset 0); today that is only
//! the content. Metadata section CRCs are checked on open; the content CRC
//! is checked by [`crate::reader::Index::verify_content`] (it can be large).
//!
//! **Per-document sums** (formats 7 and 8, lane index-robust D1): the
//! [`SectionKind::DocSums`] section holds, per doc, the first 8 bytes of
//! the BLAKE3 hash of its content ([`DOC_SUM_LEN`]). It is metadata, so its
//! own section CRC is checked on open (a flip in a sum is caught there),
//! and [`crate::reader::Index::content`] checks a doc's sum at its first
//! read through a mapping, so corrupt content never reaches an answer
//! (a byte that goes bad on disk after that is caught by the scrub,
//! [`crate::scrub`], within one interval plus one pass). The sums detect bit rot and
//! torn writes; they are not an integrity control against someone who can
//! write the index directory (they would rewrite the sums too). Formats 5
//! and 6 (no sums) still open and serve without per-document checks; an
//! ordinary update or compaction rewrites them as 7 or 8.
//!
//! **Any header change bumps the format version** (R67, design review
//! L7). A reader refuses an index of a version it does not open with a
//! typed refusal the daemon rebuilds on; it does not type the header
//! fields after the version (fold mode, gram length, the v2 scheme fields,
//! a section kind it does not know): those are fatal, so an index whose
//! header changed under an unchanged version crash-loops a rolled-back
//! binary. So a new or changed header field, a new header byte, or a new
//! [`SectionKind`] comes with a new `FORMAT_VERSION` (or
//! `FORMAT_VERSION_V2`), and the version, section count and CRC stay at
//! their offsets. Pinned by `tests::the_header_layout_is_pinned_to_the_format_version`.
//!
//! The layouts were written as format 1 and 2 under the magic `TRIGREPI`
//! and the file name `trigrep.idx` before the project was renamed (decision
//! D12). The numbers were bumped with the new magic; such an index is never
//! read, and opening one fails with a "rebuild the index" error.

use anyhow::{Context, Result, anyhow, bail, ensure};

use crate::refusal::{RebuildReason, refuse};

use crate::crc::crc32;
use crate::fold::{FOLD_MODE_ASCII_LOWER, GRAM_LEN};

/// Main index file name.
pub const INDEX_FILE: &str = "lanternfish.idx";
/// Content file name.
pub const CONTENT_FILE: &str = "content.bin";
/// File magic.
pub const MAGIC: [u8; 8] = *b"LNFSHIDX";
/// Magic of an index written before the rename (D12); rejected on open.
pub const LEGACY_MAGIC: [u8; 8] = *b"TRIGREPI";
/// Index file name used before the rename (D12); never opened.
pub const LEGACY_INDEX_FILE: &str = "trigrep.idx";
/// Error text for an index written before the rename.
pub const LEGACY_INDEX_ERROR: &str = "index was written before the trigrep -> lanternfish rename \
     (old format); rebuild the index with `lanternfish index`";
/// Format version of the trigram (v1) layout, with per-document sums.
pub const FORMAT_VERSION: u32 = 7;
/// Format version of the scheme-tagged layout (sparse grams), with
/// per-document sums.
pub const FORMAT_VERSION_V2: u32 = 8;
/// The trigram layout before per-document sums (still read).
pub const FORMAT_VERSION_NO_DOC_SUMS: u32 = 5;
/// The sparse layout before per-document sums (still read).
pub const FORMAT_VERSION_V2_NO_DOC_SUMS: u32 = 6;
/// Bytes per doc in [`SectionKind::DocSums`]: the first 8 bytes of the
/// BLAKE3 hash of the doc's content.
pub const DOC_SUM_LEN: usize = 8;

/// Every format version this reader opens.
pub const READABLE_VERSIONS: [u32; 4] = [
    FORMAT_VERSION_NO_DOC_SUMS,
    FORMAT_VERSION_V2_NO_DOC_SUMS,
    FORMAT_VERSION,
    FORMAT_VERSION_V2,
];

/// A scheme-tagged (sparse) layout: the v2 header fields follow.
pub fn is_sparse_version(v: u32) -> bool {
    v == FORMAT_VERSION_V2 || v == FORMAT_VERSION_V2_NO_DOC_SUMS
}

/// A layout with [`SectionKind::DocSums`].
pub fn has_doc_sums(v: u32) -> bool {
    v == FORMAT_VERSION || v == FORMAT_VERSION_V2
}

/// The per-document sum of `content`.
pub fn doc_sum(content: &[u8]) -> [u8; DOC_SUM_LEN] {
    let h = blake3::hash(content);
    let mut out = [0u8; DOC_SUM_LEN];
    out.copy_from_slice(&h.as_bytes()[..DOC_SUM_LEN]);
    out
}
/// Versions of the layouts with flat occurrence lists (trigram, sparse),
/// before the tree catalog; rejected on open.
pub const FLAT_OCCURRENCE_VERSIONS: [u32; 2] = [3, 4];
/// Error text for an index with a flat occurrence list.
pub const FLAT_OCCURRENCE_ERROR: &str = "index was written with flat occurrence lists \
     (format 3 or 4, before the tree catalog); rebuild the index with `lanternfish index`";
/// Section lives in its own file.
pub const FLAG_EXTERNAL: u32 = 1;

const HEADER_LEN: usize = 32;
const HEADER_LEN_V2: usize = 56;
const SECTION_ENTRY_LEN: usize = 32;

/// Where every header layout keeps the format version, the section count
/// and the header CRC (R67). A reader of an unknown version checks the
/// CRC under each layout it knows ([`HEADER_LAYOUTS`]) to tell a foreign
/// but intact header from damage, so a later layout must keep these
/// three fields here (pinned by `every_layout_keeps_version_and_crc_in_place`).
const VERSION_AT: usize = 8;
const N_SECTIONS_AT: usize = 20;
const CRC_AT: usize = 24;
/// The fixed header lengths before the section table, one per layout.
const HEADER_LAYOUTS: [usize; 2] = [HEADER_LEN, HEADER_LEN_V2];
/// The most sections a header may list.
const MAX_SECTIONS: usize = 64;

/// Gram table entry: gram u32, df u32, encoding u8, pad [u8; 3], len u32, offset u64.
pub const GRAM_ENTRY_LEN: usize = 24;
/// Gram table entry for `u64` keys (v2): key u64, df u32, encoding u8,
/// pad [u8; 3], len u32, pad u32, offset u64.
pub const GRAM_ENTRY_LEN_U64: usize = 32;
/// Doc table entry: content offset u64, content length u64.
pub const DOC_ENTRY_LEN: usize = 16;

/// Section kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u32)]
pub enum SectionKind {
    /// JSON [`crate::build::Meta`].
    Meta = 1,
    /// Sorted gram table.
    Grams = 2,
    /// Postings lists.
    Postings = 3,
    /// Doc table.
    Docs = 4,
    /// Per-repo Roaring doc bitmaps: n u32, then n x { len u64, bytes }.
    RepoDocs = 7,
    /// Content (external file).
    Content = 8,
    /// Serialized sparse weight table (v2 only).
    WeightTable = 9,
    /// Catalog: `n_nodes + 1` u64 offsets (in entries) into
    /// [`SectionKind::CatEntries`].
    CatNodeIndex = 10,
    /// Catalog: node entries `{ name u32, child u32 }`.
    CatEntries = 11,
    /// Catalog: node keys `{ algo u8, oid [u8; 32] }`.
    CatNodeKeys = 12,
    /// Catalog: entry names.
    CatNames = 13,
    /// Catalog: `{ parent u32, name u32, dir u32 }`, sorted.
    CatDirs = 14,
    /// Catalog: `{ dir u32, name u32, path u32 }`, sorted.
    CatFiles = 15,
    /// Catalog: root node per ref.
    CatRefRoots = 16,
    /// Per-document content sums, [`DOC_SUM_LEN`] bytes per doc (formats 7
    /// and 8).
    DocSums = 17,
}

impl SectionKind {
    /// All kinds a valid index must have.
    pub const REQUIRED: [SectionKind; 13] = [
        SectionKind::Meta,
        SectionKind::Grams,
        SectionKind::Postings,
        SectionKind::Docs,
        SectionKind::RepoDocs,
        SectionKind::Content,
        SectionKind::CatNodeIndex,
        SectionKind::CatEntries,
        SectionKind::CatNodeKeys,
        SectionKind::CatNames,
        SectionKind::CatDirs,
        SectionKind::CatFiles,
        SectionKind::CatRefRoots,
    ];

    /// All kinds a valid v2 index must have.
    pub const REQUIRED_V2: [SectionKind; 14] = [
        SectionKind::Meta,
        SectionKind::Grams,
        SectionKind::Postings,
        SectionKind::Docs,
        SectionKind::RepoDocs,
        SectionKind::Content,
        SectionKind::WeightTable,
        SectionKind::CatNodeIndex,
        SectionKind::CatEntries,
        SectionKind::CatNodeKeys,
        SectionKind::CatNames,
        SectionKind::CatDirs,
        SectionKind::CatFiles,
        SectionKind::CatRefRoots,
    ];

    /// All kinds a valid format-7 index must have.
    pub const REQUIRED_SUMS: [SectionKind; 14] = [
        SectionKind::Meta,
        SectionKind::Grams,
        SectionKind::Postings,
        SectionKind::Docs,
        SectionKind::RepoDocs,
        SectionKind::Content,
        SectionKind::CatNodeIndex,
        SectionKind::CatEntries,
        SectionKind::CatNodeKeys,
        SectionKind::CatNames,
        SectionKind::CatDirs,
        SectionKind::CatFiles,
        SectionKind::CatRefRoots,
        SectionKind::DocSums,
    ];

    /// All kinds a valid format-8 index must have.
    pub const REQUIRED_V2_SUMS: [SectionKind; 15] = [
        SectionKind::Meta,
        SectionKind::Grams,
        SectionKind::Postings,
        SectionKind::Docs,
        SectionKind::RepoDocs,
        SectionKind::Content,
        SectionKind::WeightTable,
        SectionKind::CatNodeIndex,
        SectionKind::CatEntries,
        SectionKind::CatNodeKeys,
        SectionKind::CatNames,
        SectionKind::CatDirs,
        SectionKind::CatFiles,
        SectionKind::CatRefRoots,
        SectionKind::DocSums,
    ];

    /// Required kinds for a format version.
    pub fn required(format_version: u32) -> &'static [SectionKind] {
        match (
            is_sparse_version(format_version),
            has_doc_sums(format_version),
        ) {
            (false, false) => &Self::REQUIRED,
            (true, false) => &Self::REQUIRED_V2,
            (false, true) => &Self::REQUIRED_SUMS,
            (true, true) => &Self::REQUIRED_V2_SUMS,
        }
    }

    fn from_u32(v: u32) -> Result<Self> {
        Ok(match v {
            1 => SectionKind::Meta,
            2 => SectionKind::Grams,
            3 => SectionKind::Postings,
            4 => SectionKind::Docs,
            7 => SectionKind::RepoDocs,
            8 => SectionKind::Content,
            9 => SectionKind::WeightTable,
            10 => SectionKind::CatNodeIndex,
            11 => SectionKind::CatEntries,
            12 => SectionKind::CatNodeKeys,
            13 => SectionKind::CatNames,
            14 => SectionKind::CatDirs,
            15 => SectionKind::CatFiles,
            16 => SectionKind::CatRefRoots,
            17 => SectionKind::DocSums,
            _ => bail!("unknown section kind {v}"),
        })
    }
}

/// One section table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Section {
    /// Kind.
    pub kind: SectionKind,
    /// Flags ([`FLAG_EXTERNAL`]).
    pub flags: u32,
    /// Byte offset in its file.
    pub offset: u64,
    /// Byte length.
    pub len: u64,
    /// CRC-32 of the section bytes.
    pub crc: u32,
}

/// The v2 scheme fields of a header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemeHeader {
    /// `gram_scheme_id` ([`crate::scheme::SCHEME_SPARSE`]).
    pub gram_scheme_id: u32,
    /// `max_ngram_len`.
    pub max_ngram_len: u32,
    /// Gram key width in bytes.
    pub key_width: u32,
    /// Long-gram pruning threshold (0 = none).
    pub prune_df: u32,
    /// `weight_table_hash`.
    pub weight_table_hash: u64,
}

/// Parsed header.
#[derive(Debug, Clone)]
pub struct Header {
    /// Format version.
    pub format_version: u32,
    /// Fold mode.
    pub fold_mode: u32,
    /// Gram length (v2: the minimum gram length).
    pub gram_len: u32,
    /// v2 scheme fields (`None` in v1).
    pub scheme: Option<SchemeHeader>,
    /// Sections.
    pub sections: Vec<Section>,
}

impl Header {
    /// Length of the encoded v1 header for `n` sections.
    pub fn encoded_len(n: usize) -> usize {
        HEADER_LEN + n * SECTION_ENTRY_LEN
    }

    /// Length of the encoded header of `format_version` for `n` sections.
    pub fn encoded_len_for(format_version: u32, n: usize) -> usize {
        if is_sparse_version(format_version) {
            HEADER_LEN_V2 + n * SECTION_ENTRY_LEN
        } else {
            Self::encoded_len(n)
        }
    }

    /// Encode with the CRC filled in.
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(Self::encoded_len_for(
            self.format_version,
            self.sections.len(),
        ));
        b.extend_from_slice(&MAGIC);
        b.extend_from_slice(&self.format_version.to_le_bytes());
        b.extend_from_slice(&self.fold_mode.to_le_bytes());
        b.extend_from_slice(&self.gram_len.to_le_bytes());
        b.extend_from_slice(&(self.sections.len() as u32).to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // crc placeholder
        b.extend_from_slice(&0u32.to_le_bytes());
        if let Some(sh) = &self.scheme {
            b.extend_from_slice(&sh.gram_scheme_id.to_le_bytes());
            b.extend_from_slice(&sh.max_ngram_len.to_le_bytes());
            b.extend_from_slice(&sh.key_width.to_le_bytes());
            b.extend_from_slice(&sh.prune_df.to_le_bytes());
            b.extend_from_slice(&sh.weight_table_hash.to_le_bytes());
        }
        for s in &self.sections {
            b.extend_from_slice(&(s.kind as u32).to_le_bytes());
            b.extend_from_slice(&s.flags.to_le_bytes());
            b.extend_from_slice(&s.offset.to_le_bytes());
            b.extend_from_slice(&s.len.to_le_bytes());
            b.extend_from_slice(&s.crc.to_le_bytes());
            b.extend_from_slice(&0u32.to_le_bytes());
        }
        let crc = crc32(&b);
        b[CRC_AT..CRC_AT + 4].copy_from_slice(&crc.to_le_bytes());
        b
    }

    /// Decode and validate magic, version, fold mode, gram length and the
    /// header CRC.
    pub fn decode(file: &[u8]) -> Result<Header> {
        ensure!(file.len() >= HEADER_LEN, "index file too short");
        if file[..8] == LEGACY_MAGIC {
            return Err(refuse(
                RebuildReason::FormatVersion,
                anyhow!("{LEGACY_INDEX_ERROR}"),
            ));
        }
        ensure!(file[..8] == MAGIC, "not a lanternfish index (bad magic)");
        let format_version = read_u32(file, VERSION_AT)?;
        let retired = FLAT_OCCURRENCE_VERSIONS.contains(&format_version);
        if retired || !READABLE_VERSIONS.contains(&format_version) {
            // A version this reader does not open: intact (another
            // release's) only if the header CRC passes under a layout this
            // reader knows. Otherwise it is a later layout or a flipped
            // bit, which cannot be told apart (rebuilt, the old directory
            // kept).
            let reason = if crc_passes_under_a_known_layout(file) {
                RebuildReason::FormatVersion
            } else {
                RebuildReason::UnverifiedFormatVersion
            };
            let e = if retired {
                anyhow!("{FLAT_OCCURRENCE_ERROR}")
            } else {
                anyhow!(
                    "unsupported index format version {format_version} \
                     (this reader opens {READABLE_VERSIONS:?}); rebuild the index with `lanternfish index`"
                )
            };
            return Err(refuse(reason, e));
        }
        let fold_mode = read_u32(file, 12)?;
        ensure!(
            fold_mode == FOLD_MODE_ASCII_LOWER,
            "unsupported fold mode {fold_mode}"
        );
        let gram_len = read_u32(file, 16)?;
        ensure!(
            gram_len as usize == GRAM_LEN,
            "unsupported gram length {gram_len}"
        );
        let n = read_u32(file, N_SECTIONS_AT)? as usize;
        ensure!(n <= MAX_SECTIONS, "implausible section count {n}");
        let (scheme, table_at) = if is_sparse_version(format_version) {
            ensure!(file.len() >= HEADER_LEN_V2, "index file too short");
            let sh = SchemeHeader {
                gram_scheme_id: read_u32(file, 32)?,
                max_ngram_len: read_u32(file, 36)?,
                key_width: read_u32(file, 40)?,
                prune_df: read_u32(file, 44)?,
                weight_table_hash: read_u64(file, 48)?,
            };
            ensure!(
                sh.key_width == 8,
                "unsupported v2 key width {}",
                sh.key_width
            );
            (Some(sh), HEADER_LEN_V2)
        } else {
            (None, HEADER_LEN)
        };
        let end = Self::encoded_len_for(format_version, n);
        ensure!(file.len() >= end, "truncated section table");
        ensure!(header_crc_ok(file, end), "index header CRC mismatch");
        let mut sections = Vec::with_capacity(n);
        for i in 0..n {
            let at = table_at + i * SECTION_ENTRY_LEN;
            sections.push(Section {
                kind: SectionKind::from_u32(read_u32(file, at)?)?,
                flags: read_u32(file, at + 4)?,
                offset: read_u64(file, at + 8)?,
                len: read_u64(file, at + 16)?,
                crc: read_u32(file, at + 24)?,
            });
        }
        Ok(Header {
            format_version,
            fold_mode,
            gram_len,
            scheme,
            sections,
        })
    }

    /// Bytes per gram table entry.
    pub fn gram_entry_len(&self) -> usize {
        match &self.scheme {
            Some(sh) if sh.key_width == 8 => GRAM_ENTRY_LEN_U64,
            _ => GRAM_ENTRY_LEN,
        }
    }

    /// The entry for `kind`.
    pub fn section(&self, kind: SectionKind) -> Result<Section> {
        self.sections
            .iter()
            .find(|s| s.kind == kind)
            .copied()
            .with_context(|| format!("index is missing section {kind:?}"))
    }
}

/// Whether the header CRC of `file` passes over its first `end` bytes.
fn header_crc_ok(file: &[u8], end: usize) -> bool {
    let (Some(head), Ok(stored)) = (file.get(..end), read_u32(file, CRC_AT)) else {
        return false;
    };
    let mut copy = head.to_vec();
    copy[CRC_AT..CRC_AT + 4].fill(0);
    crc32(&copy) == stored
}

/// Whether the header CRC passes under some header layout this reader
/// knows ([`HEADER_LAYOUTS`]), with the section count the header gives.
fn crc_passes_under_a_known_layout(file: &[u8]) -> bool {
    let Ok(n) = read_u32(file, N_SECTIONS_AT) else {
        return false;
    };
    let n = n as usize;
    n <= MAX_SECTIONS
        && HEADER_LAYOUTS
            .iter()
            .any(|len| header_crc_ok(file, len + n * SECTION_ENTRY_LEN))
}

/// Read a little-endian u32 at `at`.
pub fn read_u32(b: &[u8], at: usize) -> Result<u32> {
    let s = b
        .get(at..at + 4)
        .with_context(|| format!("read past end at {at}"))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Read a little-endian u64 at `at`.
pub fn read_u64(b: &[u8], at: usize) -> Result<u64> {
    let s = b
        .get(at..at + 8)
        .with_context(|| format!("read past end at {at}"))?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Ok(u64::from_le_bytes(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip_and_crc() {
        let h = Header {
            format_version: FORMAT_VERSION,
            fold_mode: FOLD_MODE_ASCII_LOWER,
            gram_len: 3,
            scheme: None,
            sections: vec![Section {
                kind: SectionKind::Meta,
                flags: 0,
                offset: 64,
                len: 10,
                crc: 7,
            }],
        };
        let mut b = h.encode();
        let d = Header::decode(&b).unwrap();
        assert_eq!(d.sections, h.sections);
        assert_eq!(d.scheme, None);
        assert_eq!(b.len(), Header::encoded_len(1));
        let v2 = Header {
            format_version: FORMAT_VERSION_V2,
            scheme: Some(SchemeHeader {
                gram_scheme_id: 2,
                max_ngram_len: 16,
                key_width: 8,
                prune_df: 0,
                weight_table_hash: 0xdead_beef_0123_4567,
            }),
            ..h.clone()
        };
        let e2 = v2.encode();
        assert_eq!(e2.len(), Header::encoded_len_for(FORMAT_VERSION_V2, 1));
        let d2 = Header::decode(&e2).unwrap();
        assert_eq!(d2.scheme, v2.scheme);
        assert_eq!(d2.sections, v2.sections);
        assert_eq!(d2.gram_entry_len(), GRAM_ENTRY_LEN_U64);
        b[40] ^= 1;
        assert!(Header::decode(&b).is_err());
        let mut b = h.encode();
        b[0] = b'X';
        assert!(
            Header::decode(&b)
                .unwrap_err()
                .to_string()
                .contains("magic")
        );
    }

    /// An index with the flat occurrence lists of formats 3 and 4 names the
    /// fix instead of failing on its version.
    #[test]
    fn flat_occurrence_formats_ask_for_a_rebuild() {
        for v in FLAT_OCCURRENCE_VERSIONS {
            let h = Header {
                format_version: v,
                fold_mode: FOLD_MODE_ASCII_LOWER,
                gram_len: GRAM_LEN as u32,
                scheme: None,
                sections: vec![],
            };
            let err = Header::decode(&h.encode()).unwrap_err();
            assert_eq!(
                crate::refusal::needs_rebuild(&err),
                Some(crate::refusal::RebuildReason::FormatVersion)
            );
            let err = format!("{err:#}");
            assert!(err.contains("rebuild the index"), "{err}");
            assert!(err.contains("flat occurrence"), "{err}");
        }
        // The retired section kinds are not accepted either.
        assert!(SectionKind::from_u32(5).is_err());
        assert!(SectionKind::from_u32(6).is_err());
    }

    fn sample(format_version: u32) -> Header {
        Header {
            format_version,
            fold_mode: FOLD_MODE_ASCII_LOWER,
            gram_len: GRAM_LEN as u32,
            scheme: is_sparse_version(format_version).then_some(SchemeHeader {
                gram_scheme_id: 2,
                max_ngram_len: 16,
                key_width: 8,
                prune_df: 0,
                weight_table_hash: 0xdead_beef_0123_4567,
            }),
            sections: vec![Section {
                kind: SectionKind::Meta,
                flags: 0,
                offset: 128,
                len: 10,
                crc: 7,
            }],
        }
    }

    /// Every header layout keeps the version, the section count and the
    /// CRC at the same offsets (R67): the check of an unknown version's
    /// CRC under each known layout relies on it.
    #[test]
    fn every_layout_keeps_version_and_crc_in_place() {
        let mut lens = std::collections::BTreeSet::new();
        for v in READABLE_VERSIONS
            .into_iter()
            .chain(FLAT_OCCURRENCE_VERSIONS)
        {
            let h = sample(v);
            let b = h.encode();
            assert_eq!(read_u32(&b, VERSION_AT).unwrap(), v);
            assert_eq!(read_u32(&b, N_SECTIONS_AT).unwrap(), 1);
            let fixed = b.len() - SECTION_ENTRY_LEN;
            assert!(HEADER_LAYOUTS.contains(&fixed), "{v}: {fixed}");
            lens.insert(fixed);
            assert!(header_crc_ok(&b, b.len()), "{v}");
            assert!(crc_passes_under_a_known_layout(&b), "{v}");
        }
        // Every listed layout is one some version writes.
        assert_eq!(lens.into_iter().collect::<Vec<_>>(), HEADER_LAYOUTS);
    }

    /// The header layout of each format version this build writes, as
    /// the BLAKE3 of [`sample`] encoded with every section kind, and the
    /// section kinds it knows.
    /// A change to any of them without a new version fails here: add a
    /// row for the new version instead (module docs, L7).
    const HEADER_LAYOUT_PINS: [(u32, &str); 2] = [
        (
            FORMAT_VERSION,
            "e0237efc960f9eae8446c199d924948b5afa9a77bca6adbe9631414cb2412c59",
        ),
        (
            FORMAT_VERSION_V2,
            "402baaf24a90de5b56a46fb6d2f3e3ce1ba5f6d429deead0a819074470b419a2",
        ),
    ];
    const SECTION_KINDS_PIN: (u32, u32, &[u32]) = (
        FORMAT_VERSION,
        FORMAT_VERSION_V2,
        &[1, 2, 3, 4, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17],
    );

    #[test]
    fn the_header_layout_is_pinned_to_the_format_version() {
        // Every field of the header types, by an exhaustive destructuring:
        // a new field fails to compile here.
        let Header {
            format_version: _,
            fold_mode: _,
            gram_len: _,
            scheme: _,
            sections: _,
        } = sample(FORMAT_VERSION);
        let SchemeHeader {
            gram_scheme_id: _,
            max_ngram_len: _,
            key_width: _,
            prune_df: _,
            weight_table_hash: _,
        } = sample(FORMAT_VERSION_V2).scheme.unwrap();
        let Section {
            kind: _,
            flags: _,
            offset: _,
            len: _,
            crc: _,
        } = sample(FORMAT_VERSION).sections[0];
        for (v, want) in HEADER_LAYOUT_PINS {
            let mut h = sample(v);
            // Every section kind, so a kind's number is pinned too.
            h.sections = (0..64)
                .filter_map(|k| SectionKind::from_u32(k).ok())
                .map(|kind| Section {
                    kind,
                    flags: 0,
                    offset: 0,
                    len: 0,
                    crc: 0,
                })
                .collect();
            assert_eq!(
                blake3::hash(&h.encode()).to_hex().as_str(),
                want,
                "the format {v} header layout changed: bump the format version (format.rs docs)"
            );
        }
        let kinds: Vec<u32> = (0..64)
            .filter(|k| SectionKind::from_u32(*k).is_ok())
            .collect();
        assert_eq!(
            (FORMAT_VERSION, FORMAT_VERSION_V2, kinds.as_slice()),
            SECTION_KINDS_PIN,
            "a section kind changed: bump the format version (format.rs docs)"
        );
    }

    /// An unknown version is typed by whether its header is intact: a
    /// later release's header (CRC fixed up) is `FormatVersion`, rebuilt as
    /// usual; a flipped version bit of a header this reader writes is
    /// `UnverifiedFormatVersion` (the old directory kept) or, when the flip
    /// lands on a readable version, a CRC mismatch. Never `FormatVersion`.
    #[test]
    fn a_flipped_version_bit_is_never_taken_for_a_foreign_header() {
        use crate::refusal::{RebuildReason, needs_rebuild};
        for v in [FORMAT_VERSION, FORMAT_VERSION_V2] {
            let good = sample(v).encode();
            for bit in 0..32 {
                let mut b = good.clone();
                b[VERSION_AT + bit / 8] ^= 1 << (bit % 8);
                let e = Header::decode(&b).unwrap_err();
                let r = needs_rebuild(&e);
                assert!(
                    r.is_none() || r == Some(RebuildReason::UnverifiedFormatVersion),
                    "{v} bit {bit}: {r:?}: {e:#}"
                );
            }
            // A later release's intact header of the same layout.
            let mut later = sample(v);
            later.format_version = 99;
            let mut b = later.encode();
            assert_eq!(
                needs_rebuild(&Header::decode(&b).unwrap_err()),
                Some(RebuildReason::FormatVersion)
            );
            // ... and a damaged one.
            b[CRC_AT] ^= 1;
            assert_eq!(
                needs_rebuild(&Header::decode(&b).unwrap_err()),
                Some(RebuildReason::UnverifiedFormatVersion)
            );
        }
    }

    /// An index from before the rename names the fix instead of failing on
    /// its version or as an unknown file.
    #[test]
    fn legacy_magic_asks_for_a_rebuild() {
        let h = Header {
            format_version: 1,
            fold_mode: FOLD_MODE_ASCII_LOWER,
            gram_len: GRAM_LEN as u32,
            scheme: None,
            sections: vec![],
        };
        let mut b = h.encode();
        b[..8].copy_from_slice(&LEGACY_MAGIC);
        let err = format!("{:#}", Header::decode(&b).unwrap_err());
        assert!(err.contains("rebuild the index"), "{err}");
        assert!(!err.contains("format version"), "{err}");
    }
}

//! Gram schemes: how a folded byte string is cut into index grams, on the
//! index side ([`GramScheme::build_all`]) and the query side
//! ([`GramScheme::covering`]).
//!
//! The P1 spike's scheme is [`TrigramScheme`] (case-folded, doc-only
//! trigrams, 24-bit packed `u32` keys). Lever P2.1 adds sparse n-grams with
//! hashed `u64` keys behind the same trait ([`crate::sparse`]; design:
//! `docs/design/sparse-grams.md`). The planner ([`crate::plan::plan_with`])
//! and the builder ([`crate::build::IndexBuilder::with_scheme`]) are generic
//! over the scheme, so swapping one for the other changes no call site.
//!
//! # Contract (soundness invariant G1, strategy §4.2)
//!
//! If a literal `L` occurs in a document `D` (case-insensitively under D3's
//! ASCII-only folding), then `covering(fold(L)) ⊆ doc_keys(D)` whenever
//! `fold(L)` contains no `\n`. Every scheme must guarantee it through two
//! properties, each covered by a property test:
//!
//! 1. **Locality.** Whether a substring is a gram depends only on that
//!    substring's own bytes (and the scheme's fixed parameters: weight table,
//!    `min_gram_len`, `max_gram_len`). Never on its position, its neighbours,
//!    the document length, or any forced boundary. Hence `s ⊑ t` implies
//!    `build_all(s) ⊆ build_all(t)`.
//! 2. **Covering is a subset.** `covering(s) ⊆ build_all(s)`, computed from
//!    `s` alone. Which subset is chosen affects precision only.
//!
//! Both sides receive bytes folded by the one function [`crate::fold::fold`]
//! / [`crate::fold::fold_byte`]; a scheme never folds differently.

use std::fmt::Debug;
use std::hash::Hash;

use crate::fold::{GRAM_LEN, doc_grams, fold_byte, gram_display, trigrams_of_folded};

/// A gram key as stored in a gram table and used in plans.
pub trait GramKey: Copy + Ord + Eq + Hash + Debug + Send + Sync + 'static {
    /// Encoded width in bytes (little-endian on disk).
    const WIDTH: usize;
    /// Append the little-endian encoding.
    fn write_le(self, out: &mut Vec<u8>);
    /// Decode from the first [`GramKey::WIDTH`] bytes of `b` (little-endian).
    /// Panics if `b` is shorter.
    fn read_le(b: &[u8]) -> Self;
}

impl GramKey for u32 {
    const WIDTH: usize = 4;
    fn write_le(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }
    fn read_le(b: &[u8]) -> Self {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }
}

impl GramKey for u64 {
    const WIDTH: usize = 8;
    fn write_le(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }
    fn read_le(b: &[u8]) -> Self {
        let mut a = [0u8; 8];
        a.copy_from_slice(&b[..8]);
        u64::from_le_bytes(a)
    }
}

/// `gram_scheme_id` of [`TrigramScheme`] (the format-v1 implicit scheme).
pub const SCHEME_TRIGRAM: u32 = 1;
/// `gram_scheme_id` of [`crate::sparse::SparseScheme`] (P2.1, format v2).
pub const SCHEME_SPARSE: u32 = 2;

/// A way of cutting folded bytes into index grams. See the module docs for
/// the soundness contract every implementation must meet.
pub trait GramScheme: Debug + Send + Sync {
    /// Key type of this scheme's gram table.
    type Key: GramKey;

    /// Stable scheme identifier, recorded as `gram_scheme_id` in a segment
    /// header ([`SCHEME_TRIGRAM`], [`SCHEME_SPARSE`]).
    fn scheme_id(&self) -> u32;

    /// `weight_table_hash` of the scheme's parameters (weight table, fold
    /// mode, length bounds). Segments are merged and planned only against a
    /// scheme with the same value. `0` for parameterless schemes.
    fn table_hash(&self) -> u64;

    /// Shortest gram, in bytes. Folded strings shorter than this have no
    /// grams and plan as "no information" (a full scan, or the P2.2
    /// short-pattern path).
    fn min_gram_len(&self) -> usize;

    /// Longest gram, in bytes (`max_ngram_length`). Applied identically on
    /// both sides.
    fn max_gram_len(&self) -> usize;

    /// Every gram of the folded string `s`, appended to `out` in any order,
    /// possibly with duplicates. Grams that span a `\n` are included here;
    /// [`GramScheme::doc_keys`] is what drops them for documents.
    fn build_all(&self, s: &[u8], out: &mut Vec<Self::Key>);

    /// The grams a document must contain if it contains the folded string
    /// `s`: any subset of [`GramScheme::build_all`] of `s`, appended to
    /// `out`. Empty when `s` is shorter than [`GramScheme::min_gram_len`].
    fn covering(&self, s: &[u8], out: &mut Vec<Self::Key>);

    /// Render a key for diagnostics.
    fn display_key(&self, key: Self::Key) -> String;

    /// The exact serialized parameters (weight table) a segment must embed
    /// so that its reader rebuilds the identical scheme. `None` for
    /// parameterless schemes.
    fn table_bytes(&self) -> Option<&[u8]> {
        None
    }

    /// The distinct keys of a raw document, sorted ascending: the document
    /// is folded, and grams containing `\n` are dropped (matching is per
    /// line, contracts §3.2, so no match ever needs one). By locality this is
    /// `build_all` of each line, unioned.
    fn doc_keys(&self, raw: &[u8]) -> Vec<Self::Key> {
        let folded: Vec<u8> = raw.iter().map(|&b| fold_byte(b)).collect();
        let mut out = Vec::with_capacity(folded.len());
        for line in folded.split(|&b| b == b'\n') {
            self.build_all(line, &mut out);
        }
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// The P1 spike scheme: every folded trigram, keyed by its three bytes
/// packed into 24 bits ([`crate::fold::gram_key`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrigramScheme;

impl GramScheme for TrigramScheme {
    type Key = u32;

    fn scheme_id(&self) -> u32 {
        SCHEME_TRIGRAM
    }

    fn table_hash(&self) -> u64 {
        0
    }

    fn min_gram_len(&self) -> usize {
        GRAM_LEN
    }

    fn max_gram_len(&self) -> usize {
        GRAM_LEN
    }

    fn build_all(&self, s: &[u8], out: &mut Vec<u32>) {
        out.extend(trigrams_of_folded(s));
    }

    fn covering(&self, s: &[u8], out: &mut Vec<u32>) {
        // Every trigram: the spike planner's behaviour (no subset selection).
        out.extend(trigrams_of_folded(s));
    }

    fn display_key(&self, key: u32) -> String {
        gram_display(key)
    }

    /// Same result as the default method, without the folded copy.
    fn doc_keys(&self, raw: &[u8]) -> Vec<u32> {
        doc_grams(raw)
    }
}

/// One of the concrete schemes, chosen at run time (CLI flag on build, the
/// index header on open).
#[derive(Debug, Clone, PartialEq)]
pub enum AnyScheme {
    /// [`TrigramScheme`] (format v1).
    Trigram,
    /// [`crate::sparse::SparseScheme`] (format v2).
    Sparse(crate::sparse::SparseScheme),
}

impl AnyScheme {
    /// Short name: `trigram` or `sparse`.
    pub fn name(&self) -> &'static str {
        match self {
            AnyScheme::Trigram => "trigram",
            AnyScheme::Sparse(_) => "sparse",
        }
    }

    /// [`GramScheme::scheme_id`].
    pub fn scheme_id(&self) -> u32 {
        match self {
            AnyScheme::Trigram => TrigramScheme.scheme_id(),
            AnyScheme::Sparse(s) => s.scheme_id(),
        }
    }

    /// [`GramScheme::table_hash`].
    pub fn table_hash(&self) -> u64 {
        match self {
            AnyScheme::Trigram => TrigramScheme.table_hash(),
            AnyScheme::Sparse(s) => s.table_hash(),
        }
    }

    /// [`GramScheme::max_gram_len`].
    pub fn max_gram_len(&self) -> usize {
        match self {
            AnyScheme::Trigram => TrigramScheme.max_gram_len(),
            AnyScheme::Sparse(s) => s.max_gram_len(),
        }
    }

    /// A one-line description for logs and stats.
    pub fn describe(&self) -> String {
        match self {
            AnyScheme::Trigram => "trigram".into(),
            AnyScheme::Sparse(s) => format!(
                "sparse(max_ngram_len={}, weight_table_hash={:016x})",
                s.max_gram_len(),
                s.table_hash()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default `doc_keys` path (fold, split lines, build_all) and the
    /// trigram override (`doc_grams`) must agree byte for byte.
    #[test]
    fn trigram_doc_keys_override_matches_default() {
        #[derive(Debug)]
        struct ViaDefault;
        impl GramScheme for ViaDefault {
            type Key = u32;
            fn scheme_id(&self) -> u32 {
                SCHEME_TRIGRAM
            }
            fn table_hash(&self) -> u64 {
                0
            }
            fn min_gram_len(&self) -> usize {
                3
            }
            fn max_gram_len(&self) -> usize {
                3
            }
            fn build_all(&self, s: &[u8], out: &mut Vec<u32>) {
                TrigramScheme.build_all(s, out);
            }
            fn covering(&self, s: &[u8], out: &mut Vec<u32>) {
                TrigramScheme.covering(s, out);
            }
            fn display_key(&self, key: u32) -> String {
                TrigramScheme.display_key(key)
            }
        }
        let docs: &[&[u8]] = &[
            b"",
            b"ab",
            b"abc",
            b"ABab\nabc",
            b"\n\n\nxyz\r\nQRS\n",
            b"HttpClient fooClient\n\tFOO_client()\xff\x00\n",
            "\u{212A}elvin \u{17F} caf\u{e9}".as_bytes(),
        ];
        for d in docs {
            assert_eq!(TrigramScheme.doc_keys(d), ViaDefault.doc_keys(d), "{d:?}");
        }
    }

    /// Locality (property 1) and covering ⊆ build_all (property 2) on every
    /// substring of a small string.
    #[test]
    fn trigram_scheme_is_local_and_covering_is_subset() {
        let t = b"if err != nil { return fooClient.Do(req) }";
        let mut all = Vec::new();
        TrigramScheme.build_all(t, &mut all);
        for i in 0..t.len() {
            for j in i..=t.len() {
                let s = &t[i..j];
                let mut sub = Vec::new();
                TrigramScheme.build_all(s, &mut sub);
                let mut cov = Vec::new();
                TrigramScheme.covering(s, &mut cov);
                assert!(sub.iter().all(|k| all.contains(k)));
                assert!(cov.iter().all(|k| sub.contains(k)));
                assert_eq!(cov.is_empty(), s.len() < TrigramScheme.min_gram_len());
            }
        }
    }
}

//! Bigram document frequencies over an index's unique blobs (research for a
//! bigram side index; `docs/research/bigram-df.md`).
//!
//! A query literal of 2 bytes has no trigram, so the spike scans every
//! document for it (C3). A bigram side index would answer it from a
//! posting list instead; whether that pays depends on how many documents
//! hold a typical bigram. [`bigram_df`] counts, for each of the 65,536 byte
//! pairs, the documents that contain it on one line (pairs spanning `\n`
//! cannot match a single-line literal and are skipped, as trigrams are),
//! both raw (case-sensitive queries) and ASCII-folded (case-insensitive).

use anyhow::Result;
use rayon::prelude::*;

use crate::fold::fold_byte;
use crate::reader::Index;

/// Number of distinct byte pairs.
pub const N_BIGRAMS: usize = 1 << 16;

/// Document frequency of every bigram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigramDf {
    /// Documents (unique blobs) scanned.
    pub docs: u64,
    /// Content bytes scanned.
    pub bytes: u64,
    /// `raw[(a << 8) | b]`: documents with the bytes `a b` on one line.
    pub raw: Vec<u32>,
    /// The same over ASCII-folded content.
    pub folded: Vec<u32>,
    /// `raw_bytes[k]`: total size of the documents counted in `raw[k]`
    /// (the bytes a bigram-filtered scan would still verify).
    pub raw_bytes: Vec<u64>,
    /// The same for `folded`.
    pub folded_bytes: Vec<u64>,
}

/// The key of the pair `a b`.
pub fn key(a: u8, b: u8) -> usize {
    (usize::from(a) << 8) | usize::from(b)
}

/// Set the bits of every same-line pair of `content` in `raw` and `folded`
/// (each `N_BIGRAMS` bits).
fn mark(content: &[u8], raw: &mut [u64], folded: &mut [u64]) {
    for w in content.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a == b'\n' || b == b'\n' {
            continue;
        }
        let k = key(a, b);
        raw[k >> 6] |= 1 << (k & 63);
        let f = key(fold_byte(a), fold_byte(b));
        folded[f >> 6] |= 1 << (f & 63);
    }
}

/// Count bigram document frequencies over every document of `index`.
pub fn bigram_df(index: &Index) -> Result<BigramDf> {
    const WORDS: usize = N_BIGRAMS / 64;
    let n = index.n_docs();
    let zero = || Acc {
        docs: 0,
        bytes: 0,
        raw: vec![0u32; N_BIGRAMS],
        folded: vec![0u32; N_BIGRAMS],
        raw_bytes: vec![0u64; N_BIGRAMS],
        folded_bytes: vec![0u64; N_BIGRAMS],
        raw_bits: vec![0u64; WORDS],
        folded_bits: vec![0u64; WORDS],
    };
    let acc = (0..n)
        .into_par_iter()
        .try_fold(zero, |mut acc, doc| -> Result<_> {
            let content = index.content(doc)?;
            let len = content.len() as u64;
            acc.raw_bits.fill(0);
            acc.folded_bits.fill(0);
            mark(content, &mut acc.raw_bits, &mut acc.folded_bits);
            for w in 0..WORDS {
                let mut r = acc.raw_bits[w];
                while r != 0 {
                    let k = w * 64 + r.trailing_zeros() as usize;
                    acc.raw[k] += 1;
                    acc.raw_bytes[k] += len;
                    r &= r - 1;
                }
                let mut f = acc.folded_bits[w];
                while f != 0 {
                    let k = w * 64 + f.trailing_zeros() as usize;
                    acc.folded[k] += 1;
                    acc.folded_bytes[k] += len;
                    f &= f - 1;
                }
            }
            acc.docs += 1;
            acc.bytes += len;
            Ok(acc)
        })
        .try_reduce(zero, |mut a, b| {
            a.docs += b.docs;
            a.bytes += b.bytes;
            add(&mut a.raw, &b.raw);
            add(&mut a.folded, &b.folded);
            add(&mut a.raw_bytes, &b.raw_bytes);
            add(&mut a.folded_bytes, &b.folded_bytes);
            Ok(a)
        })?;
    Ok(BigramDf {
        docs: acc.docs,
        bytes: acc.bytes,
        raw: acc.raw,
        folded: acc.folded,
        raw_bytes: acc.raw_bytes,
        folded_bytes: acc.folded_bytes,
    })
}

/// Per-thread accumulator of [`bigram_df`].
struct Acc {
    docs: u64,
    bytes: u64,
    raw: Vec<u32>,
    folded: Vec<u32>,
    raw_bytes: Vec<u64>,
    folded_bytes: Vec<u64>,
    raw_bits: Vec<u64>,
    folded_bits: Vec<u64>,
}

fn add<T: Copy + std::ops::AddAssign>(a: &mut [T], b: &[T]) {
    for (x, &y) in a.iter_mut().zip(b) {
        *x += y;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_on_one_line_raw_and_folded() {
        let mut raw = vec![0u64; N_BIGRAMS / 64];
        let mut folded = vec![0u64; N_BIGRAMS / 64];
        mark(b"Ab\nc", &mut raw, &mut folded);
        let has = |v: &[u64], k: usize| v[k >> 6] & (1 << (k & 63)) != 0;
        assert!(has(&raw, key(b'A', b'b')));
        assert!(!has(&raw, key(b'a', b'b')));
        assert!(has(&folded, key(b'a', b'b')));
        assert!(!has(&raw, key(b'b', b'\n')));
        assert!(!has(&raw, key(b'b', b'c')));
        let count = |v: &[u64]| v.iter().map(|w| w.count_ones()).sum::<u32>();
        assert_eq!((count(&raw), count(&folded)), (1, 1));
    }
}

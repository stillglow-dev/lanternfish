//! Sparse n-grams (lever P2.1): the second [`GramScheme`], specified in
//! `docs/design/sparse-grams.md` (sections 2 to 5).
//!
//! Written clean-room from the published prose descriptions only (ClickHouse
//! `sparseGrams` docs, GitHub's Blackbird post, Cursor's regex-index post;
//! design note section 1). No code from `danlark1/sparse_ngrams` or its ports
//! was read.
//!
//! # The rule
//!
//! Every ordered pair of folded bytes `(a, b)` has a weight
//! `W[a * 256 + b]` from a [`WeightTable`]. For a folded string `s`, pair
//! position `p` has weight `w_p = W[s[p], s[p+1]]`. The substring
//! `s[i .. i+L)` with `3 <= L <= max_ngram_len` and pair positions `i ..= j`
//! (`j = i + L - 2`) is a **gram** iff every interior pair weight is strictly
//! below both edge weights: `w_k < min(w_i, w_j)` for all `i < k < j`.
//!
//! - Every trigram is a gram (no interior pair).
//! - Intervals longer than `max_ngram_len` are **not** grams and are never
//!   truncated (a truncated prefix would be chosen by bytes outside itself).
//! - Membership depends only on the substring's own bytes and the fixed
//!   parameters: that is the locality property G1 rests on. It holds for any
//!   weight values, trained or not.
//!
//! [`GramScheme::covering`] keeps the **maximal** grams of the query string
//! (those not strictly inside another gram of it), which is a subset of
//! [`GramScheme::build_all`] by construction.
//!
//! # Keys
//!
//! Trigrams keep an exact key in the namespace marked by the top bit;
//! longer grams are hashed (FNV-1a 64 then the MurmurHash3 64-bit finaliser)
//! into the other half. Collisions only merge posting lists (false
//! positives), never lose a document.

use std::fmt;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};

use crate::fold::{FOLD_MODE_ASCII_LOWER, GRAM_LEN, gram_key};
use crate::scheme::{GramScheme, SCHEME_SPARSE};

/// Number of byte pairs (`256 * 256`).
pub const N_PAIRS: usize = 1 << 16;
/// Weight-table file magic.
pub const TABLE_MAGIC: [u8; 8] = *b"TGSPWT01";
/// Bytes of a serialized table before the provenance blob (the hashed part).
pub const TABLE_FIXED_LEN: usize = 8 + 4 * 4 + 2 * N_PAIRS;
/// Default `max_ngram_length` when none is given.
pub const DEFAULT_MAX_NGRAM_LEN: usize = 16;
/// Largest `max_ngram_length` accepted.
pub const MAX_MAX_NGRAM_LEN: usize = 256;
/// Top bit: set on (exact) trigram keys, clear on hashed long-gram keys.
pub const TRIGRAM_KEY_BIT: u64 = 1 << 63;

/// The trained default table shipped with the crate (trained on the
/// disjoint `train` tier with T0 blobs excluded; provenance is embedded).
pub static DEFAULT_TABLE_BYTES: &[u8] = include_bytes!("../data/sparse-weights-train-v1.tgw");

/// How long grams are keyed. Part of the hashed table header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum KeyFn {
    /// FNV-1a 64 + fmix64 of the folded bytes and the length (design 4.1).
    Fnv1aFmix64 = 1,
    /// **Test only**: every long gram maps to one of 16 keys, to exercise
    /// hash collisions end to end. Sound, uselessly imprecise.
    Collapse16 = 0xC011_0016,
}

impl KeyFn {
    fn from_u32(v: u32) -> Result<KeyFn> {
        Ok(match v {
            1 => KeyFn::Fnv1aFmix64,
            0xC011_0016 => KeyFn::Collapse16,
            _ => bail!("unknown sparse key function {v}"),
        })
    }
}

/// FNV-1a 64 with the standard offset basis and prime.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The MurmurHash3 64-bit finaliser.
pub const fn fmix64(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    k ^= k >> 33;
    k
}

/// Key of one folded gram (3 or more bytes) under `key_fn`.
pub fn gram_key64(key_fn: KeyFn, g: &[u8]) -> u64 {
    debug_assert!(g.len() >= GRAM_LEN);
    if g.len() == GRAM_LEN {
        return TRIGRAM_KEY_BIT | u64::from(gram_key(g[0], g[1], g[2]));
    }
    let h = fmix64(fnv1a64(g) ^ ((g.len() as u64) << 56));
    match key_fn {
        KeyFn::Fnv1aFmix64 => h & !TRIGRAM_KEY_BIT,
        KeyFn::Collapse16 => h & 0xF,
    }
}

/// A pair-weight table: 65,536 `u16` weights indexed by `a * 256 + b`.
///
/// Trained tables are rank permutations (all weights distinct, see
/// [`WeightTable::from_ranks`]). The gram rule only compares weights, and
/// G1 holds for any values, so arbitrary tables (all-equal, adversarial) are
/// accepted too: [`WeightTable::from_weights`].
#[derive(Clone, PartialEq, Eq)]
pub struct WeightTable {
    weights: Box<[u16]>,
    provenance: String,
}

impl fmt::Debug for WeightTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeightTable")
            .field("permutation", &self.is_permutation())
            .field("provenance", &self.provenance)
            .finish_non_exhaustive()
    }
}

impl WeightTable {
    /// A table of arbitrary weights (`weights.len() == 65536`).
    pub fn from_weights(weights: Vec<u16>, provenance: impl Into<String>) -> Result<Self> {
        ensure!(
            weights.len() == N_PAIRS,
            "weight table needs {N_PAIRS} weights, got {}",
            weights.len()
        );
        Ok(WeightTable {
            weights: weights.into_boxed_slice(),
            provenance: provenance.into(),
        })
    }

    /// A rank table: must be a permutation of `0..65536`.
    pub fn from_ranks(ranks: Vec<u16>, provenance: impl Into<String>) -> Result<Self> {
        let t = Self::from_weights(ranks, provenance)?;
        ensure!(t.is_permutation(), "rank table is not a permutation");
        Ok(t)
    }

    /// The untrained control table: weight = top 16 bits of `fmix64(pair)`
    /// (a CRC-style hash order, ties possible).
    pub fn hashed() -> Self {
        let w = (0..N_PAIRS as u64)
            .map(|p| (fmix64(p) >> 48) as u16)
            .collect();
        WeightTable {
            weights: w,
            provenance: r#"{"kind":"hashed-control"}"#.into(),
        }
    }

    /// The trained default table shipped with the crate.
    pub fn default_trained() -> Result<Self> {
        Ok(decode_table(DEFAULT_TABLE_BYTES)
            .context("decoding the built-in weight table")?
            .table)
    }

    /// True if every weight is distinct.
    pub fn is_permutation(&self) -> bool {
        let mut seen = vec![false; N_PAIRS];
        self.weights.iter().all(|&w| {
            let s = &mut seen[w as usize];
            !std::mem::replace(s, true)
        })
    }

    /// Weight of the pair `(a, b)`.
    #[inline]
    pub fn weight(&self, a: u8, b: u8) -> u16 {
        self.weights[(usize::from(a) << 8) | usize::from(b)]
    }

    /// All weights.
    pub fn weights(&self) -> &[u16] {
        &self.weights
    }

    /// Informative provenance JSON (not hashed).
    pub fn provenance(&self) -> &str {
        &self.provenance
    }
}

/// A decoded table file (design 5.1).
#[derive(Debug, Clone)]
pub struct DecodedTable {
    /// The weights and provenance.
    pub table: WeightTable,
    /// `max_len` recorded in the file.
    pub max_len: usize,
    /// Key function recorded in the file.
    pub key_fn: KeyFn,
    /// `weight_table_hash` of the file.
    pub hash: u64,
}

/// Serialize a table with its scheme parameters (design 5.1).
pub fn encode_table(table: &WeightTable, max_len: usize, key_fn: KeyFn) -> Vec<u8> {
    let mut b = Vec::with_capacity(TABLE_FIXED_LEN + 4 + table.provenance.len());
    b.extend_from_slice(&TABLE_MAGIC);
    b.extend_from_slice(&FOLD_MODE_ASCII_LOWER.to_le_bytes());
    b.extend_from_slice(&(GRAM_LEN as u32).to_le_bytes());
    b.extend_from_slice(&(max_len as u32).to_le_bytes());
    b.extend_from_slice(&(key_fn as u32).to_le_bytes());
    for w in table.weights.iter() {
        b.extend_from_slice(&w.to_le_bytes());
    }
    b.extend_from_slice(&(table.provenance.len() as u32).to_le_bytes());
    b.extend_from_slice(table.provenance.as_bytes());
    b
}

/// `weight_table_hash`: the first 8 bytes (LE) of BLAKE3 over everything but
/// the provenance blob.
pub fn table_hash_of(encoded: &[u8]) -> u64 {
    let h = blake3::hash(&encoded[..TABLE_FIXED_LEN.min(encoded.len())]);
    let mut a = [0u8; 8];
    a.copy_from_slice(&h.as_bytes()[..8]);
    u64::from_le_bytes(a)
}

fn rd_u32(b: &[u8], at: usize) -> Result<u32> {
    crate::format::read_u32(b, at)
}

/// Parse and validate a table file.
pub fn decode_table(b: &[u8]) -> Result<DecodedTable> {
    ensure!(b.len() >= TABLE_FIXED_LEN + 4, "weight table too short");
    ensure!(
        b[..8] == TABLE_MAGIC,
        "not a sparse weight table (bad magic)"
    );
    let fold = rd_u32(b, 8)?;
    ensure!(
        fold == FOLD_MODE_ASCII_LOWER,
        "weight table fold mode {fold} unsupported"
    );
    let min_len = rd_u32(b, 12)?;
    ensure!(
        min_len as usize == GRAM_LEN,
        "weight table min_len {min_len} unsupported"
    );
    let max_len = rd_u32(b, 16)? as usize;
    ensure!(
        (GRAM_LEN..=MAX_MAX_NGRAM_LEN).contains(&max_len),
        "weight table max_len {max_len} out of range"
    );
    let key_fn = KeyFn::from_u32(rd_u32(b, 20)?)?;
    let weights: Vec<u16> = b[24..TABLE_FIXED_LEN]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let plen = rd_u32(b, TABLE_FIXED_LEN)? as usize;
    let prov = b
        .get(TABLE_FIXED_LEN + 4..TABLE_FIXED_LEN + 4 + plen)
        .context("truncated weight table provenance")?;
    ensure!(
        b.len() == TABLE_FIXED_LEN + 4 + plen,
        "trailing bytes after weight table"
    );
    let provenance = String::from_utf8(prov.to_vec()).context("provenance is not UTF-8")?;
    Ok(DecodedTable {
        table: WeightTable::from_weights(weights, provenance)?,
        max_len,
        key_fn,
        hash: table_hash_of(b),
    })
}

/// The sparse n-gram scheme: a weight table plus `max_ngram_len`.
#[derive(Clone)]
pub struct SparseScheme {
    table: Arc<WeightTable>,
    max_len: usize,
    key_fn: KeyFn,
    encoded: Arc<[u8]>,
    hash: u64,
}

impl fmt::Debug for SparseScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SparseScheme")
            .field("max_len", &self.max_len)
            .field("key_fn", &self.key_fn)
            .field("hash", &format_args!("{:016x}", self.hash))
            .finish_non_exhaustive()
    }
}

impl PartialEq for SparseScheme {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash
    }
}

impl SparseScheme {
    /// A scheme over `table` with grams of 3 to `max_len` bytes.
    pub fn new(table: WeightTable, max_len: usize) -> Result<Self> {
        Self::with_key_fn(table, max_len, KeyFn::Fnv1aFmix64)
    }

    /// As [`SparseScheme::new`] with an explicit key function.
    pub fn with_key_fn(table: WeightTable, max_len: usize, key_fn: KeyFn) -> Result<Self> {
        ensure!(
            (GRAM_LEN..=MAX_MAX_NGRAM_LEN).contains(&max_len),
            "max_ngram_len must be in {GRAM_LEN}..={MAX_MAX_NGRAM_LEN}, got {max_len}"
        );
        let encoded: Arc<[u8]> = encode_table(&table, max_len, key_fn).into();
        let hash = table_hash_of(&encoded);
        Ok(SparseScheme {
            table: Arc::new(table),
            max_len,
            key_fn,
            encoded,
            hash,
        })
    }

    /// The built-in trained table with `max_len`.
    pub fn default_trained(max_len: usize) -> Result<Self> {
        Self::new(WeightTable::default_trained()?, max_len)
    }

    /// Rebuild from a table file; `max_len`, when given, overrides the
    /// file's (which changes the hash).
    pub fn from_table_file(bytes: &[u8], max_len: Option<usize>) -> Result<Self> {
        let d = decode_table(bytes)?;
        Self::with_key_fn(d.table, max_len.unwrap_or(d.max_len), d.key_fn)
    }

    /// Rebuild from the exact table bytes embedded in a segment, checking the
    /// header's `weight_table_hash` and `max_ngram_len`.
    pub fn from_segment(bytes: &[u8], want_hash: u64, want_max_len: usize) -> Result<Self> {
        let d = decode_table(bytes)?;
        ensure!(
            d.hash == want_hash,
            "segment weight table hash {:016x} != header {want_hash:016x} (index is corrupt)",
            d.hash
        );
        ensure!(
            d.max_len == want_max_len,
            "segment weight table max_len {} != header {want_max_len}",
            d.max_len
        );
        let s = Self::with_key_fn(d.table, d.max_len, d.key_fn)?;
        ensure!(
            s.hash == want_hash,
            "weight table does not re-encode stably"
        );
        Ok(s)
    }

    /// The weight table.
    pub fn table(&self) -> &WeightTable {
        &self.table
    }

    /// The key function.
    pub fn key_fn(&self) -> KeyFn {
        self.key_fn
    }

    /// The serialized table (design 5.1), as embedded in segments.
    pub fn encoded_table(&self) -> &[u8] {
        &self.encoded
    }

    /// Key of a folded gram.
    pub fn key_of(&self, g: &[u8]) -> u64 {
        gram_key64(self.key_fn, g)
    }

    fn pair_weights(&self, s: &[u8], w: &mut Vec<u16>) {
        w.clear();
        w.extend(s.windows(2).map(|p| self.table.weight(p[0], p[1])));
    }

    /// Every gram of the folded `s` as `(start, len)`, in order of start then
    /// length (the reference double loop, design 2.3).
    pub fn spans(&self, s: &[u8], out: &mut Vec<(usize, usize)>) {
        let mut w = Vec::new();
        self.spans_with(s, &mut w, |i, len| out.push((i, len)));
    }

    fn spans_with(&self, s: &[u8], w: &mut Vec<u16>, mut emit: impl FnMut(usize, usize)) {
        let n = s.len();
        if n < GRAM_LEN {
            return;
        }
        self.pair_weights(s, w);
        let last_pair = n - 2;
        for i in 0..n - 2 {
            let wi = w[i];
            // Largest interior weight so far; `None` = no interior yet.
            let mut m: Option<u16> = None;
            let j_max = last_pair.min(i + self.max_len - 2);
            for (j, &wj) in w.iter().enumerate().take(j_max + 1).skip(i + 1) {
                if m.is_none_or(|m| m < wi.min(wj)) {
                    emit(i, j + 2 - i);
                }
                let mm = m.map_or(wj, |m| m.max(wj));
                if mm >= wi {
                    break; // every later interval has an interior >= w_i
                }
                m = Some(mm);
            }
        }
    }

    /// The maximal spans of `s`: spans not strictly inside another span.
    pub fn covering_spans(&self, s: &[u8], out: &mut Vec<(usize, usize)>) {
        let mut all = Vec::new();
        self.spans(s, &mut all);
        // Sort by start ascending, end descending: a span is inside an
        // earlier one iff some earlier span ends at or after its end.
        all.sort_unstable_by(|a, b| a.0.cmp(&b.0).then((b.0 + b.1).cmp(&(a.0 + a.1))));
        let mut max_end = 0usize;
        for (i, len) in all {
            let end = i + len;
            if end > max_end {
                out.push((i, len));
                max_end = end;
            }
        }
    }
}

impl GramScheme for SparseScheme {
    type Key = u64;

    fn scheme_id(&self) -> u32 {
        SCHEME_SPARSE
    }

    fn table_hash(&self) -> u64 {
        self.hash
    }

    fn min_gram_len(&self) -> usize {
        GRAM_LEN
    }

    fn max_gram_len(&self) -> usize {
        self.max_len
    }

    fn build_all(&self, s: &[u8], out: &mut Vec<u64>) {
        let mut w = Vec::new();
        self.spans_with(s, &mut w, |i, len| out.push(self.key_of(&s[i..i + len])));
    }

    fn covering(&self, s: &[u8], out: &mut Vec<u64>) {
        let mut spans = Vec::new();
        self.covering_spans(s, &mut spans);
        out.extend(
            spans
                .into_iter()
                .map(|(i, len)| self.key_of(&s[i..i + len])),
        );
    }

    fn display_key(&self, key: u64) -> String {
        if key & TRIGRAM_KEY_BIT != 0 {
            crate::fold::gram_display(key as u32 & 0x00FF_FFFF)
        } else {
            format!("#{key:016x}")
        }
    }

    fn table_bytes(&self) -> Option<&[u8]> {
        Some(&self.encoded)
    }

    /// One pass over the folded document with a reused weight buffer.
    fn doc_keys(&self, raw: &[u8]) -> Vec<u64> {
        let folded = crate::fold::fold(raw);
        let mut out = Vec::with_capacity(folded.len() * 2);
        let mut w = Vec::new();
        for line in folded.split(|&b| b == b'\n') {
            self.spans_with(line, &mut w, |i, len| {
                out.push(self.key_of(&line[i..i + len]));
            });
        }
        out.sort_unstable();
        out.dedup();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    fn tables() -> Vec<(&'static str, WeightTable)> {
        let mut rng = ChaCha8Rng::seed_from_u64(7);
        vec![
            ("trained", WeightTable::default_trained().unwrap()),
            ("hashed", WeightTable::hashed()),
            (
                "equal",
                WeightTable::from_weights(vec![5; N_PAIRS], "").unwrap(),
            ),
            (
                "ascending",
                WeightTable::from_weights((0..N_PAIRS).map(|p| p as u16).collect(), "").unwrap(),
            ),
            (
                "descending",
                WeightTable::from_weights((0..N_PAIRS).map(|p| !(p as u16)).collect(), "").unwrap(),
            ),
            (
                "random-small",
                WeightTable::from_weights(
                    (0..N_PAIRS).map(|_| rng.random_range(0..4u16)).collect(),
                    "",
                )
                .unwrap(),
            ),
        ]
    }

    const MAX_LENS: [usize; 6] = [3, 4, 8, 16, 32, 100];

    /// O(n^3) check of the rule, straight from the definition.
    fn brute(sc: &SparseScheme, s: &[u8]) -> BTreeSet<(usize, usize)> {
        let w: Vec<u16> = s
            .windows(2)
            .map(|p| sc.table().weight(p[0], p[1]))
            .collect();
        let mut out = BTreeSet::new();
        for i in 0..s.len() {
            for len in GRAM_LEN..=sc.max_gram_len() {
                if i + len > s.len() {
                    break;
                }
                let j = i + len - 2;
                let edge = w[i].min(w[j]);
                if (i + 1..j).all(|k| w[k] < edge) {
                    out.insert((i, len));
                }
            }
        }
        out
    }

    fn random_text(rng: &mut ChaCha8Rng, n: usize) -> Vec<u8> {
        const ALPHA: &[u8] = b"aaabbeeeiinnorsstt_ (){}=.;:0\t\xff";
        (0..n)
            .map(|_| ALPHA[rng.random_range(0..ALPHA.len())])
            .collect()
    }

    fn byte_grams(sc: &SparseScheme, s: &[u8]) -> BTreeSet<Vec<u8>> {
        let mut sp = Vec::new();
        sc.spans(s, &mut sp);
        sp.into_iter().map(|(i, l)| s[i..i + l].to_vec()).collect()
    }

    #[test]
    fn hash_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
        assert_eq!(fmix64(0), 0);
        assert_eq!(
            gram_key64(KeyFn::Fnv1aFmix64, b"abc"),
            TRIGRAM_KEY_BIT | 0x0061_6263
        );
        let k = gram_key64(KeyFn::Fnv1aFmix64, b"abcd");
        assert_eq!(k & TRIGRAM_KEY_BIT, 0);
        assert!(gram_key64(KeyFn::Collapse16, b"abcdef") < 16);
    }

    #[test]
    fn reference_loop_equals_brute_force() {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        for (name, t) in tables() {
            for ml in MAX_LENS {
                let sc = SparseScheme::new(t.clone(), ml).unwrap();
                for _ in 0..60 {
                    let n = rng.random_range(0..40);
                    let s = random_text(&mut rng, n);
                    let mut sp = Vec::new();
                    sc.spans(&s, &mut sp);
                    let got: BTreeSet<_> = sp.iter().copied().collect();
                    assert_eq!(got.len(), sp.len(), "duplicate spans");
                    assert_eq!(got, brute(&sc, &s), "{name} max_len={ml} {s:?}");
                    // Size bound (design 2.3): at most 2 * (n - 1) grams.
                    assert!(sp.len() <= 2 * s.len().saturating_sub(1));
                    // Every trigram is a gram.
                    for i in 0..s.len().saturating_sub(2) {
                        assert!(got.contains(&(i, 3)));
                    }
                }
            }
        }
    }

    #[test]
    fn locality_as_byte_strings_and_covering_subset() {
        let mut rng = ChaCha8Rng::seed_from_u64(2);
        for (name, t) in tables() {
            for ml in MAX_LENS {
                let sc = SparseScheme::new(t.clone(), ml).unwrap();
                for _ in 0..40 {
                    let n = rng.random_range(0..60);
                    let u = random_text(&mut rng, n);
                    let all_u = byte_grams(&sc, &u);
                    let mut keys_u = Vec::new();
                    sc.build_all(&u, &mut keys_u);
                    let keys_u: BTreeSet<u64> = keys_u.into_iter().collect();
                    for _ in 0..10 {
                        let a = rng.random_range(0..=u.len());
                        let b = rng.random_range(a..=u.len());
                        let t = &u[a..b];
                        let all_t = byte_grams(&sc, t);
                        assert!(all_t.is_subset(&all_u), "{name} ml={ml} locality");
                        let mut cov = Vec::new();
                        sc.covering_spans(t, &mut cov);
                        let cov_b: BTreeSet<Vec<u8>> =
                            cov.iter().map(|&(i, l)| t[i..i + l].to_vec()).collect();
                        assert!(cov_b.is_subset(&all_t));
                        assert_eq!(cov.is_empty(), t.len() < 3);
                        // Covering spans cover every byte of t (len >= 3).
                        if t.len() >= 3 {
                            let mut covered = vec![false; t.len()];
                            for &(i, l) in &cov {
                                covered[i..i + l].iter_mut().for_each(|c| *c = true);
                            }
                            assert!(covered.iter().all(|&c| c));
                        }
                        let mut ck = Vec::new();
                        sc.covering(t, &mut ck);
                        assert!(ck.iter().all(|k| keys_u.contains(k)));
                    }
                }
            }
        }
    }

    #[test]
    fn trigram_only_when_max_len_is_three() {
        let sc = SparseScheme::new(WeightTable::hashed(), 3).unwrap();
        let mut sp = Vec::new();
        sc.spans(b"fooClient.Do", &mut sp);
        assert!(sp.iter().all(|&(_, l)| l == 3));
        assert_eq!(sp.len(), 10);
    }

    #[test]
    fn repeated_pairs_never_form_long_grams() {
        // All pairs of "aaaaaa" share one weight; the strict rule rejects
        // every interval with an interior.
        let sc = SparseScheme::default_trained(32).unwrap();
        let mut sp = Vec::new();
        sc.spans(b"aaaaaaaa", &mut sp);
        assert!(sp.iter().all(|&(_, l)| l == 3));
    }

    #[test]
    fn table_roundtrip_and_hash() {
        let t = WeightTable::default_trained().unwrap();
        assert!(t.is_permutation());
        let sc = SparseScheme::new(t.clone(), 16).unwrap();
        let d = decode_table(sc.encoded_table()).unwrap();
        assert_eq!(d.table, t);
        assert_eq!(d.max_len, 16);
        assert_eq!(d.hash, sc.table_hash());
        // max_len is hashed; provenance is not.
        let sc8 = SparseScheme::new(t.clone(), 8).unwrap();
        assert_ne!(sc8.table_hash(), sc.table_hash());
        let mut t2 = t.clone();
        t2.provenance = "other".into();
        assert_eq!(
            SparseScheme::new(t2, 16).unwrap().table_hash(),
            sc.table_hash()
        );
        // Segment check.
        SparseScheme::from_segment(sc.encoded_table(), sc.table_hash(), 16).unwrap();
        assert!(SparseScheme::from_segment(sc.encoded_table(), 1, 16).is_err());
        assert!(SparseScheme::from_segment(sc.encoded_table(), sc.table_hash(), 8).is_err());
        let mut bad = sc.encoded_table().to_vec();
        bad[100] ^= 1;
        assert!(SparseScheme::from_segment(&bad, sc.table_hash(), 16).is_err());
        assert!(WeightTable::from_ranks(vec![0; N_PAIRS], "").is_err());
        assert!(SparseScheme::new(t, 2).is_err());
    }
}

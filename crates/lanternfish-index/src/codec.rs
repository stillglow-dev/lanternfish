//! Doc-only postings lists (strategy P1 S1).
//!
//! A postings list is a strictly ascending list of local doc ids (`u32`). It
//! is stored in whichever of two encodings is smaller:
//!
//! - **Blocks**: delta-bitpacked in blocks of [`BLOCK_LEN`] docs, with one
//!   skip entry per block so that intersection can jump over whole blocks.
//! - **Roaring**: a serialized [`RoaringBitmap`], which wins for dense lists.
//! - **Inline**: a single doc (df = 1) is stored in the gram table entry
//!   itself (its `offset` field), with no postings bytes. About 60% of grams
//!   on a source corpus have df = 1, and either list form costs 18+ bytes.
//!
//! Blocks layout (little-endian):
//!
//! ```text
//! n_docs: u32, n_blocks: u32,
//! n_blocks x { first: u32, last: u32, payload_off: u32, width: u8, count: u8, pad: [u8; 2] }
//! payload: per block, (count - 1) deltas `doc[i] - doc[i-1]` bitpacked LSB-first at `width` bits
//! ```
//!
//! Bitpacking is hand-rolled because no bitpacking crate is a workspace dependency.
// TODO: compare against the `bitpacking` crate (SIMD) once it is a workspace dependency.

use anyhow::{Context, Result, bail, ensure};
use roaring::RoaringBitmap;

// TODO: a Blocks list costs 24 bytes before any payload, so Roaring wins for
// most small lists; a header-free short-list form (df < ~16) should beat both.

/// Docs per block.
pub const BLOCK_LEN: usize = 128;

const LIST_HEADER: usize = 8;
const SKIP_ENTRY: usize = 16;

/// How a list is encoded on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Encoding {
    /// Delta-bitpacked blocks with skip entries.
    Blocks = 0,
    /// Serialized Roaring bitmap.
    Roaring = 1,
    /// One doc, stored in the gram table entry.
    Inline = 2,
}

impl Encoding {
    /// Parse the on-disk tag.
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Encoding::Blocks),
            1 => Ok(Encoding::Roaring),
            2 => Ok(Encoding::Inline),
            _ => bail!("unknown postings encoding {v}"),
        }
    }
}

fn bits_needed(v: u32) -> u8 {
    (32 - v.leading_zeros()) as u8
}

fn pack(values: &[u32], width: u8, out: &mut Vec<u8>) {
    if width == 0 {
        return;
    }
    let mut acc: u64 = 0;
    let mut nbits: u32 = 0;
    for &v in values {
        acc |= u64::from(v) << nbits;
        nbits += u32::from(width);
        while nbits >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            nbits -= 8;
        }
    }
    if nbits > 0 {
        out.push(acc as u8);
    }
}

fn packed_len(n: usize, width: u8) -> usize {
    (n * usize::from(width)).div_ceil(8)
}

fn unpack(data: &[u8], n: usize, width: u8, out: &mut Vec<u32>) -> Result<()> {
    if width == 0 {
        out.extend(std::iter::repeat_n(0, n));
        return Ok(());
    }
    ensure!(width <= 32, "bad block width {width}");
    ensure!(
        data.len() >= packed_len(n, width),
        "truncated block payload"
    );
    let mask: u64 = (1u64 << width) - 1;
    let mut acc: u64 = 0;
    let mut nbits: u32 = 0;
    let mut bytes = data.iter();
    for _ in 0..n {
        while nbits < u32::from(width) {
            let b = bytes.next().context("truncated block payload")?;
            acc |= u64::from(*b) << nbits;
            nbits += 8;
        }
        out.push((acc & mask) as u32);
        acc >>= width;
        nbits -= u32::from(width);
    }
    Ok(())
}

/// Encode `docs` (strictly ascending) in Blocks form.
pub fn encode_blocks(docs: &[u32], out: &mut Vec<u8>) {
    let n_blocks = docs.len().div_ceil(BLOCK_LEN);
    out.extend_from_slice(&(docs.len() as u32).to_le_bytes());
    out.extend_from_slice(&(n_blocks as u32).to_le_bytes());
    let entries_at = out.len();
    out.resize(entries_at + n_blocks * SKIP_ENTRY, 0);
    let payload_at = out.len();
    let mut deltas = Vec::with_capacity(BLOCK_LEN);
    for (i, block) in docs.chunks(BLOCK_LEN).enumerate() {
        deltas.clear();
        deltas.extend(block.windows(2).map(|w| w[1] - w[0]));
        let width = deltas.iter().copied().map(bits_needed).max().unwrap_or(0);
        let off = (out.len() - payload_at) as u32;
        pack(&deltas, width, out);
        let e = entries_at + i * SKIP_ENTRY;
        out[e..e + 4].copy_from_slice(&block[0].to_le_bytes());
        out[e + 4..e + 8].copy_from_slice(&block[block.len() - 1].to_le_bytes());
        out[e + 8..e + 12].copy_from_slice(&off.to_le_bytes());
        out[e + 12] = width;
        // A block holds 1..=128 docs; store count - 1 so it fits a u8.
        out[e + 13] = (block.len() - 1) as u8;
    }
}

/// Encode `docs` (strictly ascending, at least two docs) in whichever list
/// form is smaller. Single-doc lists use [`Encoding::Inline`] instead, which
/// the caller stores in the gram table.
pub fn encode(docs: &[u32], out: &mut Vec<u8>) -> Result<Encoding> {
    debug_assert!(docs.windows(2).all(|w| w[0] < w[1]), "docs not ascending");
    let mut blocks = Vec::new();
    encode_blocks(docs, &mut blocks);
    let bitmap: RoaringBitmap = docs.iter().copied().collect();
    if bitmap.serialized_size() < blocks.len() {
        bitmap
            .serialize_into(&mut *out)
            .context("serializing roaring postings")?;
        Ok(Encoding::Roaring)
    } else {
        out.extend_from_slice(&blocks);
        Ok(Encoding::Blocks)
    }
}

fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    let s = b.get(at..at + 4).context("truncated postings")?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[derive(Debug, Clone, Copy)]
struct SkipEntry {
    first: u32,
    last: u32,
    off: u32,
    width: u8,
    count: usize,
}

/// A borrowed Blocks-encoded list.
#[derive(Debug, Clone, Copy)]
pub struct BlockList<'a> {
    n_docs: u32,
    n_blocks: usize,
    entries: &'a [u8],
    payload: &'a [u8],
}

impl<'a> BlockList<'a> {
    /// Parse a Blocks list from its bytes.
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let n_docs = u32_at(bytes, 0)?;
        let n_blocks = u32_at(bytes, 4)? as usize;
        ensure!(
            n_blocks == (n_docs as usize).div_ceil(BLOCK_LEN),
            "postings block count mismatch"
        );
        let end = LIST_HEADER + n_blocks * SKIP_ENTRY;
        ensure!(bytes.len() >= end, "truncated postings skip table");
        Ok(BlockList {
            n_docs,
            n_blocks,
            entries: &bytes[LIST_HEADER..end],
            payload: &bytes[end..],
        })
    }

    /// Number of docs.
    pub fn len(&self) -> usize {
        self.n_docs as usize
    }

    /// True if there are no docs.
    pub fn is_empty(&self) -> bool {
        self.n_docs == 0
    }

    fn entry(&self, i: usize) -> Result<SkipEntry> {
        let e = &self.entries[i * SKIP_ENTRY..(i + 1) * SKIP_ENTRY];
        Ok(SkipEntry {
            first: u32_at(e, 0)?,
            last: u32_at(e, 4)?,
            off: u32_at(e, 8)?,
            width: e[12],
            count: usize::from(e[13]) + 1,
        })
    }

    fn decode_block(&self, i: usize, out: &mut Vec<u32>) -> Result<()> {
        let e = self.entry(i)?;
        let start = e.off as usize;
        let data = self.payload.get(start..).context("bad block offset")?;
        let base = out.len();
        out.push(e.first);
        unpack(data, e.count - 1, e.width, out)?;
        let mut prev = e.first;
        for v in &mut out[base + 1..] {
            prev = prev.checked_add(*v).context("postings overflow")?;
            *v = prev;
        }
        ensure!(
            prev == e.last,
            "postings block {i} does not end at its skip entry"
        );
        Ok(())
    }

    /// Decode every doc id.
    pub fn to_vec(&self) -> Result<Vec<u32>> {
        let mut out = Vec::with_capacity(self.len());
        for i in 0..self.n_blocks {
            self.decode_block(i, &mut out)?;
        }
        Ok(out)
    }

    /// Keep only the elements of `cands` (ascending) that are in this list,
    /// skipping blocks whose range cannot contain the next candidate.
    pub fn retain_in(&self, cands: &mut Vec<u32>) -> Result<()> {
        let mut block = 0usize;
        let mut decoded: Vec<u32> = Vec::with_capacity(BLOCK_LEN);
        let mut decoded_block = usize::MAX;
        let mut keep = 0usize;
        for i in 0..cands.len() {
            let c = cands[i];
            // Advance to the first block whose last doc is >= c.
            while block < self.n_blocks && self.entry(block)?.last < c {
                block += 1;
            }
            if block == self.n_blocks {
                break;
            }
            if self.entry(block)?.first > c {
                continue;
            }
            if decoded_block != block {
                decoded.clear();
                self.decode_block(block, &mut decoded)?;
                decoded_block = block;
            }
            if decoded.binary_search(&c).is_ok() {
                cands[keep] = c;
                keep += 1;
            }
        }
        cands.truncate(keep);
        Ok(())
    }
}

/// A decoded-on-demand postings list.
#[derive(Debug)]
pub enum Postings<'a> {
    /// Blocks encoding, borrowed from the mmap.
    Blocks(BlockList<'a>),
    /// Roaring encoding, deserialized.
    Roaring(RoaringBitmap),
    /// A single doc.
    Single(u32),
}

impl<'a> Postings<'a> {
    /// Parse a list of the given encoding. Inline lists are not parsed from
    /// bytes; build them with [`Postings::Single`].
    pub fn parse(enc: Encoding, bytes: &'a [u8]) -> Result<Self> {
        Ok(match enc {
            Encoding::Inline => bail!("inline postings have no bytes to parse"),
            Encoding::Blocks => Postings::Blocks(BlockList::parse(bytes)?),
            Encoding::Roaring => Postings::Roaring(
                RoaringBitmap::deserialize_from(bytes).context("corrupt roaring postings")?,
            ),
        })
    }

    /// Number of docs.
    pub fn len(&self) -> usize {
        match self {
            Postings::Blocks(b) => b.len(),
            Postings::Roaring(r) => r.len() as usize,
            Postings::Single(_) => 1,
        }
    }

    /// True if empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// All doc ids, ascending.
    pub fn to_vec(&self) -> Result<Vec<u32>> {
        match self {
            Postings::Blocks(b) => b.to_vec(),
            Postings::Roaring(r) => Ok(r.iter().collect()),
            Postings::Single(d) => Ok(vec![*d]),
        }
    }

    /// Intersect `cands` (ascending) with this list in place.
    pub fn retain_in(&self, cands: &mut Vec<u32>) -> Result<()> {
        match self {
            Postings::Blocks(b) => b.retain_in(cands),
            Postings::Roaring(r) => {
                cands.retain(|&d| r.contains(d));
                Ok(())
            }
            Postings::Single(d) => {
                cands.retain(|c| c == d);
                Ok(())
            }
        }
    }
}

/// Intersect two ascending lists.
pub fn intersect_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

/// Union two ascending lists.
pub fn union_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::with_capacity(a.len() + b.len());
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    fn roundtrip(docs: &[u32]) {
        let mut buf = Vec::new();
        encode_blocks(docs, &mut buf);
        let bl = BlockList::parse(&buf).unwrap();
        assert_eq!(bl.to_vec().unwrap(), docs, "blocks roundtrip");
        let mut buf2 = Vec::new();
        let enc = encode(docs, &mut buf2).unwrap();
        let p = Postings::parse(enc, &buf2).unwrap();
        assert_eq!(p.len(), docs.len());
        assert_eq!(
            p.to_vec().unwrap(),
            docs,
            "chosen encoding {enc:?} roundtrip"
        );
    }

    #[test]
    fn edge_sizes_and_values() {
        roundtrip(&[0]);
        roundtrip(&[u32::MAX]);
        roundtrip(&[0, u32::MAX]);
        roundtrip(&[u32::MAX - 2, u32::MAX - 1, u32::MAX]);
        for n in [1usize, 2, 127, 128, 129, 255, 256, 257, 1000] {
            // Consecutive docs (zero-width blocks after delta: width 1).
            let v: Vec<u32> = (0..n as u32).collect();
            roundtrip(&v);
            // Wide gaps.
            let v: Vec<u32> = (0..n as u32).map(|i| i * 1_000_003).collect();
            roundtrip(&v);
        }
    }

    #[test]
    fn dense_lists_choose_roaring() {
        let v: Vec<u32> = (0..100_000).collect();
        let mut buf = Vec::new();
        assert_eq!(encode(&v, &mut buf).unwrap(), Encoding::Roaring);
        let sparse: Vec<u32> = (0..200).map(|i| i * 77_777).collect();
        let mut buf = Vec::new();
        assert_eq!(encode(&sparse, &mut buf).unwrap(), Encoding::Blocks);
    }

    #[test]
    fn random_roundtrip_and_retain() {
        let mut rng = ChaCha8Rng::seed_from_u64(0x7419);
        for round in 0..300 {
            let n = rng.random_range(1..2000usize);
            let max = if round % 3 == 0 { 5_000 } else { u32::MAX };
            let mut v: Vec<u32> = (0..n).map(|_| rng.random_range(0..=max)).collect();
            v.sort_unstable();
            v.dedup();
            roundtrip(&v);

            let mut cands: Vec<u32> = (0..rng.random_range(0..3000usize))
                .map(|_| {
                    if rng.random_bool(0.3) {
                        v[rng.random_range(0..v.len())]
                    } else {
                        rng.random_range(0..=max)
                    }
                })
                .collect();
            cands.sort_unstable();
            cands.dedup();
            let expect = intersect_sorted(&cands, &v);
            for enc in [Encoding::Blocks, Encoding::Roaring] {
                let mut buf = Vec::new();
                match enc {
                    Encoding::Blocks => encode_blocks(&v, &mut buf),
                    Encoding::Roaring | Encoding::Inline => {
                        let bm: RoaringBitmap = v.iter().copied().collect();
                        bm.serialize_into(&mut buf).unwrap();
                    }
                }
                let p = Postings::parse(enc, &buf).unwrap();
                let mut c = cands.clone();
                p.retain_in(&mut c).unwrap();
                assert_eq!(c, expect, "retain_in {enc:?}");
            }
        }
    }

    #[test]
    fn corrupt_lists_error_instead_of_panicking() {
        let v: Vec<u32> = (0..300).map(|i| i * 3).collect();
        let mut buf = Vec::new();
        encode_blocks(&v, &mut buf);
        assert!(BlockList::parse(&buf[..10]).is_err());
        let mut bad = buf.clone();
        bad[LIST_HEADER + 4] ^= 0x55; // corrupt block 0's `last`
        let bl = BlockList::parse(&bad).unwrap();
        assert!(bl.to_vec().is_err());
    }

    #[test]
    fn single_postings() {
        let p = Postings::Single(7);
        assert_eq!(p.to_vec().unwrap(), vec![7]);
        let mut c = vec![1, 7, 9];
        p.retain_in(&mut c).unwrap();
        assert_eq!(c, vec![7]);
        assert!(Postings::parse(Encoding::Inline, &[]).is_err());
    }

    #[test]
    fn set_ops() {
        assert_eq!(intersect_sorted(&[1, 3, 5, 7], &[3, 4, 5]), vec![3, 5]);
        assert_eq!(union_sorted(&[1, 3, 5], &[2, 3, 9]), vec![1, 2, 3, 5, 9]);
    }
}

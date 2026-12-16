//! Case folding and trigram extraction: the **one** fold used on both the
//! index side and the query side (strategy §4.3, decision D3).
//!
//! Folding is ASCII-only: `A-Z` map to `a-z`, every other byte (including
//! bytes `>= 0x80`) maps to itself. The index stores folded grams, so a
//! case-sensitive query folds its grams too and the exact regex verifies
//! against the raw bytes. Under `(?i-u)` an ASCII letter only ever matches
//! its two ASCII cases, so folded grams never lose a candidate (the Kelvin
//! sign / long-s trap only exists under Unicode-aware `(?i)`, which D3
//! excludes).

/// Fold mode identifier recorded in the index header: ASCII lowercase.
pub const FOLD_MODE_ASCII_LOWER: u32 = 1;

/// Gram length recorded in the index header.
pub const GRAM_LEN: usize = 3;

/// Fold one byte.
#[inline]
pub const fn fold_byte(b: u8) -> u8 {
    b.to_ascii_lowercase()
}

/// Fold a byte string.
pub fn fold(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|&b| fold_byte(b)).collect()
}

/// Pack three (already folded) bytes into a 24-bit gram key.
#[inline]
pub const fn gram_key(a: u8, b: u8, c: u8) -> u32 {
    ((a as u32) << 16) | ((b as u32) << 8) | (c as u32)
}

/// Render a gram key for diagnostics, escaping non-printables.
pub fn gram_display(g: u32) -> String {
    let bytes = [(g >> 16) as u8, (g >> 8) as u8, g as u8];
    bytes.escape_ascii().to_string()
}

/// The folded trigrams of `s`, in order, with duplicates. `s` must already be
/// folded. Grams containing `\n` are included; callers decide.
pub fn trigrams_of_folded(s: &[u8]) -> impl Iterator<Item = u32> + '_ {
    s.windows(GRAM_LEN).map(|w| gram_key(w[0], w[1], w[2]))
}

/// The distinct folded trigrams of a document, sorted ascending.
///
/// Grams that contain `\n` are dropped. This is sound because matching is
/// per line (contracts §3.2): a match never contains `\n`, so no query gram
/// that a real match requires can contain `\n` either. A planner branch whose
/// only grams contain `\n` therefore looks up an absent gram and yields no
/// candidates, which is correct because that branch cannot match a line.
pub fn doc_grams(content: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(content.len().saturating_sub(2));
    if content.len() >= GRAM_LEN {
        let mut a = fold_byte(content[0]);
        let mut b = fold_byte(content[1]);
        for &raw in &content[2..] {
            let c = fold_byte(raw);
            if a != b'\n' && b != b'\n' && c != b'\n' {
                out.push(gram_key(a, b, c));
            }
            a = b;
            b = c;
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_is_ascii_only() {
        assert_eq!(fold(b"HttpClient"), b"httpclient");
        assert_eq!(fold("\u{212A}elvin".as_bytes()), "\u{212A}elvin".as_bytes());
        for b in 0x80..=0xFFu8 {
            assert_eq!(fold_byte(b), b);
        }
        assert_eq!(fold_byte(b'Z'), b'z');
        assert_eq!(fold_byte(b'['), b'[');
    }

    #[test]
    fn doc_grams_fold_dedup_and_skip_newlines() {
        let g = doc_grams(b"ABab\nabc");
        let expect: Vec<u32> = {
            let mut v = vec![
                gram_key(b'a', b'b', b'a'),
                gram_key(b'b', b'a', b'b'),
                gram_key(b'a', b'b', b'c'),
            ];
            v.sort_unstable();
            v
        };
        assert_eq!(g, expect);
        assert!(doc_grams(b"ab").is_empty());
        assert!(doc_grams(b"").is_empty());
    }

    #[test]
    fn gram_display_escapes() {
        assert_eq!(gram_display(gram_key(b'a', b'\n', 0xff)), "a\\n\\xff");
    }
}

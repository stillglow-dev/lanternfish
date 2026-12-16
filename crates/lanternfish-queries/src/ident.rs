//! ASCII identifier helpers shared by the generators: tokenizing content,
//! splitting identifiers into words, case-style variants, zero-hit
//! perturbations and the character-shape abstraction used by C7.
//!
//! Everything here is ASCII-only on purpose. Generated patterns stay inside
//! printable ASCII so that the byte semantics of Rust `(?-u)` and the UTF-8
//! semantics of RE2 / PCRE2 cannot diverge on them (see [`crate::dialect`]).

use rand::Rng;

/// Longest identifier the tokenizer records. Longer runs are almost always
/// generated data (hashes, base64) rather than identifiers people search for.
pub const MAX_TOKEN_LEN: usize = 64;

/// Whether `b` can start an identifier.
pub fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

/// Whether `b` can continue an identifier.
pub fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// A token found by [`tokenize`]: byte range within the scanned content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// Start offset (inclusive).
    pub start: usize,
    /// End offset (exclusive).
    pub end: usize,
}

/// Find maximal identifier runs `[A-Za-z_][A-Za-z0-9_]*` that are not
/// preceded by an identifier byte, with length in `2..=MAX_TOKEN_LEN`.
pub fn tokenize(content: &[u8]) -> Vec<Span> {
    let mut out = Vec::new();
    let mut i = 0;
    let n = content.len();
    while i < n {
        let b = content[i];
        if is_ident_byte(b) {
            let start = i;
            while i < n && is_ident_byte(content[i]) {
                i += 1;
            }
            let len = i - start;
            if is_ident_start(b) && (2..=MAX_TOKEN_LEN).contains(&len) {
                out.push(Span { start, end: i });
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Qualified-name separators recognised between two tokens (`a.b`, `a::b`,
/// `a->b`), for C2-style literals such as `context.WithValue`.
pub const QUALIFIERS: [&[u8]; 3] = [b".", b"::", b"->"];

/// Pairs of adjacent tokens joined by one of [`QUALIFIERS`], as byte ranges
/// covering `a<sep>b`.
pub fn qualified_pairs(content: &[u8], tokens: &[Span]) -> Vec<Span> {
    tokens
        .windows(2)
        .filter_map(|w| {
            let gap = &content[w[0].end..w[1].start];
            QUALIFIERS.contains(&gap).then_some(Span {
                start: w[0].start,
                end: w[1].end,
            })
        })
        .collect()
}

/// Heuristic "looks like an identifier a person would type": at least two
/// letters, at most half digits, and not a long hex/base64-ish blob.
pub fn is_identifier_like(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    let letters = bytes.iter().filter(|b| b.is_ascii_alphabetic()).count();
    let digits = bytes.iter().filter(|b| b.is_ascii_digit()).count();
    if letters < 2 || digits * 2 > bytes.len() {
        return false;
    }
    let hexish = bytes.iter().all(|b| b.is_ascii_hexdigit());
    !(hexish && bytes.len() >= 12)
}

/// Split an identifier into words at `_` and camel-case boundaries:
/// `HTTPClient` → `HTTP`, `Client`; `fooClient` → `foo`, `Client`;
/// `foo_client2` → `foo`, `client2`. Digits stay attached to the preceding
/// word.
pub fn split_words(ident: &str) -> Vec<String> {
    let mut words = Vec::new();
    for part in ident.split('_').filter(|p| !p.is_empty()) {
        let b = part.as_bytes();
        let mut start = 0;
        for i in 1..b.len() {
            let (prev, cur) = (b[i - 1], b[i]);
            let next_lower = b.get(i + 1).is_some_and(u8::is_ascii_lowercase);
            let boundary = (prev.is_ascii_lowercase() || prev.is_ascii_digit())
                && cur.is_ascii_uppercase()
                || prev.is_ascii_uppercase() && cur.is_ascii_uppercase() && next_lower;
            if boundary {
                words.push(part[start..i].to_string());
                start = i;
            }
        }
        words.push(part[start..].to_string());
    }
    words
}

fn capitalize(w: &str) -> String {
    let lower = w.to_ascii_lowercase();
    let mut c = lower.into_bytes();
    if let Some(f) = c.first_mut() {
        f.make_ascii_uppercase();
    }
    // Only ASCII bytes were changed, so this stays valid UTF-8.
    String::from_utf8(c).unwrap_or_default()
}

/// Case-style variants of a multi-word identifier: camelCase, PascalCase,
/// snake_case and UPPER_SNAKE, deduplicated, in that order.
pub fn case_variants(words: &[String]) -> Vec<String> {
    if words.is_empty() {
        return Vec::new();
    }
    let lower: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
    let pascal: String = words.iter().map(|w| capitalize(w)).collect();
    let camel = format!(
        "{}{}",
        lower[0],
        words[1..].iter().map(|w| capitalize(w)).collect::<String>()
    );
    let snake = lower.join("_");
    let upper = snake.to_ascii_uppercase();
    let mut out: Vec<String> = Vec::new();
    for v in [camel, pascal, snake, upper] {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

/// Plausible typos of `tok`, used for zero-hit (C8) candidates: swap two
/// adjacent letters, drop a letter, double a letter, or substitute a vowel.
/// Returns `None` when the chosen edit would not change the token.
pub fn perturb(tok: &str, rng: &mut impl Rng) -> Option<String> {
    let mut b = tok.as_bytes().to_vec();
    let letters: Vec<usize> = (0..b.len())
        .filter(|&i| b[i].is_ascii_alphabetic())
        .collect();
    if letters.len() < 3 {
        return None;
    }
    let i = letters[rng.random_range(1..letters.len())];
    match rng.random_range(0..4u8) {
        0 => {
            let j = i - 1;
            if b[j] == b[i] || !b[j].is_ascii_alphabetic() {
                return None;
            }
            b.swap(i, j);
        }
        1 => {
            b.remove(i);
        }
        2 => {
            b.insert(i, b[i]);
        }
        _ => {
            const SWAPS: [(u8, u8); 10] = [
                (b'a', b'e'),
                (b'e', b'a'),
                (b'i', b'y'),
                (b'o', b'u'),
                (b'u', b'o'),
                (b'y', b'i'),
                (b'A', b'E'),
                (b'E', b'A'),
                (b'I', b'Y'),
                (b'O', b'U'),
            ];
            let (_, to) = SWAPS.iter().find(|(from, _)| *from == b[i])?;
            b[i] = *to;
        }
    }
    let s = String::from_utf8(b).ok()?;
    (s != tok && s.len() >= 2).then_some(s)
}

/// Character class of one identifier byte, for the C7 shape abstraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Upper,
    Lower,
    Digit,
    Underscore,
}

fn shape_of(b: u8) -> Option<Shape> {
    match b {
        b'A'..=b'Z' => Some(Shape::Upper),
        b'a'..=b'z' => Some(Shape::Lower),
        b'0'..=b'9' => Some(Shape::Digit),
        b'_' => Some(Shape::Underscore),
        _ => None,
    }
}

/// Abstract an identifier into a regex of character-class runs, e.g.
/// `ABC123` → `[A-Z]{3}[0-9]+` or `[A-Z]+[0-9]{3}`. Underscores stay as
/// single literal `_`. Each run gets an exact count (when ≤ 4) or `+`, at
/// random. Returns `None` for tokens with fewer than two class runs, so the
/// result never degenerates into one class.
pub fn shape_regex(tok: &str, rng: &mut impl Rng) -> Option<String> {
    let mut runs: Vec<(Shape, usize)> = Vec::new();
    for &b in tok.as_bytes() {
        let s = shape_of(b)?;
        match runs.last_mut() {
            Some((last, n)) if *last == s => *n += 1,
            _ => runs.push((s, 1)),
        }
    }
    let class_runs = runs.iter().filter(|(s, _)| *s != Shape::Underscore).count();
    if class_runs < 2 {
        return None;
    }
    let mut out = String::new();
    for (s, n) in runs {
        let class = match s {
            Shape::Upper => "[A-Z]",
            Shape::Lower => "[a-z]",
            Shape::Digit => "[0-9]",
            Shape::Underscore => {
                // At most two literal bytes in a row, so no usable trigram.
                out.push_str(if n >= 2 { "__" } else { "_" });
                continue;
            }
        };
        out.push_str(class);
        if n <= 4 && rng.random_bool(0.5) {
            if n > 1 {
                out.push_str(&format!("{{{n}}}"));
            }
        } else {
            out.push('+');
        }
    }
    Some(out)
}

/// Whether every byte is printable ASCII (0x20–0x7E).
pub fn is_printable_ascii(s: &[u8]) -> bool {
    s.iter().all(|&b| (0x20..=0x7e).contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    fn toks(s: &str) -> Vec<&str> {
        tokenize(s.as_bytes())
            .into_iter()
            .map(|sp| &s[sp.start..sp.end])
            .collect()
    }

    #[test]
    fn tokenizer() {
        assert_eq!(
            toks("if err != nil { x.y; 9abc a1 _z }"),
            ["if", "err", "nil", "x", "y", "a1", "_z"]
                .into_iter()
                .filter(|t| t.len() >= 2)
                .collect::<Vec<_>>()
        );
        let s = "context.WithValue(ctx) Foo::new a->b";
        let t = tokenize(s.as_bytes());
        let q: Vec<&str> = qualified_pairs(s.as_bytes(), &t)
            .into_iter()
            .map(|sp| &s[sp.start..sp.end])
            .collect();
        assert_eq!(q, ["context.WithValue", "Foo::new"]);
    }

    #[test]
    fn words_and_variants() {
        assert_eq!(split_words("HTTPClient"), ["HTTP", "Client"]);
        assert_eq!(split_words("fooClient"), ["foo", "Client"]);
        assert_eq!(split_words("foo_client2"), ["foo", "client2"]);
        assert_eq!(split_words("utf8Decode"), ["utf8", "Decode"]);
        let v = case_variants(&split_words("fooClient"));
        assert_eq!(v, ["fooClient", "FooClient", "foo_client", "FOO_CLIENT"]);
    }

    #[test]
    fn identifier_heuristic() {
        assert!(is_identifier_like("THNN_CudaSpatial"));
        assert!(!is_identifier_like("deadbeefcafe1234"));
        assert!(!is_identifier_like("a1234"));
    }

    #[test]
    fn perturb_changes_token() {
        let mut rng = ChaCha8Rng::seed_from_u64(7);
        for _ in 0..200 {
            if let Some(p) = perturb("getUserByEmailAddress", &mut rng) {
                assert_ne!(p, "getUserByEmailAddress");
            }
        }
    }

    #[test]
    fn shapes() {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        for _ in 0..50 {
            let r = shape_regex("ABC123", &mut rng).unwrap();
            assert!(r.starts_with("[A-Z]") && r.contains("[0-9]"), "{r}");
            assert!(regex::Regex::new(&r).unwrap().is_match("ABC123"));
        }
        assert!(shape_regex("lowercase", &mut rng).is_none());
        let r = shape_regex("foo__bar", &mut rng).unwrap();
        assert!(r.contains("__"));
    }
}

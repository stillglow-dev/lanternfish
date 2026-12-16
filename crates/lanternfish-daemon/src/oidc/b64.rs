//! Strict base64url (RFC 4648 §5) without padding, as JWS uses it
//! (RFC 7515 §2): the URL-safe alphabet only, no `=`, no whitespace, and
//! the unused low bits of the last symbol must be zero, so every byte
//! string has exactly one accepted encoding.

/// Largest encoded input accepted (design `deploy.md` §2.3).
pub const MAX_INPUT: usize = 16 * 1024;

fn val(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

/// Decode `s`, refusing anything non-canonical. `None` on any error.
pub fn decode(s: &[u8]) -> Option<Vec<u8>> {
    if s.len() > MAX_INPUT || s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for &c in s {
        acc = (acc << 6) | u32::from(val(c)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    // Leftover bits (2 or 4) must be zero: a non-zero tail would give a
    // second encoding of the same bytes.
    (acc == 0).then_some(out)
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Encode without padding (tests and token minting in tests).
pub fn encode(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for chunk in b.chunks(3) {
        let n = match chunk.len() {
            3 => (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]),
            2 => (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8),
            _ => u32::from(chunk[0]) << 16,
        };
        let syms = chunk.len() + 1;
        for i in 0..syms {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng};

    /// An independent reference: standard base64 by a different method
    /// (bit string of the whole input), then the URL-safe mapping.
    fn reference(b: &[u8]) -> String {
        let std = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut bits = String::new();
        for x in b {
            bits.push_str(&format!("{x:08b}"));
        }
        while bits.len() % 6 != 0 {
            bits.push('0');
        }
        let mut s = String::new();
        for i in (0..bits.len()).step_by(6) {
            let v = u8::from_str_radix(&bits[i..i + 6], 2).unwrap();
            s.push(std[v as usize] as char);
        }
        s.replace('+', "-").replace('/', "_")
    }

    #[test]
    fn round_trips_against_a_reference_encoder() {
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(7);
        for len in 0..200 {
            for _ in 0..8 {
                let b: Vec<u8> = (0..len).map(|_| rng.random()).collect();
                let e = encode(&b);
                assert_eq!(e, reference(&b), "len {len}");
                assert_eq!(decode(e.as_bytes()).as_deref(), Some(&b[..]));
            }
        }
    }

    #[test]
    fn refuses_non_canonical_forms() {
        assert_eq!(decode(b"").as_deref(), Some(&[][..]));
        // Padding, the standard alphabet, whitespace.
        for bad in [&b"QQ=="[..], b"QQ=", b"a+b/", b"QU E", b"QUJD\n"] {
            assert!(decode(bad).is_none(), "{:?}", String::from_utf8_lossy(bad));
        }
        // "QQ" is "A"; "QR" has a non-zero tail and must be refused.
        assert_eq!(decode(b"QQ").as_deref(), Some(&b"A"[..]));
        assert!(decode(b"QR").is_none());
        assert!(decode(b"QUI").is_some());
        assert!(decode(b"QUJ").is_none());
        // A length of 1 mod 4 cannot be produced by an encoder.
        assert!(decode(b"QUJDR").is_none());
        // The size cap.
        let big = vec![b'A'; MAX_INPUT + 4];
        assert!(decode(&big).is_none());
    }
}

//! Compact JWS parsing and signature verification (RFC 7515, RFC 7518
//! §3.3–§3.4, RFC 8725), on `ring`. Design `deploy.md` §2.2–§2.3 steps
//! 1–4. Pure: no clock, no I/O.
//!
//! Only RS256 and ES256 exist here. The key always comes from the cached
//! key set by `kid`; `jku`, `x5u`, `jwk`, `x5c` and `x5t` in the header are
//! ignored, `crit` is refused, and `b64: false` is refused.

use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use serde_json::{Map, Value};

use super::Reason;
use super::{b64, json};

/// Largest token accepted, in bytes.
pub const MAX_TOKEN: usize = 16 * 1024;
/// Largest decoded header.
pub const MAX_HEADER: usize = 2 * 1024;
/// Largest decoded payload.
pub const MAX_PAYLOAD: usize = 8 * 1024;
/// Largest `kid`.
pub const MAX_KID: usize = 256;

/// The two algorithms this build verifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Alg {
    Rs256,
    Es256,
}

impl Alg {
    pub fn parse(s: &str) -> Option<Alg> {
        match s {
            "RS256" => Some(Alg::Rs256),
            "ES256" => Some(Alg::Es256),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Alg::Rs256 => "RS256",
            Alg::Es256 => "ES256",
        }
    }
}

/// A verification key from the key set.
#[derive(Clone, PartialEq, Eq)]
pub enum PublicKey {
    /// Big-endian modulus and exponent, no leading zeros.
    Rsa { n: Vec<u8>, e: Vec<u8> },
    /// Uncompressed SEC1 point `0x04 ‖ x ‖ y` on P-256.
    P256 { point: Vec<u8> },
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PublicKey::Rsa { n, .. } => write!(f, "Rsa({} bits)", n.len() * 8),
            PublicKey::P256 { .. } => f.write_str("P256"),
        }
    }
}

impl PublicKey {
    /// The algorithm this key verifies.
    pub fn alg(&self) -> Alg {
        match self {
            PublicKey::Rsa { .. } => Alg::Rs256,
            PublicKey::P256 { .. } => Alg::Es256,
        }
    }
}

/// The header fields we act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub alg: Alg,
    pub kid: String,
}

/// A token split and decoded, not yet verified.
#[derive(Debug)]
pub struct Parsed<'a> {
    pub header: Header,
    /// `header.payload` exactly as received (the signing input).
    pub signing_input: &'a [u8],
    /// The decoded payload bytes (parsed only after the signature holds).
    pub payload: Vec<u8>,
    pub signature: Vec<u8>,
}

/// Steps 1 and 2: shape and header. `allowed` is the configured
/// allowlist (a subset of RS256/ES256).
pub fn parse<'a>(
    token: &'a str,
    allowed: &[Alg],
    require_at_jwt: bool,
) -> Result<Parsed<'a>, Reason> {
    let t = token.as_bytes();
    if t.is_empty() || t.len() > MAX_TOKEN || !t.is_ascii() {
        return Err(Reason::Malformed);
    }
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Reason::Malformed);
    };
    if h.is_empty() || p.is_empty() || s.is_empty() {
        return Err(Reason::Malformed);
    }
    let hb = b64::decode(h.as_bytes()).ok_or(Reason::Malformed)?;
    let payload = b64::decode(p.as_bytes()).ok_or(Reason::Malformed)?;
    let signature = b64::decode(s.as_bytes()).ok_or(Reason::Malformed)?;
    let header = header(&hb, allowed, require_at_jwt)?;
    Ok(Parsed {
        header,
        signing_input: &t[..h.len() + 1 + p.len()],
        payload,
        signature,
    })
}

fn header(b: &[u8], allowed: &[Alg], require_at_jwt: bool) -> Result<Header, Reason> {
    let m: Map<String, Value> = json::object(b, MAX_HEADER).ok_or(Reason::Header)?;
    let alg = match m.get("alg") {
        Some(Value::String(s)) => Alg::parse(s).ok_or(Reason::Header)?,
        _ => return Err(Reason::Header),
    };
    if !allowed.contains(&alg) {
        return Err(Reason::Header);
    }
    let kid = match m.get("kid") {
        Some(Value::String(s)) if !s.is_empty() && s.len() <= MAX_KID => s.clone(),
        _ => return Err(Reason::Header),
    };
    match m.get("typ") {
        None if !require_at_jwt => {}
        Some(Value::String(t))
            if t.eq_ignore_ascii_case("at+jwt")
                || (!require_at_jwt && t.eq_ignore_ascii_case("jwt")) => {}
        _ => return Err(Reason::Header),
    }
    // No extension is understood (RFC 7515 §4.1.11).
    if m.contains_key("crit") {
        return Err(Reason::Header);
    }
    // RFC 7797 unencoded payloads are never accepted.
    if m.contains_key("b64") {
        return Err(Reason::Header);
    }
    Ok(Header { alg, kid })
}

/// Step 4: the signature over the signing input, with `key`. The key's
/// type must match the algorithm (checked here as well as by the caller).
pub fn verify(alg: Alg, key: &PublicKey, msg: &[u8], sig: &[u8]) -> Result<(), Reason> {
    match (alg, key) {
        (Alg::Rs256, PublicKey::Rsa { n, e }) => RsaPublicKeyComponents { n, e }
            .verify(&signature::RSA_PKCS1_2048_8192_SHA256, msg, sig)
            .map_err(|_| Reason::Signature),
        (Alg::Es256, PublicKey::P256 { point }) => {
            // JWS ES256 is the raw r ‖ s, exactly 64 bytes, never DER.
            if sig.len() != 64 {
                return Err(Reason::Signature);
            }
            UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point)
                .verify(msg, sig)
                .map_err(|_| Reason::Signature)
        }
        _ => Err(Reason::KeyMismatch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 7515 Appendix A.2 (RS256) and A.3 (ES256), byte for byte. The
    // examples carry no `kid`, so they exercise the primitive only.
    const A2_N: &str = "ofgWCuLjybRlzo0tZWJjNiuSfb4p4fAkd_wWJcyQoTbji9k0l8W26mPddxHmfHQp-Vaw-4qPCJrcS2mJPMEzP1Pt0Bm4d4QlL-yRT-SFd2lZS-pCgNMsD1W_YpRPEwOWvG6b32690r2jZ47soMZo9wGzjb_7OMg0LOL-bSf63kpaSHSXndS5z5rexMdbBYUsLA9e-KXBdQOS-UTo7WTBEMa2R2CapHg665xsmtdVMTBQY4uDZlxvb3qCo5ZwKh9kG4LT6_I5IhlJH7aGhyxXFvUK-DWNmoudF8NAco9_h9iaGNj8q2ethFkMLs91kzk2PAcDTW9gb54h4FRWyuXpoQ";
    const A2_JWS: &str = "eyJhbGciOiJSUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ.cC4hiUPoj9Eetdgtv3hF80EGrhuB__dzERat0XF9g2VtQgr9PJbu3XOiZj5RZmh7AAuHIm4Bh-0Qc_lF5YKt_O8W2Fp5jujGbds9uJdbF9CUAr7t1dnZcAcQjbKBYNX4BAynRFdiuB--f_nZLgrnbyTyWzO75vRK5h6xBArLIARNPvkSjtQBMHlb1L07Qe7K0GarZRmB_eSN9383LcOLn6_dO--xi12jzDwusC-eOkHWEsqtFZESc6BfI7noOPqvhJ1phCnvWh6IeYI2w9QOYEUipUTI8np6LbgGY9Fs98rqVt5AXLIhWkWywlVmtVrBp0igcN_IoypGlUPQGe77Rw";
    const A3_X: &str = "f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU";
    const A3_Y: &str = "x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0";
    const A3_JWS: &str = "eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ.DtEhU3ljbEg8L38VWAfUAqOyKAM6-Xx-F4GawxaepmXFCgfTjDxw5djxLa8ISlSApmWQxfKTUJqPP3-Kg6NU1Q";

    fn split(jws: &str) -> (&[u8], Vec<u8>) {
        let i = jws.rfind('.').unwrap();
        (
            &jws.as_bytes()[..i],
            b64::decode(&jws.as_bytes()[i + 1..]).unwrap(),
        )
    }

    fn a2_key() -> PublicKey {
        PublicKey::Rsa {
            n: b64::decode(A2_N.as_bytes()).unwrap(),
            e: vec![1, 0, 1],
        }
    }

    fn a3_key() -> PublicKey {
        let mut point = vec![4];
        point.extend(b64::decode(A3_X.as_bytes()).unwrap());
        point.extend(b64::decode(A3_Y.as_bytes()).unwrap());
        PublicKey::P256 { point }
    }

    #[test]
    fn rfc7515_a2_rs256_vector() {
        let (msg, sig) = split(A2_JWS);
        verify(Alg::Rs256, &a2_key(), msg, &sig).unwrap();
        let mut bad = sig.clone();
        bad[10] ^= 1;
        assert_eq!(
            verify(Alg::Rs256, &a2_key(), msg, &bad),
            Err(Reason::Signature)
        );
        // The header has no kid: the full parse refuses it.
        assert_eq!(
            parse(A2_JWS, &[Alg::Rs256], false).unwrap_err(),
            Reason::Header
        );
    }

    #[test]
    fn rfc7515_a3_es256_vector() {
        let (msg, sig) = split(A3_JWS);
        verify(Alg::Es256, &a3_key(), msg, &sig).unwrap();
        // The same signature in DER form is refused (length != 64).
        let der = to_der(&sig);
        assert_eq!(
            verify(Alg::Es256, &a3_key(), msg, &der),
            Err(Reason::Signature)
        );
        // Algorithm / key type mismatch.
        assert_eq!(
            verify(Alg::Rs256, &a3_key(), msg, &sig),
            Err(Reason::KeyMismatch)
        );
        assert_eq!(
            verify(Alg::Es256, &a2_key(), msg, &sig),
            Err(Reason::KeyMismatch)
        );
    }

    /// DER `SEQUENCE { INTEGER r, INTEGER s }` of a raw signature.
    fn to_der(raw: &[u8]) -> Vec<u8> {
        let int = |x: &[u8]| {
            let mut v = x.to_vec();
            while v.len() > 1 && v[0] == 0 {
                v.remove(0);
            }
            if v[0] & 0x80 != 0 {
                v.insert(0, 0);
            }
            let mut o = vec![2, v.len() as u8];
            o.extend(v);
            o
        };
        let mut body = int(&raw[..32]);
        body.extend(int(&raw[32..]));
        let mut o = vec![0x30, body.len() as u8];
        o.extend(body);
        o
    }

    fn tok(header: &str, payload: &str, sig: &[u8]) -> String {
        format!(
            "{}.{}.{}",
            b64::encode(header.as_bytes()),
            b64::encode(payload.as_bytes()),
            b64::encode(sig)
        )
    }

    #[test]
    fn header_rules() {
        let all = [Alg::Rs256, Alg::Es256];
        let ok = |h: &str| parse(&tok(h, "{}", b"x"), &all, false).map(|p| p.header);
        assert!(ok(r#"{"alg":"RS256","kid":"k"}"#).is_ok());
        assert!(ok(r#"{"alg":"ES256","kid":"k","typ":"JWT"}"#).is_ok());
        assert!(ok(r#"{"alg":"ES256","kid":"k","typ":"at+jwt"}"#).is_ok());
        // Keys named by the token are ignored, not fetched or used.
        assert!(ok(r#"{"alg":"RS256","kid":"k","jku":"https://127.0.0.1:1/jwks","x5u":"x","jwk":{},"x5c":[],"x5t":"x"}"#).is_ok());
        for bad in [
            r#"{"alg":"none","kid":"k"}"#,
            r#"{"alg":"HS256","kid":"k"}"#,
            r#"{"alg":"PS256","kid":"k"}"#,
            r#"{"alg":"ES384","kid":"k"}"#,
            r#"{"alg":"EdDSA","kid":"k"}"#,
            r#"{"alg":"rs256","kid":"k"}"#,
            r#"{"alg":"RS256"}"#,
            r#"{"alg":"RS256","kid":""}"#,
            r#"{"alg":"RS256","kid":7}"#,
            r#"{"alg":"RS256","kid":"k","crit":["exp"]}"#,
            r#"{"alg":"RS256","kid":"k","b64":false}"#,
            r#"{"alg":"RS256","kid":"k","typ":"JOSE"}"#,
            r#"{"alg":"RS256","alg":"RS256","kid":"k"}"#,
            r#"{"alg":"ES256","kid":"k","alg":"none"}"#,
            r#"["alg"]"#,
        ] {
            assert_eq!(ok(bad).unwrap_err(), Reason::Header, "{bad}");
        }
        let long_kid = format!(r#"{{"alg":"RS256","kid":"{}"}}"#, "k".repeat(MAX_KID + 1));
        assert_eq!(ok(&long_kid).unwrap_err(), Reason::Header);
        // The allowlist narrows.
        assert_eq!(
            parse(
                &tok(r#"{"alg":"ES256","kid":"k"}"#, "{}", b"x"),
                &[Alg::Rs256],
                false
            )
            .unwrap_err(),
            Reason::Header
        );
        // require_at_jwt.
        assert!(
            parse(
                &tok(r#"{"alg":"RS256","kid":"k","typ":"at+JWT"}"#, "{}", b"x"),
                &all,
                true
            )
            .is_ok()
        );
        for h in [
            r#"{"alg":"RS256","kid":"k"}"#,
            r#"{"alg":"RS256","kid":"k","typ":"JWT"}"#,
        ] {
            assert_eq!(
                parse(&tok(h, "{}", b"x"), &all, true).unwrap_err(),
                Reason::Header
            );
        }
    }

    #[test]
    fn shape_rules() {
        let all = [Alg::Rs256];
        let h = b64::encode(br#"{"alg":"RS256","kid":"k"}"#);
        let good = format!("{h}.e30.c2ln");
        assert!(parse(&good, &all, false).is_ok());
        for bad in [
            String::new(),
            format!("{h}.e30"),
            format!("{h}.e30.c2ln."),
            format!("{h}..c2ln"),
            format!("{h}.e30."),
            format!("{h}.e30=.c2ln"),
            format!("{h}.e30.c2l"),
            format!("{h}.e3 0.c2ln"),
            format!("{h}.e30.c2ln\u{e9}"),
            format!("{h}.{}.c2ln", "A".repeat(MAX_TOKEN)),
        ] {
            assert_eq!(
                parse(&bad, &all, false).unwrap_err(),
                Reason::Malformed,
                "{bad:.60}"
            );
        }
    }
}

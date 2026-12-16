//! The quick start's self-signed TLS **leaf** certificate (R124 slice 3,
//! `docs/design/team-eval.md` §2.1), made in-process with `ring` (already
//! linked): no `openssl` binary, no new crate.
//!
//! - P-256 key, ECDSA with SHA-256, X.509 v3.
//! - **Never a CA** (re-review R-H1): `basicConstraints` critical with
//!   `CA:FALSE`, `keyUsage` critical `digitalSignature`, `extendedKeyUsage`
//!   `serverAuth`, the pattern of a typical CA-signed leaf. A member
//!   pins it with `lfrg setup`; lfrg refuses a pinned CA.
//! - The SANs are the quick start's `--name` (a DNS name, or an IPv4
//!   address as an IP SAN), `localhost` and `127.0.0.1`, which is what
//!   lfrg's self-signed pin rule allows.
//! - Valid exactly [`CERT_DAYS`] from an hour before it is made (no more:
//!   Apple platforms refuse a longer span), so it never expires inside a
//!   trial (review L7: certificate renewal and member
//!   expiry are separate cycles).
//!
//! The DER is written by hand below; the tests check it with the same
//! `rustls-webpki` rules lfrg applies, and with the daemon's own TLS
//! loader and a handshake.

use std::net::Ipv4Addr;
use std::path::Path;

use anyhow::{Result, anyhow, ensure};
use ring::rand::SecureRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};

/// Days the certificate is valid (**[T]**, design §2.1).
pub const CERT_DAYS: i64 = 825;

/// A made certificate: PEM for the files, DER for the pin.
pub struct SelfSigned {
    /// `-----BEGIN CERTIFICATE-----` …
    pub cert_pem: String,
    /// `-----BEGIN PRIVATE KEY-----` … (PKCS#8). A secret.
    pub key_pem: String,
    /// The certificate's DER (what the pin hashes).
    pub der: Vec<u8>,
}

impl std::fmt::Debug for SelfSigned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelfSigned")
            .field("pin", &pin_of(&self.der))
            .field("key_pem", &"<redacted>")
            .finish()
    }
}

// ------------------------------------------------------------------ DER

fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 6);
    v.push(tag);
    let n = body.len();
    if n < 0x80 {
        v.push(n as u8);
    } else {
        let bytes = n.to_be_bytes();
        let skip = bytes.iter().take_while(|b| **b == 0).count();
        v.push(0x80 | (bytes.len() - skip) as u8);
        v.extend_from_slice(&bytes[skip..]);
    }
    v.extend_from_slice(body);
    v
}

fn seq(parts: &[&[u8]]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

const OID_ECDSA_SHA256: &[u8] = &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
const OID_P256: &[u8] = &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
const OID_CN: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x13];
const OID_KEY_USAGE: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x0F];
const OID_EXT_KEY_USAGE: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x25];
const OID_SAN: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x11];
const OID_SERVER_AUTH: &[u8] = &[0x06, 0x08, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
const TRUE: &[u8] = &[0x01, 0x01, 0xFF];

fn extension(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let v = tlv(0x04, value);
    if critical {
        seq(&[oid, TRUE, &v])
    } else {
        seq(&[oid, &v])
    }
}

/// `YYMMDDHHMMSSZ` (UTCTime) before 2050, else GeneralizedTime (RFC 5280
/// §4.1.2.5).
fn time(unix_s: i64) -> Vec<u8> {
    let days = unix_s.div_euclid(86_400);
    let secs = unix_s.rem_euclid(86_400);
    let date = crate::config::ms_date(days * 86_400_000);
    let (y, rest) = date.split_at(4);
    let md: String = rest.chars().filter(|c| *c != '-').collect();
    let hms = format!(
        "{:02}{:02}{:02}Z",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    );
    let year: i64 = y.parse().unwrap_or(0);
    if (1950..2050).contains(&year) {
        tlv(0x17, format!("{}{md}{hms}", &y[2..]).as_bytes())
    } else {
        tlv(0x18, format!("{y}{md}{hms}").as_bytes())
    }
}

/// The SAN entry for the quick start's name: an IPv4 address as an IP
/// SAN, anything else as a DNS name.
fn san_entry(name: &str) -> Vec<u8> {
    match name.parse::<Ipv4Addr>() {
        Ok(ip) => tlv(0x87, &ip.octets()),
        Err(_) => tlv(0x82, name.as_bytes()),
    }
}

/// Make a self-signed leaf for `name` (already checked by the caller: a
/// lowercase DNS name or an IPv4 address), valid from an hour before
/// `now_s` for [`CERT_DAYS`].
pub fn generate(name: &str, now_s: i64) -> Result<SelfSigned> {
    ensure!(
        !name.is_empty() && name.len() <= 253 && name.is_ascii(),
        "the certificate name must be a DNS name or an IPv4 address"
    );
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|_| anyhow!("the system random generator failed"))?;
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|_| anyhow!("the generated key does not load"))?;

    // A positive 128-bit serial (RFC 5280 §4.1.2.2: at most 20 octets).
    let mut serial = [0u8; 16];
    rng.fill(&mut serial)
        .map_err(|_| anyhow!("the system random generator failed"))?;
    serial[0] = (serial[0] & 0x7F) | 0x40;

    let sig_alg = seq(&[OID_ECDSA_SHA256]);
    // X.520 ub-common-name is 64: a longer name is carried by the SAN only
    // (clients match the SAN; the CN is a label).
    let cn = tlv(
        0x0C,
        if name.len() <= 64 {
            name.as_bytes()
        } else {
            b"lanternfish quick start"
        },
    );
    let rdn = tlv(0x31, &seq(&[OID_CN, &cn]));
    let dn = seq(&[&rdn]);
    // Exactly CERT_DAYS from notBefore: Apple platforms refuse a TLS server
    // certificate whose span exceeds 825 days, self-signed ones included.
    let not_before = now_s - 3600;
    let validity = seq(&[&time(not_before), &time(not_before + CERT_DAYS * 86_400)]);
    let alg = seq(&[OID_EC_PUBLIC_KEY, OID_P256]);
    let mut point = vec![0u8];
    point.extend_from_slice(kp.public_key().as_ref());
    let spki = seq(&[&alg, &tlv(0x03, &point)]);

    // CA:FALSE is the DEFAULT, so DER leaves it out: an empty SEQUENCE.
    let basic = extension(OID_BASIC_CONSTRAINTS, true, &seq(&[]));
    // digitalSignature only: bit 0, seven unused bits.
    let ku = extension(OID_KEY_USAGE, true, &tlv(0x03, &[0x07, 0x80]));
    let eku = extension(OID_EXT_KEY_USAGE, false, &seq(&[OID_SERVER_AUTH]));
    let mut sans = san_entry(name);
    if name != "localhost" {
        sans.extend(tlv(0x82, b"localhost"));
    }
    if name != "127.0.0.1" {
        sans.extend(tlv(0x87, &[127, 0, 0, 1]));
    }
    let san = extension(OID_SAN, false, &tlv(0x30, &sans));
    let exts = tlv(0xA3, &seq(&[&basic, &ku, &eku, &san]));

    let version = tlv(0xA0, &[0x02, 0x01, 0x02]);
    let tbs = seq(&[
        &version,
        &tlv(0x02, &serial),
        &sig_alg,
        &dn,
        &validity,
        &dn,
        &spki,
        &exts,
    ]);
    let sig = kp
        .sign(&rng, &tbs)
        .map_err(|_| anyhow!("signing the certificate failed"))?;
    let mut bits = vec![0u8];
    bits.extend_from_slice(sig.as_ref());
    let der = seq(&[&tbs, &sig_alg, &tlv(0x03, &bits)]);
    Ok(SelfSigned {
        cert_pem: pem("CERTIFICATE", &der),
        key_pem: pem("PRIVATE KEY", pkcs8.as_ref()),
        der,
    })
}

// ------------------------------------------------------- reading back

/// One DER TLV at the start of `b`: `(tag, body, rest)`. Definite lengths
/// of at most four octets only; `None` on anything else.
fn read_tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, b) = b.split_first()?;
    let (&l, b) = b.split_first()?;
    let (len, b) = if l < 0x80 {
        (usize::from(l), b)
    } else {
        let n = usize::from(l & 0x7F);
        if n == 0 || n > 4 || b.len() < n {
            return None;
        }
        let len = b[..n]
            .iter()
            .fold(0usize, |acc, x| (acc << 8) | usize::from(*x));
        (len, &b[n..])
    };
    (b.len() >= len).then(|| (tag, &b[..len], &b[len..]))
}

/// Days since 1970-01-01 of a proleptic Gregorian date (civil calendar).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A UTCTime or GeneralizedTime (`…Z`, whole seconds) as Unix seconds.
/// Anything but ASCII digits before the `Z` is unreadable.
fn read_time(tag: u8, body: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(body).ok()?;
    let s = s.strip_suffix('Z')?;
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (year, rest) = match tag {
        0x17 if s.len() == 12 => {
            let yy: i64 = s[..2].parse().ok()?;
            (if yy < 50 { 2000 + yy } else { 1900 + yy }, &s[2..])
        }
        0x18 if s.len() == 14 => (s[..4].parse().ok()?, &s[4..]),
        _ => return None,
    };
    if !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = |i: usize| -> i64 { rest[i..i + 2].parse().unwrap_or(-1) };
    let (mo, d, h, mi, se) = (n(0), n(2), n(4), n(6), n(8));
    if !(1..=12).contains(&mo)
        || !(1..=31).contains(&d)
        || !(0..24).contains(&h)
        || !(0..60).contains(&mi)
        || !(0..60).contains(&se)
    {
        return None;
    }
    Some(days_from_civil(year, mo, d) * 86_400 + h * 3600 + mi * 60 + se)
}

/// A certificate's `notAfter` as Unix seconds, read from its DER.
pub fn not_after_s(der: &[u8]) -> Result<i64> {
    validity_s(der).map(|(_, end)| end)
}

/// A certificate's `(notBefore, notAfter)` as Unix seconds.
pub fn validity_s(der: &[u8]) -> Result<(i64, i64)> {
    let bad = || anyhow!("the certificate's validity could not be read");
    let (_, cert, _) = read_tlv(der).filter(|t| t.0 == 0x30).ok_or_else(bad)?;
    let (_, tbs, _) = read_tlv(cert).filter(|t| t.0 == 0x30).ok_or_else(bad)?;
    let mut rest = tbs;
    // [0] version (optional), serial, signature algorithm, issuer, then
    // the validity.
    let (tag, _, r) = read_tlv(rest).ok_or_else(bad)?;
    if tag == 0xA0 {
        rest = r;
    }
    for want in [0x02, 0x30, 0x30] {
        let (tag, _, r) = read_tlv(rest).ok_or_else(bad)?;
        ensure!(tag == want, bad());
        rest = r;
    }
    let (tag, validity, _) = read_tlv(rest).ok_or_else(bad)?;
    ensure!(tag == 0x30, bad());
    let (tag, t, r) = read_tlv(validity).ok_or_else(bad)?;
    let start = read_time(tag, t).ok_or_else(bad)?;
    let (tag, t, _) = read_tlv(r).ok_or_else(bad)?;
    Ok((start, read_time(tag, t).ok_or_else(bad)?))
}

/// The `notAfter` of the leaf (first) certificate of a PEM file.
pub fn leaf_not_after_s(cert_file: &Path) -> Result<i64> {
    leaf_validity_s(cert_file).map(|(_, end)| end)
}

/// The `(notBefore, notAfter)` of the leaf certificate of a PEM file.
pub fn leaf_validity_s(cert_file: &Path) -> Result<(i64, i64)> {
    let certs = crate::tls::read_certs("cert_file", cert_file)?;
    validity_s(certs[0].as_ref())
}

// ------------------------------------------------------------------ PEM

fn b64_std(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for (i, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if i <= c.len() {
                out.push(A[((n >> shift) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn pem(label: &str, der: &[u8]) -> String {
    let b = b64_std(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap_or_default());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

// ------------------------------------------------------------------ pin

/// `sha256/<64 lowercase hex>` of a certificate's DER: the pin of the
/// member bundle (§2.2) and what `lfrg setup` checks.
pub fn pin_of(der: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, der);
    let mut s = String::with_capacity(7 + 64);
    s.push_str("sha256/");
    for b in d.as_ref() {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// The pin of the leaf (first) certificate of a PEM chain file, read
/// through the daemon's own certificate reader.
pub fn leaf_pin(cert_file: &Path) -> Result<String> {
    let certs = crate::tls::read_certs("cert_file", cert_file)?;
    Ok(pin_of(certs[0].as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der_lengths_use_the_long_form_past_127() {
        assert_eq!(tlv(0x04, &[0; 3]), vec![0x04, 3, 0, 0, 0]);
        assert_eq!(&tlv(0x04, &[0; 200])[..3], &[0x04, 0x81, 200]);
        assert_eq!(&tlv(0x04, &[0; 300])[..4], &[0x04, 0x82, 0x01, 0x2C]);
    }

    /// A time that is not plain ASCII digits is unreadable (the
    /// certificate then counts as damaged): never a panic, never a sign.
    #[test]
    fn odd_times_are_unreadable() {
        assert_eq!(read_time(0x17, "2\u{e9}345678901Z".as_bytes()), None);
        assert_eq!(read_time(0x18, "200\u{e9}123123595Z".as_bytes()), None);
        assert_eq!(read_time(0x18, b"+0501231235959Z"), None);
        assert_eq!(read_time(0x17, b"+51231235959Z"), None);
    }

    #[test]
    fn times_switch_to_generalized_in_2050() {
        assert_eq!(time(0), tlv(0x17, b"700101000000Z"));
        // 2050-01-01T00:00:00Z
        assert_eq!(time(2_524_608_000), tlv(0x18, b"20500101000000Z"));
    }

    #[test]
    fn not_after_reads_back_what_generate_wrote() {
        for now in [1_700_000_000_i64, 2_600_000_000] {
            let c = generate("127.0.0.1", now).unwrap();
            assert_eq!(
                not_after_s(&c.der).unwrap(),
                now - 3600 + CERT_DAYS * 86_400,
                "{now}"
            );
        }
        // Both time forms, and the civil calendar across a leap day.
        assert_eq!(read_time(0x17, b"700101000000Z"), Some(0));
        assert_eq!(read_time(0x18, b"20500101000000Z"), Some(2_524_608_000));
        assert_eq!(read_time(0x17, b"240229120000Z"), Some(1_709_208_000));
        assert_eq!(read_time(0x17, b"241301000000Z"), None);
        assert_eq!(read_time(0x17, b"2401010000Z"), None);
        assert!(not_after_s(b"\x30\x03\x02\x01\x01").is_err());
        assert!(not_after_s(&[]).is_err());
        // A cut certificate is refused, never read past its end.
        let c = generate("127.0.0.1", 1_700_000_000).unwrap();
        assert!(not_after_s(&c.der[..c.der.len() / 2]).is_err());
    }

    #[test]
    fn pem_base64_is_standard_and_padded() {
        assert_eq!(b64_std(b"f"), "Zg==");
        assert_eq!(b64_std(b"fo"), "Zm8=");
        assert_eq!(b64_std(b"foo"), "Zm9v");
        assert_eq!(b64_std(&[0xfb, 0xff]), "+/8=");
    }
}

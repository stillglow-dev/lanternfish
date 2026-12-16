//! GitHub App authentication (`scm-github.md` §5.3, §5.4; F37, F38).
//!
//! - The App private key is a PEM file, PKCS#1 (`BEGIN RSA PRIVATE KEY`,
//!   what GitHub hands out) or PKCS#8 (`BEGIN PRIVATE KEY`); the page read
//!   does not say which (F37 ND), so both are accepted. PEM is decoded by
//!   `ureq::tls::parse_pem` and the key loaded into `ring` (OD2).
//! - The JWT is RS256 over `{"iat","exp","iss"}` with `iat` 60 s in the past
//!   and `exp` 9 min ahead (the documented maximum is 10). PKCS#1 v1.5
//!   signing is deterministic, so a fixed clock gives a fixed JWT.
//! - Installation tokens live in memory only, per organisation. One is
//!   replaced once less than [`REPLACE_BELOW`] of its life remains, and the
//!   git credential refuses one with less than [`REFUSE_BELOW`] (R11). A
//!   minted `expires_at` is clamped to at most [`MAX_TOKEN_LIFE`] ahead
//!   (the documented life is one hour), so a body value cannot keep a token
//!   "fresh" past its real life.

use std::fmt;
use std::time::Duration;

use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};

use crate::cred::Secret;
use crate::model::UnixMillis;

use super::wire::b64url;

/// Replace an installation token once less than this is left (R11).
pub const REPLACE_BELOW: Duration = Duration::from_secs(30 * 60);
/// The git credential refuses a token with less than this left (R11).
pub const REFUSE_BELOW: Duration = Duration::from_secs(15 * 60);
/// Installation tokens expire one hour after creation (F38).
pub const MAX_TOKEN_LIFE: Duration = Duration::from_secs(60 * 60);
/// `iat` is set this far in the past (F37).
pub const JWT_BACKDATE_S: i64 = 60;
/// `exp` is set this far ahead (F37: at most 10 min).
pub const JWT_LIFE_S: i64 = 9 * 60;

/// An App signing key. `Debug` never prints it.
pub struct AppKey(RsaKeyPair);

impl fmt::Debug for AppKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AppKey(<redacted>)")
    }
}

impl AppKey {
    /// Parse the first private key of a PEM file (PKCS#1 or PKCS#8 RSA).
    /// Errors never quote the key material.
    pub fn from_pem(pem: &str) -> Result<Self, String> {
        for item in ureq::tls::parse_pem(pem.as_bytes()) {
            match item {
                Ok(ureq::tls::PemItem::PrivateKey(k)) => {
                    // `ureq` reports the kind but does not export its type;
                    // each loader refuses the other's encoding (and any
                    // non-RSA key), so trying both is exact.
                    return RsaKeyPair::from_pkcs8(k.der())
                        .or_else(|_| RsaKeyPair::from_der(k.der()))
                        .map(Self)
                        .map_err(|_| "the App key is not a loadable RSA key".to_string());
                }
                Ok(_) => {}
                Err(_) => return Err("the App key file is not valid PEM".into()),
            }
        }
        Err("the App key file holds no private key".into())
    }

    /// The public half (PKCS#1 `RSAPublicKey` DER), for tests and checks.
    pub fn public_der(&self) -> Vec<u8> {
        use ring::signature::KeyPair;
        self.0.public_key().as_ref().to_vec()
    }

    /// The App JWT for `iss` (the App's client id or numeric id) at
    /// `now_s` (Unix seconds).
    pub fn jwt(&self, iss: &str, now_s: i64) -> Result<Secret, String> {
        let header = r#"{"alg":"RS256","typ":"JWT"}"#;
        let iss = serde_json::to_string(iss).map_err(|e| e.to_string())?;
        let claims = format!(
            r#"{{"iat":{},"exp":{},"iss":{iss}}}"#,
            now_s - JWT_BACKDATE_S,
            now_s + JWT_LIFE_S
        );
        let input = format!(
            "{}.{}",
            b64url(header.as_bytes()),
            b64url(claims.as_bytes())
        );
        let mut sig = vec![0u8; self.0.public().modulus_len()];
        self.0
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                input.as_bytes(),
                &mut sig,
            )
            .map_err(|_| "RS256 signing failed".to_string())?;
        Ok(Secret::from_owned(format!("{input}.{}", b64url(&sig))))
    }
}

/// An installation token in the per-organisation cache.
#[derive(Debug, Clone)]
pub struct InstallToken {
    pub token: Secret,
    /// Clamped to at most [`MAX_TOKEN_LIFE`] after the mint.
    pub expires_at: UnixMillis,
    /// Minted with the read-only `permissions` body (§5.3 step 4).
    pub narrowed: bool,
}

impl InstallToken {
    /// Milliseconds of life left at `now` (never negative).
    pub fn left_ms(&self, now: i64) -> i64 {
        (self.expires_at.0 - now).max(0)
    }
    /// Good for REST calls: at least [`REPLACE_BELOW`] left.
    pub fn fresh(&self, now: i64) -> bool {
        self.left_ms(now) >= REPLACE_BELOW.as_millis() as i64
    }
    /// Good for a git fetch: at least [`REFUSE_BELOW`] left.
    pub fn usable_for_git(&self, now: i64) -> bool {
        self.left_ms(now) >= REFUSE_BELOW.as_millis() as i64
    }
}

/// The expiry of a freshly minted token: the body's `expires_at`, clamped
/// to at most [`MAX_TOKEN_LIFE`] after `now`; refused when missing,
/// unparseable or not in the future.
pub fn minted_expiry(expires_at: Option<&str>, now: i64) -> Result<UnixMillis, String> {
    let at = expires_at
        .and_then(crate::hosts::gitea::wire::parse_rfc3339)
        .ok_or("token expires_at missing or not RFC 3339")?;
    if at <= now {
        return Err("minted token is already expired".into());
    }
    Ok(UnixMillis(at.min(now + MAX_TOKEN_LIFE.as_millis() as i64)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

    const PKCS1: &str = include_str!("../../../tests/fixtures/github/test-app-key.pkcs1.pem");
    const PKCS8: &str = include_str!("../../../tests/fixtures/github/test-app-key.pkcs8.pem");

    fn b64url_decode(s: &str) -> Vec<u8> {
        let mut std = s.replace('-', "+").replace('_', "/");
        while std.len() % 4 != 0 {
            std.push('=');
        }
        let t = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        for c in std.as_bytes().chunks(4) {
            let v: Vec<u32> = c
                .iter()
                .map(|b| t.iter().position(|x| x == b).map_or(0, |p| p as u32))
                .collect();
            let n = (v[0] << 18) | (v[1] << 12) | (v[2] << 6) | v[3];
            out.push((n >> 16) as u8);
            if c[2] != b'=' {
                out.push((n >> 8) as u8);
            }
            if c[3] != b'=' {
                out.push(n as u8);
            }
        }
        out
    }

    /// Both encodings of the one test key load, report their kind, and
    /// sign the same JWT byte for byte; the signature verifies with the
    /// public half and the claims are the documented ones (F37).
    #[test]
    fn jwt_from_pkcs1_and_pkcs8() {
        assert!(PKCS1.starts_with("-----BEGIN RSA PRIVATE KEY-----"));
        assert!(PKCS8.starts_with("-----BEGIN PRIVATE KEY-----"));
        let kinds: Vec<String> = [PKCS1, PKCS8]
            .iter()
            .map(|p| match ureq::tls::parse_pem(p.as_bytes()).next() {
                Some(Ok(ureq::tls::PemItem::PrivateKey(k))) => format!("{:?}", k.kind()),
                _ => panic!("not a private key"),
            })
            .collect();
        assert_eq!(kinds, ["Pkcs1", "Pkcs8"]);
        let a = AppKey::from_pem(PKCS1).unwrap();
        let b = AppKey::from_pem(PKCS8).unwrap();
        assert_eq!(a.public_der(), b.public_der());
        let now = 1_800_000_000;
        let ja = a.jwt("Iv23liEXAMPLE", now).unwrap();
        let jb = b.jwt("Iv23liEXAMPLE", now).unwrap();
        assert_eq!(ja.expose(), jb.expose(), "deterministic, same key");
        let parts: Vec<&str> = ja.expose().split('.').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(
            String::from_utf8(b64url_decode(parts[0])).unwrap(),
            r#"{"alg":"RS256","typ":"JWT"}"#
        );
        let claims: serde_json::Value = serde_json::from_slice(&b64url_decode(parts[1])).unwrap();
        assert_eq!(claims["iat"], now - 60);
        assert_eq!(claims["exp"], now + 540);
        assert_eq!(claims["iss"], "Iv23liEXAMPLE");
        let pk = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, a.public_der());
        let signed = format!("{}.{}", parts[0], parts[1]);
        assert!(
            pk.verify(signed.as_bytes(), &b64url_decode(parts[2]))
                .is_ok()
        );
        // A changed claim does not verify.
        let forged = format!("{}.{}", parts[0], parts[0]);
        assert!(
            pk.verify(forged.as_bytes(), &b64url_decode(parts[2]))
                .is_err()
        );
        // The key never reaches Debug.
        assert_eq!(format!("{a:?}"), "AppKey(<redacted>)");
        assert!(!format!("{ja:?}").contains(parts[2]));
    }

    #[test]
    fn bad_keys_are_refused_without_quoting_them() {
        for bad in [
            "",
            "not pem",
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
        ] {
            let e = AppKey::from_pem(bad).unwrap_err();
            assert!(!e.contains("AAAA"), "{e}");
        }
        // An EC key is not an App key.
        let ec = "-----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIBQ=\n-----END EC PRIVATE KEY-----\n";
        assert!(AppKey::from_pem(ec).is_err());
    }

    /// The margins of R11 and the expiry clamp.
    #[test]
    fn token_margins_and_expiry_clamp() {
        let now = 1_800_000_000_000i64;
        let min = 60_000i64;
        let tok = |left_min: i64| InstallToken {
            token: Secret::for_test("t"),
            expires_at: UnixMillis(now + left_min * min),
            narrowed: true,
        };
        assert!(tok(31).fresh(now) && tok(30).fresh(now) && !tok(29).fresh(now));
        assert!(tok(16).usable_for_git(now) && tok(15).usable_for_git(now));
        assert!(!tok(14).usable_for_git(now) && !tok(-5).usable_for_git(now));
        assert_eq!(tok(-5).left_ms(now), 0);
        // Two hours claimed: clamped to one.
        let at = minted_expiry(Some("2027-01-15T10:00:00Z"), now).unwrap();
        assert_eq!(at.0, now + 60 * min);
        let soon = crate::hosts::gitea::wire::parse_rfc3339("2027-01-15T08:10:00Z").unwrap();
        assert_eq!(
            minted_expiry(Some("2027-01-15T08:10:00Z"), soon - 10 * min)
                .unwrap()
                .0,
            soon
        );
        assert!(minted_expiry(Some("2020-01-01T00:00:00Z"), now).is_err());
        assert!(minted_expiry(None, now).is_err());
        assert!(minted_expiry(Some("tomorrow"), now).is_err());
    }
}

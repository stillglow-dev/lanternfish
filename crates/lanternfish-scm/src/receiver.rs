//! Webhook receiver core (design §8): host-agnostic and transport-free.
//!
//! An HTTP front end (axum, behind the future `daemon` feature) hands each
//! request to [`receive`] and answers [`Outcome::status`] (always 204),
//! whatever happened: hosts back off or disable hooks that see non-2xx.
//!
//! [`receive`] streams the **whole** body through the MAC up to
//! [`Limits::hard_cap`] while buffering only the first [`Limits::max_body`]
//! bytes for parsing, then compares in constant time. Only a verified body
//! becomes a [`Delivery`], which the adapter's `CodeHost::parse_hint` turns
//! into hints. Nothing in a payload is trusted beyond "this repo may have
//! moved" (S2): tips always come from `ls-remote`.

use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::cred::Secret;
use crate::host::Delivery;
use crate::model::HostId;

/// Size limits (design §8 [T]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Bytes streamed through the MAC; a longer body is rejected unread.
    pub hard_cap: u64,
    /// Bytes buffered for parsing; a longer verified body is `truncated`.
    pub max_body: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            hard_cap: 32 << 20,
            max_body: 1 << 20,
        }
    }
}

/// How a subscription's deliveries are authenticated.
#[derive(Debug, Clone)]
pub enum Verifier {
    /// HMAC-SHA256 of the raw body, hex, in `header`. A `sha256=` prefix
    /// (GitHub/BBDC style, also sent by Gitea as `X-Hub-Signature-256`) is
    /// accepted; the digest is the same.
    HmacSha256 { header: String, secret: Secret },
    /// HTTP Basic in `Authorization` (Azure DevOps Web Hooks, design
    /// §20.6): user and password compared in constant time. The body is
    /// still read whole up to the hard cap; nothing is accepted over it.
    BasicAuth { username: String, password: Secret },
    /// Standard Webhooks (GitLab signing tokens, scm-gitlab.md GL§8.1,
    /// F23): `secret` is the `whsec_<base64>` signing token, whose key must
    /// decode to exactly [`STANDARD_WEBHOOKS_KEY_LEN`] bytes. The MAC is
    /// HMAC-SHA256 over `webhook-id`, `.`, `webhook-timestamp`, `.`, body;
    /// `webhook-signature` holds space-separated `v1,<base64>` values, any
    /// of which may match. The timestamp must be within `tolerance` of now.
    StandardWebhooks { secret: Secret, tolerance: Duration },
}

/// Key length a GitLab signing token must decode to (`POST /hooks` accepts
/// `whsec_<base64>` of a 32-byte key, F23).
pub const STANDARD_WEBHOOKS_KEY_LEN: usize = 32;

/// Default timestamp tolerance for Standard Webhooks deliveries **[T]**.
pub const STANDARD_WEBHOOKS_TOLERANCE: Duration = Duration::from_secs(300);

/// Longest `webhook-id` accepted.
const MAX_WEBHOOK_ID: usize = 256;
/// Most `webhook-signature` values read; more is a bad signature.
const MAX_SIGNATURES: usize = 16;

/// The key of a Standard Webhooks signing token: `whsec_` stripped, the
/// rest standard base64 of exactly [`STANDARD_WEBHOOKS_KEY_LEN`] bytes.
/// `None` for anything else. Shared by the verifier and the adapters that
/// register hooks, so both agree on what a valid token is.
pub fn standard_webhooks_key(token: &str) -> Option<[u8; STANDARD_WEBHOOKS_KEY_LEN]> {
    let raw = unbase64(token.strip_prefix("whsec_")?)?;
    raw.try_into().ok()
}

/// Standard Webhooks MAC of one message: HMAC-SHA256 under `key` over
/// `id.timestamp.body` (for senders, tests and the verifier).
pub fn standard_webhooks_mac(key: &[u8], id: &str, timestamp: &str, body: &[u8]) -> [u8; 32] {
    let mut m = standard_webhooks_init(key, id, timestamp);
    m.update(body);
    m.finalize().into_bytes().into()
}

fn standard_webhooks_init(key: &[u8], id: &str, timestamp: &str) -> Hmac<Sha256> {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("hmac takes any key");
    m.update(id.as_bytes());
    m.update(b".");
    m.update(timestamp.as_bytes());
    m.update(b".");
    m
}

/// The `v1` signatures of a `webhook-signature` value. `None` when the
/// value holds more than [`MAX_SIGNATURES`] entries; entries of another
/// version or with malformed base64 are skipped (they can never match).
fn standard_webhooks_sigs(v: &str) -> Option<Vec<[u8; 32]>> {
    let parts: Vec<&str> = v.split_ascii_whitespace().collect();
    if parts.len() > MAX_SIGNATURES {
        return None;
    }
    Some(
        parts
            .into_iter()
            .filter_map(|p| p.strip_prefix("v1,"))
            .filter_map(unbase64)
            .filter_map(|b| <[u8; 32]>::try_from(b).ok())
            .collect(),
    )
}

/// Encode a Standard Webhooks signature value (`v1,<base64>`).
pub fn standard_webhooks_sig(mac: &[u8; 32]) -> String {
    format!("v1,{}", crate::hosts::bbdc::wire::base64(mac))
}

/// A subscription as the receiver needs it (resolved from the URL token).
#[derive(Debug, Clone)]
pub struct SubEntry {
    pub id: String,
    pub host: HostId,
    pub verifier: Verifier,
}

/// Why a request was dropped. Counted (`hook_rejected{reason}`), never
/// returned to the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    UnknownSubscription,
    /// The URL's host id does not own the token's subscription.
    HostMismatch,
    MissingSignature,
    BadSignature,
    /// Over the hard cap: the MAC cannot be checked, so nothing is accepted.
    /// The poller still finds the change (recall drops, §9).
    Oversized,
    ReadError,
    /// The subscription's secret resolved to an empty string: anyone can
    /// sign with it, so nothing is accepted (fail closed).
    EmptySecret,
}

impl Reject {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownSubscription => "unknown_subscription",
            Self::HostMismatch => "host_mismatch",
            Self::MissingSignature => "missing_signature",
            Self::BadSignature => "bad_signature",
            Self::Oversized => "oversized",
            Self::ReadError => "read_error",
            Self::EmptySecret => "empty_secret",
        }
    }
}

/// What the front end does with a request.
#[derive(Debug)]
pub struct Outcome {
    /// Always 204 (design §8: always 2xx, fast).
    pub status: u16,
    pub delivery: Result<Delivery, Reject>,
}

fn reject(r: Reject) -> Outcome {
    Outcome {
        status: 204,
        delivery: Err(r),
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Decode a hex HMAC-SHA256 signature, with or without `sha256=`.
fn decode_sig(v: &str) -> Option<[u8; 32]> {
    let v = v.trim();
    let v = v.strip_prefix("sha256=").unwrap_or(v);
    if v.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in v.as_bytes().chunks(2).enumerate() {
        let nib = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        };
        out[i] = (nib(pair[0])? << 4) | nib(pair[1])?;
    }
    Some(out)
}

/// Hex HMAC-SHA256 of `body` under `secret` (for hook senders and tests).
pub fn sign_hex(secret: &[u8], body: &[u8]) -> String {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(secret).expect("hmac takes any key");
    m.update(body);
    m.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Equality in time independent of where the inputs differ: both sides
/// are hashed first, so length differences leak nothing either.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    use sha2::Digest;
    let (x, y) = (Sha256::digest(a), Sha256::digest(b));
    x.iter()
        .zip(y.iter())
        .fold(0u8, |acc, (p, q)| acc | (p ^ q))
        == 0
}

/// Standard base64 (with padding) to bytes; `None` on any bad input.
fn unbase64(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.is_empty() || s.len() % 4 != 0 || s.len() > 4096 {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a' + 26) as u32,
            b'0'..=b'9' => (c - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for (i, chunk) in bytes.chunks(4).enumerate() {
        let last = i == bytes.len() / 4 - 1;
        let pad = chunk.iter().rev().take_while(|c| **c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for (j, c) in chunk.iter().enumerate() {
            let v = if j >= 4 - pad { 0 } else { val(*c)? };
            n = (n << 6) | v;
        }
        let b = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&b[..3 - pad]);
    }
    Some(out)
}

/// Whether an `Authorization` value is `Basic` for exactly this user and
/// password. Both comparisons always run (no early exit).
fn basic_matches(value: &str, user: &str, password: &str) -> bool {
    let v = value.trim();
    let Some(b64) = v
        .get(..6)
        .filter(|p| p.eq_ignore_ascii_case("basic "))
        .map(|_| &v[6..])
    else {
        return false;
    };
    let Some(raw) = unbase64(b64) else {
        return false;
    };
    let Some(colon) = raw.iter().position(|b| *b == b':') else {
        return false;
    };
    let u = ct_eq(&raw[..colon], user.as_bytes());
    let p = ct_eq(&raw[colon + 1..], password.as_bytes());
    u & p
}

/// Authenticate and bound one request (design §8), with the system clock.
pub fn receive(
    url_host: &HostId,
    sub: Option<&SubEntry>,
    headers: &[(String, String)],
    body: impl Read,
    limits: Limits,
) -> Outcome {
    receive_at(url_host, sub, headers, body, limits, SystemTime::now())
}

/// How the body is checked once read.
enum Check {
    None,
    /// One expected MAC (`verify_slice`, constant time).
    Single(Hmac<Sha256>, [u8; 32]),
    /// Any of several candidate MACs, each compared in constant time.
    Any(Hmac<Sha256>, Vec<[u8; 32]>),
}

/// [`receive`] with an explicit clock (timestamped schemes, GL§8.1).
pub fn receive_at(
    url_host: &HostId,
    sub: Option<&SubEntry>,
    headers: &[(String, String)],
    body: impl Read,
    limits: Limits,
    now: SystemTime,
) -> Outcome {
    let Some(sub) = sub else {
        return reject(Reject::UnknownSubscription);
    };
    if &sub.host != url_host {
        return reject(Reject::HostMismatch);
    }
    let mut mac = match &sub.verifier {
        Verifier::HmacSha256 { header: h, secret } => {
            if secret.expose().is_empty() {
                return reject(Reject::EmptySecret);
            }
            let Some(sig_header) = header(headers, h) else {
                return reject(Reject::MissingSignature);
            };
            let Some(sig) = decode_sig(sig_header) else {
                return reject(Reject::BadSignature);
            };
            let m = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.expose().as_bytes())
                .expect("hmac takes any key");
            Check::Single(m, sig)
        }
        Verifier::BasicAuth { username, password } => {
            if password.expose().is_empty() || username.is_empty() {
                return reject(Reject::EmptySecret);
            }
            let Some(v) = header(headers, "authorization") else {
                return reject(Reject::MissingSignature);
            };
            if !basic_matches(v, username, password.expose()) {
                return reject(Reject::BadSignature);
            }
            Check::None
        }
        Verifier::StandardWebhooks { secret, tolerance } => {
            let Some(key) = standard_webhooks_key(secret.expose()) else {
                return reject(Reject::EmptySecret);
            };
            let (Some(id), Some(ts), Some(sig)) = (
                header(headers, "webhook-id"),
                header(headers, "webhook-timestamp"),
                header(headers, "webhook-signature"),
            ) else {
                return reject(Reject::MissingSignature);
            };
            let id_ok = !id.is_empty()
                && id.len() <= MAX_WEBHOOK_ID
                && id.bytes().all(|b| b.is_ascii_graphic());
            let ts_ok = !ts.is_empty() && ts.len() <= 12 && ts.bytes().all(|b| b.is_ascii_digit());
            if !id_ok || !ts_ok {
                return reject(Reject::BadSignature);
            }
            let sent = Duration::from_secs(ts.parse::<u64>().expect("digits"));
            let now = now.duration_since(UNIX_EPOCH).unwrap_or_default();
            let skew = now.abs_diff(sent);
            if skew > *tolerance {
                return reject(Reject::BadSignature);
            }
            let Some(sigs) = standard_webhooks_sigs(sig).filter(|v| !v.is_empty()) else {
                return reject(Reject::BadSignature);
            };
            Check::Any(standard_webhooks_init(&key, id, ts), sigs)
        }
    };
    // Read one byte past the cap to tell "exactly at cap" from "over".
    let mut reader = body.take(limits.hard_cap.saturating_add(1));
    let mut prefix = Vec::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return reject(Reject::ReadError),
        };
        total += n as u64;
        if total > limits.hard_cap {
            return reject(Reject::Oversized);
        }
        match &mut mac {
            Check::Single(m, _) | Check::Any(m, _) => m.update(&buf[..n]),
            Check::None => {}
        }
        let room = limits.max_body.saturating_sub(prefix.len());
        prefix.extend_from_slice(&buf[..n.min(room)]);
    }
    let verified = match mac {
        Check::None => true,
        Check::Single(m, sig) => m.verify_slice(&sig).is_ok(),
        Check::Any(m, sigs) => {
            let got: [u8; 32] = m.finalize().into_bytes().into();
            // Every candidate is compared; no early exit.
            sigs.iter().fold(false, |acc, s| acc | ct_eq(&got, s))
        }
    };
    if !verified {
        return reject(Reject::BadSignature);
    }
    Outcome {
        status: 204,
        delivery: Ok(Delivery {
            subscription: sub.id.clone(),
            headers: headers.to_vec(),
            truncated: total > prefix.len() as u64,
            body_prefix: prefix,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub() -> SubEntry {
        SubEntry {
            id: "sub-1".into(),
            host: HostId::new("gitea").unwrap(),
            verifier: Verifier::HmacSha256 {
                header: "X-Gitea-Signature".into(),
                secret: Secret::for_test("hook-secret"),
            },
        }
    }

    fn hdrs(sig: &str) -> Vec<(String, String)> {
        vec![
            ("x-gitea-event".into(), "push".into()),
            ("x-gitea-signature".into(), sig.into()),
        ]
    }

    fn run(sig: &str, body: &[u8], limits: Limits) -> Outcome {
        let s = sub();
        receive(&s.host.clone(), Some(&s), &hdrs(sig), body, limits)
    }

    #[test]
    fn empty_secret_accepts_nothing() {
        let mut s = sub();
        s.verifier = Verifier::HmacSha256 {
            header: "X-Gitea-Signature".into(),
            secret: Secret::for_test(""),
        };
        let body = br#"{"ref":"refs/heads/main"}"#;
        // Correctly signed under the empty key, still refused.
        let sig = sign_hex(b"", body);
        let o = receive(
            &s.host.clone(),
            Some(&s),
            &hdrs(&sig),
            &body[..],
            Limits::default(),
        );
        assert_eq!(o.status, 204);
        assert_eq!(o.delivery.unwrap_err(), Reject::EmptySecret);
    }

    #[test]
    fn valid_signature_is_accepted_bare_or_prefixed() {
        let body = br#"{"ref":"refs/heads/main"}"#;
        let sig = sign_hex(b"hook-secret", body);
        for s in [sig.clone(), format!("sha256={sig}"), sig.to_uppercase()] {
            let o = run(&s, body, Limits::default());
            assert_eq!(o.status, 204);
            let d = o.delivery.unwrap();
            assert_eq!(d.body_prefix, body);
            assert!(!d.truncated);
        }
    }

    #[test]
    fn every_rejection_still_answers_204() {
        let body = b"{}";
        let good = sign_hex(b"hook-secret", body);
        let cases: Vec<(Outcome, Reject)> = vec![
            (
                run(&sign_hex(b"other", body), body, Limits::default()),
                Reject::BadSignature,
            ),
            (run("zz", body, Limits::default()), Reject::BadSignature),
            (
                run(&good[..63], body, Limits::default()),
                Reject::BadSignature,
            ),
            (
                receive(
                    &HostId::new("other").unwrap(),
                    Some(&sub()),
                    &hdrs(&good),
                    &body[..],
                    Limits::default(),
                ),
                Reject::HostMismatch,
            ),
            (
                receive(
                    &HostId::new("gitea").unwrap(),
                    None,
                    &hdrs(&good),
                    &body[..],
                    Limits::default(),
                ),
                Reject::UnknownSubscription,
            ),
            (
                receive(
                    &HostId::new("gitea").unwrap(),
                    Some(&sub()),
                    &[],
                    &body[..],
                    Limits::default(),
                ),
                Reject::MissingSignature,
            ),
        ];
        for (o, want) in cases {
            assert_eq!(o.status, 204);
            assert_eq!(o.delivery.unwrap_err(), want);
        }
    }

    /// The MAC covers the full body, not just the parsed prefix: a flipped
    /// byte past `max_body` must fail verification.
    #[test]
    fn mac_covers_bytes_past_the_parse_prefix() {
        let limits = Limits {
            hard_cap: 1 << 20,
            max_body: 16,
        };
        let mut body = vec![b'a'; 4096];
        let sig = sign_hex(b"hook-secret", &body);
        let ok = run(&sig, &body, limits).delivery.unwrap();
        assert!(ok.truncated);
        assert_eq!(ok.body_prefix.len(), 16);
        body[4000] = b'b';
        assert_eq!(
            run(&sig, &body, limits).delivery.unwrap_err(),
            Reject::BadSignature
        );
    }

    #[test]
    fn oversized_bodies_are_rejected_and_the_cap_is_exact() {
        let limits = Limits {
            hard_cap: 100,
            max_body: 10,
        };
        let at = vec![b'x'; 100];
        assert!(
            run(&sign_hex(b"hook-secret", &at), &at, limits)
                .delivery
                .is_ok()
        );
        let over = vec![b'x'; 101];
        assert_eq!(
            run(&sign_hex(b"hook-secret", &over), &over, limits)
                .delivery
                .unwrap_err(),
            Reject::Oversized
        );
    }

    fn basic_sub(pw: &str) -> SubEntry {
        SubEntry {
            id: "ado-project-x".into(),
            host: HostId::new("ado").unwrap(),
            verifier: Verifier::BasicAuth {
                username: "lf-AbCdEfGh".into(),
                password: Secret::for_test(pw),
            },
        }
    }

    fn basic(user: &str, pw: &str) -> String {
        format!(
            "Basic {}",
            crate::hosts::bbdc::wire::base64(format!("{user}:{pw}").as_bytes())
        )
    }

    #[test]
    fn basic_auth_verifier() {
        let s = basic_sub("s3cret-password-0123");
        let run = |h: Option<String>, s: &SubEntry| {
            let hs: Vec<(String, String)> = h
                .map(|v| vec![("Authorization".to_string(), v)])
                .unwrap_or_default();
            receive(&s.host.clone(), Some(s), &hs, &b"{}"[..], Limits::default())
        };
        let ok = run(Some(basic("lf-AbCdEfGh", "s3cret-password-0123")), &s);
        assert_eq!(ok.status, 204);
        assert_eq!(ok.delivery.unwrap().body_prefix, b"{}");
        for (h, want) in [
            (Some(basic("lf-AbCdEfGh", "wrong")), Reject::BadSignature),
            (
                Some(basic("lf-other00", "s3cret-password-0123")),
                Reject::BadSignature,
            ),
            (
                Some(basic("lf-AbCdEfGh", "s3cret-password-01234")),
                Reject::BadSignature,
            ),
            (Some("Bearer x".into()), Reject::BadSignature),
            (Some("Basic !!!!".into()), Reject::BadSignature),
            (None, Reject::MissingSignature),
        ] {
            let o = run(h, &s);
            assert_eq!(o.status, 204);
            assert_eq!(o.delivery.unwrap_err(), want);
        }
        let empty = basic_sub("");
        assert_eq!(
            run(Some(basic("lf-AbCdEfGh", "")), &empty)
                .delivery
                .unwrap_err(),
            Reject::EmptySecret
        );
        // The hard cap holds without a MAC too.
        let big = [b'x'; 101];
        let o = receive(
            &s.host.clone(),
            Some(&s),
            &[(
                "Authorization".into(),
                basic("lf-AbCdEfGh", "s3cret-password-0123"),
            )],
            &big[..],
            Limits {
                hard_cap: 100,
                max_body: 10,
            },
        );
        assert_eq!(o.delivery.unwrap_err(), Reject::Oversized);
    }

    #[test]
    fn unbase64_round_trips() {
        for v in ["", "a", "ab", "abc", "abcd", "lf-x:p:w"] {
            let e = crate::hosts::bbdc::wire::base64(v.as_bytes());
            if v.is_empty() {
                assert_eq!(unbase64(&e), None);
            } else {
                assert_eq!(unbase64(&e).unwrap(), v.as_bytes());
            }
        }
        assert_eq!(unbase64("YQ=a"), None);
        assert_eq!(unbase64("Y==="), None);
    }

    #[test]
    fn read_errors_are_rejections() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("reset"))
            }
        }
        let s = sub();
        let o = receive(
            &s.host.clone(),
            Some(&s),
            &hdrs(&"0".repeat(64)),
            Broken,
            Limits::default(),
        );
        assert_eq!(o.delivery.unwrap_err(), Reject::ReadError);
    }

    // Standard Webhooks (GL§8.1). Vectors computed independently with
    // Python's hmac (and, for the 24-byte key, the svix reference example).
    const SW_TOKEN: &str = "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const SW_ID: &str = "msg_gl_1";
    const SW_TS: u64 = 1_764_633_600;
    const SW_BODY: &[u8] = br#"{"event_name":"push","project_id":101}"#;
    const SW_SIG: &str = "v1,mQD8J6H6oZTKzO36Pj89kHq3IaY0vvQ51i+zAeiyWoI=";

    fn sw_sub(token: &str) -> SubEntry {
        SubEntry {
            id: "gitlab:system".into(),
            host: HostId::new("gitlab").unwrap(),
            verifier: Verifier::StandardWebhooks {
                secret: Secret::for_test(token),
                tolerance: STANDARD_WEBHOOKS_TOLERANCE,
            },
        }
    }

    fn sw_hdrs(id: Option<&str>, ts: Option<&str>, sig: Option<&str>) -> Vec<(String, String)> {
        let mut h = vec![("X-Gitlab-Event".to_string(), "System Hook".to_string())];
        for (n, v) in [
            ("Webhook-Id", id),
            ("Webhook-Timestamp", ts),
            ("Webhook-Signature", sig),
        ] {
            if let Some(v) = v {
                h.push((n.into(), v.into()));
            }
        }
        h
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn sw_run(
        sub: &SubEntry,
        h: &[(String, String)],
        body: &[u8],
        now: u64,
        limits: Limits,
    ) -> Result<Delivery, Reject> {
        let o = receive_at(&sub.host.clone(), Some(sub), h, body, limits, at(now));
        assert_eq!(o.status, 204);
        o.delivery
    }

    #[test]
    fn standard_webhooks_mac_matches_reference_vectors() {
        // svix / Standard Webhooks reference example (24-byte key).
        let key = unbase64("MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw").unwrap();
        let mac = standard_webhooks_mac(
            &key,
            "msg_p5jXN8AQM9LWM0D4loKWxJek",
            "1614265330",
            br#"{"test": 2432232314}"#,
        );
        assert_eq!(
            standard_webhooks_sig(&mac),
            "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE="
        );
        let key = standard_webhooks_key(SW_TOKEN).unwrap();
        assert_eq!(key, core::array::from_fn::<u8, 32, _>(|i| i as u8));
        let mac = standard_webhooks_mac(&key, SW_ID, &SW_TS.to_string(), SW_BODY);
        assert_eq!(standard_webhooks_sig(&mac), SW_SIG);
    }

    #[test]
    fn standard_webhooks_key_must_be_whsec_and_32_bytes() {
        assert!(standard_webhooks_key(SW_TOKEN).is_some());
        for bad in [
            "",
            "whsec_",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
            "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
            "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8fIA==",
            "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
            "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh!=",
        ] {
            assert!(standard_webhooks_key(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn standard_webhooks_valid_delivery_is_accepted() {
        let s = sw_sub(SW_TOKEN);
        let ts = SW_TS.to_string();
        let d = sw_run(
            &s,
            &sw_hdrs(Some(SW_ID), Some(&ts), Some(SW_SIG)),
            SW_BODY,
            SW_TS,
            Limits::default(),
        )
        .unwrap();
        assert_eq!(d.body_prefix, SW_BODY);
        assert_eq!(d.subscription, "gitlab:system");
        assert!(!d.truncated);
        // Exactly at the tolerance either side: accepted.
        for now in [SW_TS - 300, SW_TS + 300] {
            assert!(
                sw_run(
                    &s,
                    &sw_hdrs(Some(SW_ID), Some(&ts), Some(SW_SIG)),
                    SW_BODY,
                    now,
                    Limits::default()
                )
                .is_ok()
            );
        }
    }

    #[test]
    fn standard_webhooks_rejections() {
        let s = sw_sub(SW_TOKEN);
        let ts = SW_TS.to_string();
        let other_key =
            standard_webhooks_sig(&standard_webhooks_mac(&[7u8; 32], SW_ID, &ts, SW_BODY));
        let body_only = standard_webhooks_sig(&{
            let key = standard_webhooks_key(SW_TOKEN).unwrap();
            let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(&key).unwrap();
            m.update(SW_BODY);
            m.finalize().into_bytes().into()
        });
        let many = vec![other_key.as_str(); 17].join(" ") + " " + SW_SIG;
        // Correctly signed over odd ids and timestamps: only the syntax
        // checks can reject these.
        let key = standard_webhooks_key(SW_TOKEN).unwrap();
        let signed =
            |id: &str, t: &str| standard_webhooks_sig(&standard_webhooks_mac(&key, id, t, SW_BODY));
        let plus = format!("+{ts}");
        let space = format!(" {ts}");
        let long_id = "m".repeat(257);
        type Case<'a> = (Vec<(String, String)>, &'a [u8], u64, Reject);
        let cases: Vec<Case> = vec![
            // Wrong key, MAC over the body only, tampered body.
            (
                sw_hdrs(Some(SW_ID), Some(&ts), Some(&other_key)),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some(&ts), Some(&body_only)),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some(&ts), Some(SW_SIG)),
                br#"{"event_name":"push","project_id":102}"#,
                SW_TS,
                Reject::BadSignature,
            ),
            // The id and timestamp are covered.
            (
                sw_hdrs(Some("msg_gl_2"), Some(&ts), Some(SW_SIG)),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some(&(SW_TS + 1).to_string()), Some(SW_SIG)),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            // Stale and future timestamps (a correct MAC for that timestamp).
            (
                sw_hdrs(Some(SW_ID), Some(&ts), Some(SW_SIG)),
                SW_BODY,
                SW_TS + 301,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some(&ts), Some(SW_SIG)),
                SW_BODY,
                SW_TS - 301,
                Reject::BadSignature,
            ),
            // Timestamp syntax: digits only.
            (
                sw_hdrs(Some(SW_ID), Some(&plus), Some(&signed(SW_ID, &plus))),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some(&space), Some(&signed(SW_ID, &space))),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some("99999999999999999999"), Some(SW_SIG)),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            // Id syntax.
            (
                sw_hdrs(Some(""), Some(&ts), Some(SW_SIG)),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some("a b"), Some(&ts), Some(&signed("a b", &ts))),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(&long_id), Some(&ts), Some(&signed(&long_id, &ts))),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            // Malformed signatures, other versions, too many values.
            (
                sw_hdrs(Some(SW_ID), Some(&ts), Some("v1,!!!!")),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some(&ts), Some(&SW_SIG.replace("v1,", "v2a,"))),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some(&ts), Some(&SW_SIG[3..])),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some(&ts), Some("")),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some(&ts), Some(&many)),
                SW_BODY,
                SW_TS,
                Reject::BadSignature,
            ),
            // Missing headers.
            (
                sw_hdrs(None, Some(&ts), Some(SW_SIG)),
                SW_BODY,
                SW_TS,
                Reject::MissingSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), None, Some(SW_SIG)),
                SW_BODY,
                SW_TS,
                Reject::MissingSignature,
            ),
            (
                sw_hdrs(Some(SW_ID), Some(&ts), None),
                SW_BODY,
                SW_TS,
                Reject::MissingSignature,
            ),
        ];
        for (i, (h, body, now, want)) in cases.into_iter().enumerate() {
            assert_eq!(
                sw_run(&s, &h, body, now, Limits::default()).unwrap_err(),
                want,
                "case {i}"
            );
        }
        // A malformed or short key accepts nothing, even correctly signed.
        let short = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
        let short_sig = standard_webhooks_sig(&standard_webhooks_mac(
            &unbase64("MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw").unwrap(),
            SW_ID,
            &ts,
            SW_BODY,
        ));
        for tok in ["", short, &SW_TOKEN[6..]] {
            assert_eq!(
                sw_run(
                    &sw_sub(tok),
                    &sw_hdrs(Some(SW_ID), Some(&ts), Some(&short_sig)),
                    SW_BODY,
                    SW_TS,
                    Limits::default()
                )
                .unwrap_err(),
                Reject::EmptySecret,
                "{tok:?}"
            );
        }
    }

    #[test]
    fn standard_webhooks_any_signature_may_match() {
        let s = sw_sub(SW_TOKEN);
        let ts = SW_TS.to_string();
        let other = standard_webhooks_sig(&standard_webhooks_mac(&[7u8; 32], SW_ID, &ts, SW_BODY));
        for v in [
            format!("{other} {SW_SIG}"),
            format!("{SW_SIG} {other}"),
            format!("v2a,abcd v1,!!!! {SW_SIG}"),
            format!("  {SW_SIG}  "),
        ] {
            assert!(
                sw_run(
                    &s,
                    &sw_hdrs(Some(SW_ID), Some(&ts), Some(&v)),
                    SW_BODY,
                    SW_TS,
                    Limits::default()
                )
                .is_ok(),
                "{v}"
            );
        }
    }

    #[test]
    fn standard_webhooks_body_bounds() {
        let s = sw_sub(SW_TOKEN);
        let key = standard_webhooks_key(SW_TOKEN).unwrap();
        let ts = SW_TS.to_string();
        let limits = Limits {
            hard_cap: 4096,
            max_body: 16,
        };
        let mut body = vec![b'a'; 4096];
        let sig = standard_webhooks_sig(&standard_webhooks_mac(&key, SW_ID, &ts, &body));
        let h = sw_hdrs(Some(SW_ID), Some(&ts), Some(&sig));
        let d = sw_run(&s, &h, &body, SW_TS, limits).unwrap();
        assert!(d.truncated);
        assert_eq!(d.body_prefix.len(), 16);
        // The MAC covers bytes past the parse prefix.
        body[4000] = b'b';
        assert_eq!(
            sw_run(&s, &h, &body, SW_TS, limits).unwrap_err(),
            Reject::BadSignature
        );
        // Over the hard cap: refused unread, even correctly signed.
        let over = vec![b'a'; 4097];
        let sig = standard_webhooks_sig(&standard_webhooks_mac(&key, SW_ID, &ts, &over));
        assert_eq!(
            sw_run(
                &s,
                &sw_hdrs(Some(SW_ID), Some(&ts), Some(&sig)),
                &over,
                SW_TS,
                limits
            )
            .unwrap_err(),
            Reject::Oversized
        );
    }
}

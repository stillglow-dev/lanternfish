//! The OIDC authenticator (design `deploy.md` §2.3, §2.4, §2.8 items 1–4):
//! every refusal is the same `Unauthorized` (and the operator-only reason
//! is the one the case targets, so no case passes by tripping an earlier
//! check), the key set cache fails closed, an unknown `kid` refetches at
//! most once per interval, and the https fetch (discovery, issuer match,
//! origin rule, no redirects) runs against a localhost TLS server with a
//! TEST-ONLY CA. No network beyond 127.0.0.1.

mod oidc_util;

use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use lanternfish_daemon::config::Config;
use lanternfish_daemon::oidc::jwks::{CacheConfig, HttpFetch, JwksCache, JwksFetch, JwksState};
use lanternfish_daemon::oidc::{OidcAuthenticator, Reason, Settings, b64};
use lanternfish_server::clock::ManualClock;
use lanternfish_server::principal::{AuthError, Authenticator, PrincipalKind};
use oidc_util::{FakeFetch, RSA_A, RSA_B, Signer, TlsServer, config_toml, jwks};
use serde_json::{Value, json};

const T0: u64 = 1_800_000_000;
const ISS: &str = "https://idp.example.test/realms/r";

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(
        SystemTime::UNIX_EPOCH + Duration::from_secs(T0),
    ))
}

fn cfg(extra: &str, rest: &str) -> Config {
    Config::parse(&config_toml("/tmp/lf-oidc-test", ISS, extra, rest)).unwrap()
}

fn payload() -> Value {
    json!({"iss": ISS, "aud": "lanternfish", "sub": "alice",
           "exp": T0 + 300, "iat": T0 - 10})
}

fn cache_cfg() -> CacheConfig {
    CacheConfig {
        refresh_max: Duration::from_secs(3600),
        min_refresh_interval: Duration::from_secs(60),
        max_stale: Duration::from_secs(86_400),
    }
}

struct Fx {
    clock: Arc<ManualClock>,
    fetch: Arc<FakeFetch>,
    cache: Arc<JwksCache>,
    auth: OidcAuthenticator,
}

fn fx_with(c: &Config, body: Vec<u8>) -> Fx {
    let clock = clock();
    let fetch = FakeFetch::serving(body);
    let cache = Arc::new(JwksCache::new(cache_cfg(), clock.clone(), fetch.clone()));
    let auth = OidcAuthenticator::new(
        Settings::from_config(c, c.auth.oidc.as_ref().unwrap()),
        cache.clone(),
        clock.clone(),
        None,
    );
    Fx {
        clock,
        fetch,
        cache,
        auth,
    }
}

fn refuse(a: &OidcAuthenticator, tok: &str, want: Reason, what: &str) {
    assert_eq!(a.verify(tok).unwrap_err(), want, "{what}");
    assert_eq!(
        a.authenticate_header(Some(&format!("Bearer {tok}"))),
        Err(AuthError::Unauthorized),
        "{what}"
    );
}

#[test]
fn accepts_rs256_and_es256_and_maps_principals() {
    let a = Signer::rsa(RSA_A, "a");
    let e = Signer::ec("e");
    let c = cfg(
        "",
        r#"[[principal]]
id = "oidc:ci"
kind = "service"
"#,
    );
    let f = fx_with(&c, jwks(&[&a, &e]));
    f.cache.refresh_once().unwrap();
    let p = f.auth.authenticate(&a.token(&payload())).unwrap();
    assert_eq!(p.id.as_str(), "oidc:alice");
    assert_eq!(p.kind, PrincipalKind::User);
    let mut ci = payload();
    ci["sub"] = json!("ci");
    let p = f.auth.authenticate(&e.token(&ci)).unwrap();
    assert_eq!((p.id.as_str(), p.kind), ("oidc:ci", PrincipalKind::Service));
    // at+jwt and an aud array are fine too.
    let h = json!({"alg":"RS256","kid":"a","typ":"at+jwt"}).to_string();
    let mut pl = payload();
    pl["aud"] = json!(["other", "lanternfish"]);
    assert!(f.auth.verify(&a.token_raw(&h, &pl.to_string())).is_ok());
}

#[test]
fn every_refusal_is_uniform_and_targeted() {
    let a = Signer::rsa(RSA_A, "a");
    let b = Signer::rsa(RSA_B, "b");
    let e = Signer::ec("e");
    let mut set: Value = serde_json::from_slice(&jwks(&[&a, &e])).unwrap();
    set["keys"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::from_slice(oidc_util::WEAK_JWK).unwrap());
    let c = cfg("", "");
    let f = fx_with(&c, serde_json::to_vec(&set).unwrap());
    f.cache.refresh_once().unwrap();
    let auth = &f.auth;
    let pl = payload().to_string();
    let hdr = |alg: &str, kid: &str| json!({"alg": alg, "kid": kid}).to_string();

    // alg none (empty signature is malformed, so carry one byte).
    let none = format!(
        "{}.{}.{}",
        b64::encode(hdr("none", "a").as_bytes()),
        b64::encode(pl.as_bytes()),
        b64::encode(b"x")
    );
    refuse(auth, &none, Reason::Header, "alg none");
    // HS256 keyed with the RSA public key's bytes (the confusion attack).
    let input = format!(
        "{}.{}",
        b64::encode(hdr("HS256", "a").as_bytes()),
        b64::encode(pl.as_bytes())
    );
    let k = ring::hmac::Key::new(
        ring::hmac::HMAC_SHA256,
        a.jwk()["n"].as_str().unwrap().as_bytes(),
    );
    let mac = ring::hmac::sign(&k, input.as_bytes());
    refuse(
        auth,
        &format!("{input}.{}", b64::encode(mac.as_ref())),
        Reason::Header,
        "HS256 with the public key",
    );
    // An RS256 header naming the EC key; an ES256 header naming RSA.
    refuse(
        auth,
        &a.token_raw(&hdr("RS256", "e"), &pl),
        Reason::KeyMismatch,
        "RS256 vs EC key",
    );
    refuse(
        auth,
        &e.token_raw(&hdr("ES256", "a"), &pl),
        Reason::KeyMismatch,
        "ES256 vs RSA key",
    );
    // A DER-encoded ES256 signature.
    let good = e.token(&payload());
    let (input, sig) = good.rsplit_once('.').unwrap();
    let raw = b64::decode(sig.as_bytes()).unwrap();
    let mut der = vec![0x30, 0x44, 0x02, 0x20];
    der.extend_from_slice(&raw[..32]);
    der.extend_from_slice(&[0x02, 0x20]);
    der.extend_from_slice(&raw[32..]);
    refuse(
        auth,
        &format!("{input}.{}", b64::encode(&der)),
        Reason::Signature,
        "DER ES256",
    );
    // A 1024-bit RSA key is dropped from the set at parse time.
    refuse(
        auth,
        &a.token_raw(&hdr("RS256", "weak-1024"), &pl),
        Reason::UnknownKid,
        "RSA-1024",
    );
    // crit.
    let crit = json!({"alg":"RS256","kid":"a","crit":["exp"],"exp":1}).to_string();
    refuse(auth, &a.token_raw(&crit, &pl), Reason::Header, "crit");
    // Duplicate members in header and payload.
    refuse(
        auth,
        &a.token_raw(r#"{"alg":"RS256","kid":"a","alg":"RS256"}"#, &pl),
        Reason::Header,
        "duplicate alg",
    );
    let dup_sub = pl.replacen('{', r#"{"sub":"mallory","#, 1);
    refuse(
        auth,
        &a.token_raw(&hdr("RS256", "a"), &dup_sub),
        Reason::Claims,
        "duplicate sub",
    );
    // Padding and a non-canonical base64url tail on the signature.
    let t = a.token(&payload());
    refuse(auth, &format!("{t}="), Reason::Malformed, "padding");
    let (head, sig) = t.rsplit_once('.').unwrap();
    // RSA-2048 signatures are 256 bytes: 342 symbols with a 4-bit tail.
    // Keep the last symbol's 2 data bits, set a tail bit.
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut s: Vec<u8> = sig.as_bytes().to_vec();
    let last = s.last_mut().unwrap();
    let v = alphabet.iter().position(|c| c == last).unwrap();
    *last = alphabet[(v & 0b11_0000) | 1];
    let tail = String::from_utf8(s).unwrap();
    assert!(b64::decode(tail.as_bytes()).is_none());
    refuse(
        auth,
        &format!("{head}.{tail}"),
        Reason::Malformed,
        "non-canonical tail",
    );
    // Over 16 KiB.
    let mut big = payload();
    big["pad"] = json!("x".repeat(16 * 1024));
    refuse(auth, &a.token(&big), Reason::Malformed, "16 KiB + 1");
    // Signature by another key under kid "a"; a flipped bit.
    refuse(
        auth,
        &b.token_raw(&hdr("RS256", "a"), &pl),
        Reason::Signature,
        "wrong key",
    );
    let mut flipped = b64::decode(sig.as_bytes()).unwrap();
    flipped[0] ^= 1;
    refuse(
        auth,
        &format!("{head}.{}", b64::encode(&flipped)),
        Reason::Signature,
        "flipped",
    );
    // Issuer, audience, time.
    let with = |k: &str, v: Value| {
        let mut p = payload();
        p[k] = v;
        a.token(&p)
    };
    let without = |k: &str| {
        let mut p = payload();
        p.as_object_mut().unwrap().remove(k);
        a.token(&p)
    };
    refuse(
        auth,
        &with("iss", json!(format!("{ISS}/"))),
        Reason::Claims,
        "iss trailing slash",
    );
    refuse(
        auth,
        &with("aud", json!("lanternfish-other")),
        Reason::Claims,
        "aud",
    );
    refuse(
        auth,
        &with("exp", json!(T0 - 61)),
        Reason::Expired,
        "exp past leeway",
    );
    refuse(
        auth,
        &with("nbf", json!(T0 + 61)),
        Reason::NotYetValid,
        "nbf past leeway",
    );
    refuse(auth, &without("exp"), Reason::Claims, "no exp");
    refuse(
        auth,
        &with("sub", json!("")),
        Reason::Principal,
        "empty sub",
    );
    refuse(
        auth,
        &with("sub", json!("al ice")),
        Reason::Principal,
        "sub with whitespace",
    );
    // Unknown kid.
    let x = Signer::ec("x");
    refuse(
        auth,
        &x.token(&payload()),
        Reason::UnknownKid,
        "unknown kid",
    );
    // Missing header, other schemes.
    for h in [None, Some("Basic abc"), Some("Bearer"), Some("Bearer  x")] {
        assert_eq!(auth.authenticate_header(h), Err(AuthError::Unauthorized));
    }
    // A failure counter per reason, and nothing accepted.
    let n: u64 = auth.counters.failures().iter().map(|(_, n)| n).sum();
    assert!(n >= 20, "{n}");
}

#[test]
fn require_claims_and_service_principals() {
    let a = Signer::rsa(RSA_A, "a");
    let c = cfg(
        r#"require_claims = { groups = { contains = "lf-users" }, tenant = "t1" }"#,
        "",
    );
    let f = fx_with(&c, jwks(&[&a]));
    f.cache.refresh_once().unwrap();
    refuse(
        &f.auth,
        &a.token(&payload()),
        Reason::Claims,
        "require_claims unmet",
    );
    let mut p = payload();
    p["groups"] = json!(["lf-users"]);
    p["tenant"] = json!("t1");
    assert!(f.auth.verify(&a.token(&p)).is_ok());
}

/// The token names keys by URL (`jku`, `x5u`): never contacted, never used.
#[test]
fn keys_named_by_the_token_are_never_fetched() {
    let a = Signer::rsa(RSA_A, "a");
    let attacker = Signer::ec("evil");
    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let url = format!("https://{}/jwks", trap.local_addr().unwrap());
    let c = cfg("", "");
    let f = fx_with(&c, jwks(&[&a]));
    f.cache.refresh_once().unwrap();
    let h = json!({"alg":"ES256","kid":"evil","jku": url, "x5u": url, "jwk": attacker.jwk()})
        .to_string();
    refuse(
        &f.auth,
        &attacker.token_raw(&h, &payload().to_string()),
        Reason::UnknownKid,
        "jku",
    );
    // A legitimate token carrying a jku still verifies against the cached key.
    let h = json!({"alg":"RS256","kid":"a","jku": url}).to_string();
    assert!(
        f.auth
            .verify(&a.token_raw(&h, &payload().to_string()))
            .is_ok()
    );
    std::thread::sleep(Duration::from_millis(50));
    assert!(trap.accept().is_err(), "the jku server was contacted");
}

#[test]
fn never_fetched_and_stale_key_sets_refuse_everything() {
    let a = Signer::rsa(RSA_A, "a");
    let c = cfg("", "");
    let f = fx_with(&c, jwks(&[&a]));
    let tok = a.token(&payload());
    // Before the first fetch.
    refuse(&f.auth, &tok, Reason::JwksNeverFetched, "never fetched");
    assert_eq!(f.cache.status().0, JwksState::NeverFetched);
    f.cache.refresh_once().unwrap();
    assert!(f.auth.verify(&tok).is_ok());
    // The IdP goes away: the old set serves until it is too old.
    f.fetch.set(None);
    f.clock.advance(Duration::from_secs(3600));
    assert!(f.cache.refresh_once().is_err());
    let mut p = payload();
    p["exp"] = json!(T0 + 90_000);
    p["iat"] = json!(T0 + 3600);
    let long = a.token(&p);
    assert!(f.auth.verify(&long).is_ok());
    f.clock.advance(Duration::from_secs(86_400 - 3600 + 1));
    refuse(&f.auth, &long, Reason::JwksStale, "stale");
    assert_eq!(f.cache.status().0, JwksState::Stale);
    // A set with a private member is refused as a whole; the stale set
    // stays refused (no fallback).
    let mut bad: Value = serde_json::from_slice(&jwks(&[&a])).unwrap();
    bad["keys"][0]["d"] = json!("AAAA");
    f.fetch.set(Some(serde_json::to_vec(&bad).unwrap()));
    assert_eq!(f.cache.refresh_once(), Err("private_member"));
    refuse(&f.auth, &long, Reason::JwksStale, "still stale");
    // Recovery.
    f.fetch.set(Some(jwks(&[&a])));
    f.cache.refresh_once().unwrap();
    assert!(f.auth.verify(&long).is_ok());
}

#[test]
fn rotation_replaces_the_set() {
    let a = Signer::rsa(RSA_A, "a");
    let b = Signer::rsa(RSA_B, "b");
    let c = cfg("", "");
    let f = fx_with(&c, jwks(&[&a]));
    f.cache.refresh_once().unwrap();
    let (ta, tb) = (a.token(&payload()), b.token(&payload()));
    assert!(f.auth.verify(&ta).is_ok());
    refuse(&f.auth, &tb, Reason::UnknownKid, "b before rotation");
    // Overlap: both keys published.
    f.fetch.set(Some(jwks(&[&a, &b])));
    f.cache.refresh_once().unwrap();
    assert!(f.auth.verify(&ta).is_ok() && f.auth.verify(&tb).is_ok());
    // a removed: refused at once after the refresh.
    f.fetch.set(Some(jwks(&[&b])));
    f.cache.refresh_once().unwrap();
    refuse(&f.auth, &ta, Reason::UnknownKid, "a after removal");
    assert!(f.auth.verify(&tb).is_ok());
}

/// An unknown kid wakes the refresher at most once per interval under a
/// burst, and the request path never fetches.
#[test]
fn unknown_kid_refetch_is_rate_limited() {
    let a = Signer::rsa(RSA_A, "a");
    let x = Signer::ec("x");
    let c = cfg("", "");
    let f = fx_with(&c, jwks(&[&a]));
    f.cache.refresh_once().unwrap();
    assert!(!f.cache.due());
    let calls = f.fetch.calls();
    let tx = x.token(&payload());
    for _ in 0..1000 {
        assert_eq!(f.auth.authenticate(&tx), Err(AuthError::Unauthorized));
    }
    assert_eq!(f.fetch.calls(), calls, "the request path fetched");
    let early = || {
        f.cache
            .counters
            .early_refreshes
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    assert_eq!(early(), 1);
    assert!(f.cache.due());
    f.cache.refresh_once().unwrap();
    assert!(!f.cache.due());
    f.clock.advance(Duration::from_secs(59));
    for _ in 0..1000 {
        let _ = f.auth.authenticate(&tx);
    }
    assert_eq!(early(), 1, "a second early refresh inside the interval");
    assert!(!f.cache.due());
    f.clock.advance(Duration::from_secs(2));
    for _ in 0..1000 {
        let _ = f.auth.authenticate(&tx);
    }
    assert_eq!(early(), 2);
    // The new key appears on the next refresh.
    f.fetch.set(Some(jwks(&[&a, &x])));
    f.cache.refresh_once().unwrap();
    assert!(f.auth.verify(&tx).is_ok());
}

/// The refresher thread: a failed first fetch retries with backoff and
/// the set appears once the source answers.
#[test]
fn refresher_thread_retries_and_publishes() {
    let a = Signer::rsa(RSA_A, "a");
    let fetch = Arc::new(FakeFetch::default());
    let cache = Arc::new(JwksCache::new(
        cache_cfg(),
        Arc::new(lanternfish_server::clock::SystemClock),
        fetch.clone(),
    ));
    let h = lanternfish_daemon::oidc::jwks::spawn(cache.clone(), Box::new(|_| {})).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while fetch.calls() == 0 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(cache.status().0, JwksState::NeverFetched);
    fetch.set(Some(jwks(&[&a])));
    // The first retry is 5 s out [T]; an unknown kid asks for it now.
    assert!(cache.unknown_kid());
    while cache.status().0 != JwksState::Ok {
        assert!(std::time::Instant::now() < deadline + Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    cache.stop();
    h.join().unwrap();
}

// ------------------------------------------------------------- https fetch

fn https_fetch(srv: &TlsServer, issuer: &str, jwks_uri: Option<String>, cross: bool) -> HttpFetch {
    let _ = srv;
    HttpFetch::new(
        issuer.to_string(),
        jwks_uri,
        cross,
        Some(oidc_util::CA_PEM.to_vec()),
    )
}

#[test]
fn https_discovery_issuer_match_origin_and_redirects() {
    let a = Signer::rsa(RSA_A, "a");
    let srv = TlsServer::start();
    let iss = format!("{}/realms/r", srv.origin());
    let certs = format!("{}/realms/r/certs", srv.origin());
    srv.route(
        "/realms/r/.well-known/openid-configuration",
        200,
        &[],
        json!({"issuer": iss, "jwks_uri": certs})
            .to_string()
            .into_bytes(),
    );
    srv.route(
        "/realms/r/certs",
        200,
        &[("Cache-Control", "max-age=900")],
        jwks(&[&a]),
    );

    // Discovery, then the key set.
    let f = https_fetch(&srv, &iss, None, false).fetch().unwrap();
    assert_eq!(f.max_age, Some(900));
    assert_eq!(
        lanternfish_daemon::oidc::jwks::parse_set(&f.body)
            .unwrap()
            .len(),
        1
    );
    assert!(
        srv.seen()
            .iter()
            .any(|p| p.ends_with("openid-configuration"))
    );

    // The discovery document names another issuer.
    srv.route(
        "/realms/x/.well-known/openid-configuration",
        200,
        &[],
        json!({"issuer": format!("{iss}/"), "jwks_uri": certs})
            .to_string()
            .into_bytes(),
    );
    let other = format!("{}/realms/x", srv.origin());
    assert_eq!(
        https_fetch(&srv, &other, None, false).fetch().unwrap_err(),
        "discovery_issuer_mismatch"
    );
    // A jwks_uri on another origin ("localhost" is not "127.0.0.1").
    let port = srv.addr.rsplit(':').next().unwrap();
    let cross = format!("https://localhost:{port}/realms/r/certs");
    assert_eq!(
        https_fetch(&srv, &iss, Some(cross.clone()), false)
            .fetch()
            .unwrap_err(),
        "jwks_uri_cross_origin"
    );
    assert!(https_fetch(&srv, &iss, Some(cross), true).fetch().is_ok());
    // Plain http is never used.
    let http = format!("http://{}/realms/r/certs", srv.addr);
    assert_eq!(
        https_fetch(&srv, &iss, Some(http), false)
            .fetch()
            .unwrap_err(),
        "jwks_uri_not_https"
    );
    // A redirect is refused, not followed.
    srv.route(
        "/realms/r/moved",
        302,
        &[("Location", "/realms/r/certs")],
        vec![],
    );
    let moved = format!("{}/realms/r/moved", srv.origin());
    assert!(https_fetch(&srv, &iss, Some(moved), false).fetch().is_err());
    // Without the test CA the server is not trusted.
    assert!(
        HttpFetch::new(iss.clone(), Some(certs.clone()), false, None)
            .fetch()
            .is_err()
    );
}

/// The whole layer over https: the refresher fetches through discovery
/// and tokens verify; the key set server going away keeps the old set.
#[test]
fn oidc_layer_over_localhost_tls() {
    let a = Signer::rsa(RSA_A, "a");
    let srv = TlsServer::start();
    let iss = format!("{}/realms/r", srv.origin());
    srv.route(
        "/realms/r/.well-known/openid-configuration",
        200,
        &[],
        json!({"issuer": iss, "jwks_uri": format!("{iss}/certs")})
            .to_string()
            .into_bytes(),
    );
    srv.route("/realms/r/certs", 200, &[], jwks(&[&a]));
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, oidc_util::CA_PEM).unwrap();
    let text = config_toml(
        &dir.path().join("data").display().to_string(),
        &iss,
        &format!("ca_file = \"{}\"", ca.display()),
        "",
    );
    let c = Config::parse(&text).unwrap();
    c.validate().unwrap();
    let mut o =
        lanternfish_daemon::oidc::Oidc::start(&c, Arc::new(lanternfish_server::clock::SystemClock))
            .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while o.cache.status().0 != JwksState::Ok {
        assert!(std::time::Instant::now() < deadline, "no key set over TLS");
        std::thread::sleep(Duration::from_millis(20));
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let tok = a.token(&json!({"iss": iss, "aud": "lanternfish", "sub": "alice",
                               "exp": now + 300, "iat": now}));
    assert_eq!(o.auth.authenticate(&tok).unwrap().id.as_str(), "oidc:alice");
    o.stop();
}

// ------------------------------------------------------------- check-config

#[test]
fn check_config_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().display().to_string();
    let check = |iss: &str, extra: &str, rest: &str| {
        Config::parse(&config_toml(&data, iss, extra, rest))
            .and_then(|c| c.validate())
            .map_err(|e| format!("{e:#}"))
    };
    assert!(check(ISS, "", "").is_ok());
    assert!(check(ISS, r#"principal_claim = "oid""#, "").is_ok());
    assert!(check(ISS, r#"resource = "https://search.example.test/mcp""#, "").is_ok());
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            ISS,
            r#"resource = "http://search.example.test/mcp""#,
            "",
            "auth.oidc.resource",
        ),
        (
            ISS,
            r#"resource = "https://search.example.test/mcp?x=1""#,
            "",
            "auth.oidc.resource",
        ),
        (
            ISS,
            r#"resource = "https://user@search.example.test/mcp""#,
            "",
            "auth.oidc.resource",
        ),
        ("http://idp.example.test/r", "", "", "issuer"),
        (ISS, r#"algorithms = ["HS256"]"#, "", "RS256 and ES256 only"),
        (ISS, r#"algorithms = ["none"]"#, "", "RS256 and ES256 only"),
        (
            ISS,
            r#"algorithms = []"#,
            "",
            "algorithms must not be empty",
        ),
        (ISS, r#"leeway_s = 301"#, "", "leeway_s"),
        (
            ISS,
            r#"jwks_uri = "http://idp.example.test/certs""#,
            "",
            "jwks_uri",
        ),
        (
            ISS,
            r#"jwks_uri = "https://keys.example.test/certs""#,
            "",
            "another origin",
        ),
        (
            ISS,
            r#"link_claims = { ga = { claim = "email" } }"#,
            "",
            "user-editable",
        ),
        (
            ISS,
            r#"link_claims = { ga = { claim = "preferred_username" } }"#,
            "",
            "user-editable",
        ),
        (
            ISS,
            r#"link_claims = { ga = { claim = "gitea_id", form = "username" } }"#,
            "",
            "form",
        ),
        (
            ISS,
            r#"link_claims = { nope = { claim = "gitea_id" } }"#,
            "",
            "unknown host",
        ),
        (ISS, r#"principal_claim = "email""#, "", "principal_claim"),
        (
            ISS,
            r#"principal_claim = "preferred_username""#,
            "",
            "principal_claim",
        ),
        (ISS, r#"principal_claim = "name""#, "", "principal_claim"),
        (ISS, r#"principal_claim = "upn""#, "", "principal_claim"),
        (
            ISS,
            r#"principal_claim = "unique_name""#,
            "",
            "principal_claim",
        ),
        (ISS, r#"principal_claim = """#, "", "principal_claim"),
        (ISS, r#"ca_mode = "system+file""#, "", "unknown field"),
        (
            ISS,
            "",
            "[[principal]]\nid = \"alice\"\n",
            "principal_prefix",
        ),
    ];
    for (iss, extra, rest, want) in cases {
        let e = check(iss, extra, rest).expect_err(extra);
        assert!(e.contains(want), "{extra} {rest}: {e}");
    }
    // An empty prefix, static tokens alongside, and a network listener.
    let t = config_toml(&data, ISS, "", "")
        .replace("principal_prefix = \"oidc:\"", "principal_prefix = \"\"");
    assert!(Config::parse(&t).unwrap().validate().is_err());
    let t = config_toml(&data, ISS, "", "")
        .replace("mode = \"oidc\"", "mode = \"oidc\"\nstatic_tokens = \"/x\"");
    assert!(Config::parse(&t).unwrap().validate().is_err());
    let t = config_toml(&data, ISS, "", "")
        .replace("listen = \"127.0.0.1:0\"", "listen = \"0.0.0.0:0\"");
    let e = format!("{:#}", Config::parse(&t).unwrap().validate().unwrap_err());
    assert!(e.contains("loopback"), "{e}");
    // With a declared TLS proxy (or in-process TLS) the refusal is lifted
    // (threat model G1): the transport rule, not the auth mode, decides.
    let proxied = |extra: &str, rest: &str, hosts: &str| {
        config_toml(&data, ISS, extra, rest).replace(
            "listen = \"127.0.0.1:0\"",
            &format!(
                "listen = \"10.1.2.3:0\"\ntransport = \"tls_proxy\"\n\
                 trusted_proxy_note = \"envoy sidecar\"\n{hosts}"
            ),
        )
    };
    // R128 (review M2): without allowed_hosts the proxied listener is a
    // warning, never a refusal, and the warning prints the line to add:
    // from serve.ui.public_url, else from auth.oidc.resource, else an
    // example (config_identity::tls_transports_without_allowed_hosts_warn).
    let host_warning = |extra: &str, rest: &str, hosts: &str| {
        let c = Config::parse(&proxied(extra, rest, hosts)).unwrap();
        c.validate().unwrap();
        c.warnings()
            .into_iter()
            .filter(|w| w.contains("serve.allowed_hosts"))
            .collect::<Vec<_>>()
    };
    let named = "allowed_hosts = [\"search.example.test\"]";
    assert!(host_warning("", "", named).is_empty());
    let w = host_warning("", "", "");
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(
        w[0].contains("allowed_hosts = [\"search.example.com\"]"),
        "{w:?}"
    );
    let resource = "resource = \"https://api.example.test/mcp\"\nprincipal_claim = \"oid\"";
    let w = host_warning(resource, "", "");
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(
        w[0].contains("allowed_hosts = [\"api.example.test\"]"),
        "{w:?}"
    );
    let ui_off = "[serve.ui]\nenabled = false\npublic_url = \"https://ui.example.test:8443\"\n";
    let w = host_warning(resource, ui_off, "");
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(
        w[0].contains("allowed_hosts = [\"ui.example.test:8443\"]"),
        "{w:?}"
    );
    // A valid link claim, and the audience == azp warning.
    let ok = config_toml(
        &data,
        ISS,
        "link_claims = { ga = { claim = \"gitea_id\" } }\nazp_allowlist = [\"lanternfish\"]",
        "[[principal]]\nid = \"oidc:alice\"\n",
    );
    let c = Config::parse(&ok).unwrap();
    c.validate().unwrap();
    // (The other one is the absent `resource`, tested above.)
    let w = c.warnings();
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(w.iter().any(|w| w.contains("azp_allowlist")), "{w:?}");
    // Unused key material check: the fetch trait is object safe.
    let _: Option<&dyn JwksFetch> = None;
}

/// Review M1 (perm-freshness): link claims are ordered by `iat`, so with
/// `link_claims` configured a token without `iat` is refused (`claims`);
/// RFC 9068 access tokens and OIDC ID tokens always carry it. Without link
/// claims nothing is ordered and such a token is accepted as before.
#[test]
fn a_token_without_iat_is_refused_when_link_claims_are_configured() {
    let a = Signer::rsa(RSA_A, "a");
    let mut no_iat = payload();
    no_iat.as_object_mut().unwrap().remove("iat");
    let plain = fx_with(&cfg("", ""), jwks(&[&a]));
    plain.cache.refresh_once().unwrap();
    assert!(plain.auth.verify(&a.token(&no_iat)).is_ok());
    let linked = fx_with(
        &cfg("link_claims = { ga = { claim = \"gitea_id\" } }", ""),
        jwks(&[&a]),
    );
    linked.cache.refresh_once().unwrap();
    refuse(
        &linked.auth,
        &a.token(&no_iat),
        Reason::Claims,
        "no iat with link claims",
    );
    assert!(linked.auth.verify(&a.token(&payload())).is_ok());
}

/// D54 item 5: `check-config` warns, and never refuses, about
/// `auth.oidc.resource`: absent in OIDC mode; different from the
/// audience; on another host than `serve.ui.public_url`.
#[test]
fn check_config_resource_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().display().to_string();
    let secret = dir.path().join("ui.secret");
    std::fs::write(&secret, "s\n").unwrap();
    let ui = |public_url: &str, enabled: bool| {
        format!(
            "[serve.ui]\nenabled = {enabled}\npublic_url = \"{public_url}\"\n\
             [serve.ui.oidc]\nclient_id = \"lf-ui\"\nscopes = [\"api://lf/search\"]\n"
        )
    };
    let warnings = |extra: &str, rest: &str| {
        let c = Config::parse(&config_toml(&data, ISS, extra, rest)).unwrap();
        c.validate().unwrap();
        c.warnings()
            .into_iter()
            .filter(|w| w.contains("auth.oidc.resource"))
            .collect::<Vec<_>>()
    };
    let res = |r: &str| format!("resource = \"{r}\"\nprincipal_claim = \"oid\"");

    // Absent: one warning, and it is not a refusal.
    let w = warnings(r#"principal_claim = "oid""#, "");
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("without auth.oidc.resource"), "{w:?}");

    // Equal to the audience (a URL audience): nothing at all.
    let same = "https://search.example.test/mcp";
    let w = Config::parse(&config_toml(
        &data,
        ISS,
        &format!("resource = \"{same}\"\nprincipal_claim = \"oid\""),
        "",
    ))
    .unwrap();
    assert!(w.validate().is_ok());
    // The fixture's audience is `lanternfish`: a URL resource differs from it.
    let w = warnings(&res(same), "");
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("differs from auth.oidc.audience"), "{w:?}");
    assert!(w[0].contains("lanternfish"), "{w:?}");

    // Tokens use exact audience identifiers, including a trailing slash.
    let c = |aud: &str, resource: &str| {
        let t = config_toml(&data, ISS, &res(resource), "").replace(
            "audience = \"lanternfish\"",
            &format!("audience = \"{aud}\""),
        );
        let c = Config::parse(&t).unwrap();
        c.validate().unwrap();
        c.warnings()
            .into_iter()
            .filter(|w| w.contains("auth.oidc.resource"))
            .collect::<Vec<_>>()
    };
    assert!(c(same, same).is_empty());
    assert_eq!(c(&format!("{same}/"), same).len(), 1);
    assert_eq!(c(same, &format!("{same}/")).len(), 1);
    assert_eq!(c("api://lf", same).len(), 1);

    // Host of serve.ui.public_url: compared only with the UI enabled.
    let aud_match = |public: &str, enabled: bool| {
        let t = config_toml(&data, ISS, &res(same), &ui(public, enabled)).replace(
            "audience = \"lanternfish\"",
            &format!("audience = \"{same}\""),
        );
        let c = Config::parse(&t).unwrap();
        c.validate().unwrap();
        c.warnings()
            .into_iter()
            .filter(|w| w.contains("auth.oidc.resource"))
            .collect::<Vec<_>>()
    };
    assert!(aud_match("https://search.example.test", true).is_empty());
    assert!(aud_match("https://SEARCH.example.test:443", true).is_empty());
    let w = aud_match("https://ui.example.test", true);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("serve.ui.public_url"), "{w:?}");
    assert_eq!(aud_match("https://search.example.test:8443", true).len(), 1);
    assert!(aud_match("https://ui.example.test", false).is_empty());
}

// ------------------------------------------------- whoami (R124 slice 2)

/// `GET /v1/whoami` with `tok`, on the not-ready router over `auth`: the
/// status and the JSON body.
fn whoami_over_http(auth: Arc<dyn Authenticator>, tok: &str) -> (u16, Value) {
    use std::io::{Read, Write};
    let app = lanternfish_server::http::not_ready_router(
        lanternfish_server::toolset::Toolset::default(),
        auth,
        &lanternfish_server::http::HttpConfig::default(),
    );
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    let mut c = std::net::TcpStream::connect(addr).unwrap();
    write!(
        c,
        "GET /v1/whoami HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Authorization: Bearer {tok}\r\n\r\n"
    )
    .unwrap();
    let mut out = Vec::new();
    c.read_to_end(&mut out).unwrap();
    let end = out.windows(4).position(|x| x == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(out[..end].to_vec()).unwrap();
    let status: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
    let body = serde_json::from_slice(&out[end + 4..]).unwrap_or(Value::Null);
    (status, body)
}

/// R124 §3.1 (re-review R-M1): `GET /v1/whoami` answers only the caller's
/// own id, kind and expiry, in the same shape under OIDC as under static
/// tokens (an OIDC principal has no enrolled expiry: `null`). The access
/// token's own expiry is `token_expires_at`: its validated `exp`, in unix
/// ms (not widened by the leeway); `null` for a static token.
#[test]
fn whoami_returns_only_own_id_kind_expiry() {
    let a = Signer::rsa(RSA_A, "a");
    let c = cfg("", "");
    let f = fx_with(&c, jwks(&[&a]));
    f.cache.refresh_once().unwrap();
    // A clock at the token's time: the server reads it through the
    // authenticator only.
    let oidc: Arc<dyn Authenticator> = Arc::new(f.auth);
    let (status, v) = whoami_over_http(oidc.clone(), &a.token(&payload()));
    assert_eq!(status, 200);
    assert_eq!(
        v,
        json!({"principal": "oidc:alice", "kind": "user", "expires_at": null,
               "token_expires_at": (T0 + 300) * 1000})
    );
    let mut other = payload();
    other["sub"] = json!("bob");
    let (_, v) = whoami_over_http(oidc.clone(), &a.token(&other));
    assert_eq!(v["principal"], "oidc:bob");
    // Each token's own: not the principal's, not the first token's.
    let mut later = payload();
    later["exp"] = json!(T0 + 120);
    let (_, v) = whoami_over_http(oidc.clone(), &a.token(&later));
    assert_eq!(v["token_expires_at"], json!((T0 + 120) * 1000));
    // Refused like any route.
    assert_eq!(whoami_over_http(oidc, "garbage").0, 401);
    // The static shape has the same keys.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("tokens.json");
    std::fs::write(
        &p,
        format!(
            r#"{{"tokens":[{{"blake3":"{}","principal":{{"id":"carol"}}}}]}}"#,
            lanternfish_server::principal::token_hash_hex("cfgtok")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let st: Arc<dyn Authenticator> =
        Arc::new(lanternfish_daemon::config::load_static_tokens(&p).unwrap());
    let (status, s) = whoami_over_http(st, "cfgtok");
    assert_eq!(status, 200);
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&s), keys(&v));
    assert_eq!(
        s,
        json!({"principal": "carol", "kind": "user", "expires_at": null,
               "token_expires_at": null})
    );
}

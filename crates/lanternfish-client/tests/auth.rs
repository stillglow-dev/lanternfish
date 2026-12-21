//! Tokens and `lfrg login` (design §3): the token sources and their
//! order, the 0600 rule, the device grant (RFC 8628) and authorization
//! code with PKCE on loopback (RFC 7636, RFC 8252) against a scripted
//! identity provider, RFC 9728 discovery from the server's own 401, one
//! refresh on a 401, and no token in any output.

mod support;

use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use lanternfish_client::auth::s256;
use lanternfish_client::transport::{HttpTransport, Reply, Transport, TransportError};
use serde_json::{Value, json};
use support::*;

/// One request: method, URL, body, headers.
type Seen = (String, String, String, Vec<(String, String)>);

/// A scripted peer: `(method, url prefix) -> reply`, in order; records
/// every request.
#[derive(Debug, Default)]
struct Idp {
    script: Mutex<Vec<(String, String, Reply)>>,
    seen: Mutex<Vec<Seen>>,
}

impl Idp {
    fn push(&self, method: &str, url: &str, status: u16, headers: Vec<(&str, &str)>, body: Value) {
        self.script.lock().unwrap().push((
            method.into(),
            url.into(),
            Reply {
                status,
                headers: headers
                    .into_iter()
                    .map(|(a, b)| (a.into(), b.into()))
                    .collect(),
                body: body.to_string().into_bytes(),
            },
        ));
    }
}

impl Idp {
    /// A reply whose body is these raw bytes (not JSON).
    fn push_raw(&self, method: &str, url: &str, status: u16, body: &str) {
        self.script.lock().unwrap().push((
            method.into(),
            url.into(),
            Reply {
                status,
                headers: vec![("content-type".into(), "text/html".into())],
                body: body.as_bytes().to_vec(),
            },
        ));
    }
}

impl Transport for Idp {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        self.seen.lock().unwrap().push((
            method.into(),
            url.into(),
            body.map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default(),
            headers
                .iter()
                .map(|(a, b)| (a.to_string(), b.clone()))
                .collect(),
        ));
        let mut s = self.script.lock().unwrap();
        assert!(!s.is_empty(), "unscripted request {method} {url}");
        let (m, u, r) = s.remove(0);
        assert_eq!(
            (m.as_str(), true),
            (method, url.starts_with(&u)),
            "{method} {url}"
        );
        Ok(r)
    }
}

const SERVER: &str = "https://search.example.test";
const ISSUER: &str = "https://idp.example.test/realms/r";

fn mem(dir: &std::path::Path, idp: Option<Arc<Idp>>) -> Mem {
    let mut sys = Mem::default();
    sys.env.insert(
        "XDG_CONFIG_HOME".into(),
        config_home(dir).display().to_string(),
    );
    sys.env.insert("LANTERNFISH_SERVER".into(), SERVER.into());
    if let Some(i) = idp {
        sys.fake = Some(i);
    }
    sys
}

fn discovery(idp: &Idp) {
    discovery_with(
        idp,
        json!({
            "issuer": ISSUER,
            "device_authorization_endpoint": format!("{ISSUER}/device"),
            "authorization_endpoint": format!("{ISSUER}/auth"),
            "token_endpoint": format!("{ISSUER}/token"),
        }),
    );
}

/// The 401, the RFC 9728 document naming ISSUER, then `oc` as ISSUER's
/// openid-configuration.
fn discovery_with(idp: &Idp, oc: Value) {
    idp.push(
        "POST",
        &format!("{SERVER}/v1/tools/search_code"),
        401,
        vec![(
            "www-authenticate",
            "Bearer resource_metadata=\"https://search.example.test/.well-known/oauth-protected-resource/mcp\"",
        )],
        json!({}),
    );
    idp.push(
        "GET",
        "https://search.example.test/.well-known/oauth-protected-resource/mcp",
        200,
        vec![],
        json!({"resource": "https://search.example.test/mcp", "authorization_servers": [ISSUER]}),
    );
    idp.push(
        "GET",
        &format!("{ISSUER}/.well-known/openid-configuration"),
        200,
        vec![],
        oc,
    );
}

fn saved(dir: &std::path::Path) -> (Value, u32) {
    let p = dir.join("config/lanternfish/token.json");
    let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
    (
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap(),
        mode,
    )
}

#[test]
fn device_grant_with_discovery_saves_a_0600_token() {
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push(
        "POST",
        &format!("{ISSUER}/device"),
        200,
        vec![],
        json!({"device_code": "DC", "user_code": "ABCD-\u{1b}[31mEFGH", "verification_uri": "https://idp.example.test/activate",
               "expires_in": 600, "interval": 5}),
    );
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        400,
        vec![],
        json!({"error": "authorization_pending"}),
    );
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        400,
        vec![],
        json!({"error": "slow_down"}),
    );
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT-SECRET", "refresh_token": "RT-SECRET", "expires_in": 300}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let r = lfrg_with(&mut sys, &["login", "--client-id", "lfrg-cli"]);
    assert_eq!(r.code, 0, "{}", r.err());
    // The user code is IdP text: escaped.
    assert!(
        r.err().contains(
            "open https://idp.example.test/activate and enter the code ABCD-\\x1b[31mEFGH"
        ),
        "{}",
        r.err()
    );
    assert!(
        !r.err().contains("SECRET") && r.out.is_empty(),
        "{}",
        r.err()
    );
    assert_eq!(sys.sleeps, [5, 5, 10].map(std::time::Duration::from_secs));
    let (v, mode) = saved(dir.path());
    assert_eq!(mode, 0o600);
    let s = &v["servers"][SERVER];
    assert_eq!(s["access_token"], "AT-SECRET");
    assert_eq!(s["refresh_token"], "RT-SECRET");
    assert_eq!(s["client_id"], "lfrg-cli");
    assert_eq!(s["token_endpoint"], format!("{ISSUER}/token"));
    let seen = idp.seen.lock().unwrap();
    assert_eq!(seen[3].2, "client_id=lfrg-cli&scope=openid");
    assert_eq!(
        seen[4].2,
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&device_code=DC&client_id=lfrg-cli"
    );
    // The token-less probe carried no Authorization header.
    assert!(seen[0].3.iter().all(|(k, _)| k != "authorization"));
}

/// R124 L-2: `lfrg whoami` with a saved sign-in refreshes once on a 401,
/// like a search, before it blames the sign-in.
#[test]
fn whoami_refreshes_a_saved_sign_in_once_on_a_401() {
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT1", "refresh_token": "RT1"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    assert_eq!(lfrg_with(&mut sys, &["login", "--client-id", "c"]).code, 0);
    idp.push(
        "GET",
        &format!("{SERVER}/v1/whoami"),
        401,
        vec![],
        json!({}),
    );
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT2"}),
    );
    idp.push(
        "GET",
        &format!("{SERVER}/v1/whoami"),
        200,
        vec![],
        json!({"principal": "eval:jane", "kind": "user", "expires_at": null}),
    );
    let r = lfrg_with(&mut sys, &["whoami"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(r.out().contains("principal: eval:jane"), "{}", r.out());
    let seen = idp.seen.lock().unwrap();
    let n = seen.len();
    let auth = |i: usize| {
        seen[i]
            .3
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.clone())
    };
    assert_eq!(auth(n - 3).as_deref(), Some("Bearer AT1"));
    assert_eq!(
        seen[n - 2].2,
        "grant_type=refresh_token&refresh_token=RT1&client_id=c"
    );
    assert_eq!(auth(n - 1).as_deref(), Some("Bearer AT2"));
}

/// `lfrg whoami` with a saved sign-in: the access token's own expiry
/// (the server's `token_expires_at`, from the validated `exp`), and that
/// lfrg renews it when it holds a refresh token; without one, how to sign
/// in again. Never "never" for a token that expires.
#[test]
fn whoami_shows_a_saved_sign_ins_expiry_and_renewal() {
    let who = json!({"principal": "oidc:alice", "kind": "user", "expires_at": null,
                     "token_expires_at": 1_799_712_300_000u64});
    let dir = tmp();
    let (mut sys, idp) = saved_login(dir.path());
    idp.push(
        "GET",
        &format!("{SERVER}/v1/whoami"),
        200,
        vec![],
        who.clone(),
    );
    let r = lfrg_with(&mut sys, &["whoami"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(
        r.out(),
        format!(
            "server: {SERVER}\nprincipal: oidc:alice (user)\n\
             expires: 2027-01-12T00:05:00Z (renewed automatically)\n"
        )
    );
    assert_eq!(r.err(), "");

    // A sign-in without a refresh token.
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT1"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    assert_eq!(lfrg_with(&mut sys, &["login", "--client-id", "c"]).code, 0);
    idp.push("GET", &format!("{SERVER}/v1/whoami"), 200, vec![], who);
    let r = lfrg_with(&mut sys, &["whoami"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(
        r.out(),
        format!(
            "server: {SERVER}\nprincipal: oidc:alice (user)\n\
             expires: 2027-01-12T00:05:00Z (then run `lfrg login` again)\n"
        )
    );
}

/// The search footer of a saved sign-in names the access token's expiry
/// as `lfrg whoami` does, from what lfrg already holds (the login's
/// `expires_in`), without asking the server: no `/v1/whoami` request.
/// A sign-in that gave no expiry leaves the footer as it was.
#[test]
fn footer_shows_a_saved_sign_ins_expiry_without_a_request() {
    let search = || json!({"complete": true, "skipped": [], "results": [], "generation": "g", "snapshot": "s"});
    for (token_reply, then) in [
        (
            json!({"access_token": "AT1", "refresh_token": "RT1", "expires_in": 300}),
            Some("(renewed automatically)"),
        ),
        (
            json!({"access_token": "AT1", "expires_in": 300}),
            Some("(then run `lfrg login` again)"),
        ),
        (json!({"access_token": "AT1", "refresh_token": "RT1"}), None),
    ] {
        let dir = tmp();
        let idp = Arc::new(Idp::default());
        discovery(&idp);
        idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
            json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
        idp.push("POST", &format!("{ISSUER}/token"), 200, vec![], token_reply);
        let mut sys = mem(dir.path(), Some(idp.clone()));
        assert_eq!(lfrg_with(&mut sys, &["login", "--client-id", "c"]).code, 0);
        let before = idp.seen.lock().unwrap().len();
        idp.push(
            "POST",
            &format!("{SERVER}/v1/tools/search_code"),
            200,
            vec![],
            search(),
        );
        let r = lfrg_with(&mut sys, &["x"]);
        assert_eq!(r.code, 1, "{}", r.err());
        let seen = idp.seen.lock().unwrap();
        assert_eq!(seen.len(), before + 1, "one request, the search: {seen:?}");
        let footer = r.err().lines().last().unwrap_or("").to_string();
        assert!(footer.starts_with("lfrg: complete"), "{footer}");
        let (v, _) = saved(dir.path());
        match then {
            Some(then) => {
                let secs = v["servers"][SERVER]["expires_at"].as_u64().unwrap();
                let at = lanternfish_core::time::rfc3339(
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs),
                );
                assert!(
                    footer.ends_with(&format!(" · expires {at} {then}")),
                    "{footer}"
                );
            }
            None => assert!(!footer.contains("expires"), "{footer}"),
        }
    }
}

/// A login saved by `lfrg login` whose token reply is `token_reply`.
fn login_with(dir: &std::path::Path, token_reply: Value) -> (Mem, Arc<Idp>) {
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push("POST", &format!("{ISSUER}/token"), 200, vec![], token_reply);
    let mut sys = mem(dir, Some(idp.clone()));
    assert_eq!(lfrg_with(&mut sys, &["login", "--client-id", "c"]).code, 0);
    (sys, idp)
}

/// Sets the saved sign-in's `expires_at` (unix seconds), as if the login
/// were that old. The file keeps its 0600 mode.
fn set_saved_expiry(dir: &std::path::Path, secs: u64) {
    let p = dir.join("config/lanternfish/token.json");
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    v["servers"][SERVER]["expires_at"] = json!(secs);
    std::fs::write(&p, v.to_string()).unwrap();
}

/// An instant in the past: 2001-09-09T01:46:40Z.
const PAST_SECS: u64 = 1_000_000_000;
const PAST: &str = "2001-09-09T01:46:40Z";

fn search_reply() -> Value {
    json!({"complete": true, "skipped": [], "results": [], "generation": "g", "snapshot": "s"})
}

/// A token whose expiry is already past (the server still accepted it:
/// clock skew, or a login saved long ago) is said to be expired, not
/// printed as a past instant that is "renewed automatically": with a
/// refresh token it is renewed on the next request, without one the
/// sign-in must be repeated.
#[test]
fn whoami_says_an_expired_token_is_expired() {
    let who = json!({"principal": "oidc:alice", "kind": "user", "expires_at": null,
                     "token_expires_at": PAST_SECS * 1000});
    for (token_reply, then) in [
        (
            json!({"access_token": "AT1", "refresh_token": "RT1"}),
            "(renewed on the next request)",
        ),
        (json!({"access_token": "AT1"}), "(run `lfrg login` again)"),
    ] {
        let dir = tmp();
        let (mut sys, idp) = login_with(dir.path(), token_reply);
        idp.push(
            "GET",
            &format!("{SERVER}/v1/whoami"),
            200,
            vec![],
            who.clone(),
        );
        let r = lfrg_with(&mut sys, &["whoami"]);
        assert_eq!(r.code, 0, "{}", r.err());
        assert_eq!(
            r.out(),
            format!(
                "server: {SERVER}\nprincipal: oidc:alice (user)\nexpires: expired {PAST} {then}\n"
            )
        );
    }
}

/// The footer of a saved sign-in whose saved expiry is past says
/// `expired`, with what happens next.
#[test]
fn footer_says_an_expired_saved_token_is_expired() {
    for (token_reply, then) in [
        (
            json!({"access_token": "AT1", "refresh_token": "RT1", "expires_in": 300}),
            "(renewed on the next request)",
        ),
        (
            json!({"access_token": "AT1", "expires_in": 300}),
            "(run `lfrg login` again)",
        ),
    ] {
        let dir = tmp();
        let (mut sys, idp) = login_with(dir.path(), token_reply);
        set_saved_expiry(dir.path(), PAST_SECS);
        idp.push(
            "POST",
            &format!("{SERVER}/v1/tools/search_code"),
            200,
            vec![],
            search_reply(),
        );
        let r = lfrg_with(&mut sys, &["x"]);
        assert_eq!(r.code, 1, "{}", r.err());
        let footer = r.err().lines().last().unwrap_or("").to_string();
        assert!(footer.starts_with("lfrg: complete"), "{footer}");
        assert!(
            footer.ends_with(&format!(" · expired {PAST} {then}")),
            "{footer}"
        );
    }
}

/// After a search refreshed the sign-in (a 401, one refresh, the retry),
/// the footer shows the refreshed token's expiry, not the stale one; a
/// refresh reply without `expires_in` leaves the footer without one.
#[test]
fn footer_after_a_mid_search_refresh_shows_the_new_expiry() {
    for (refresh_reply, fresh) in [
        (json!({"access_token": "AT2", "expires_in": 600}), true),
        (json!({"access_token": "AT2"}), false),
    ] {
        let dir = tmp();
        let (mut sys, idp) = login_with(
            dir.path(),
            json!({"access_token": "AT1", "refresh_token": "RT1", "expires_in": 300}),
        );
        set_saved_expiry(dir.path(), PAST_SECS);
        idp.push(
            "POST",
            &format!("{SERVER}/v1/tools/search_code"),
            401,
            vec![],
            json!({}),
        );
        idp.push(
            "POST",
            &format!("{ISSUER}/token"),
            200,
            vec![],
            refresh_reply,
        );
        idp.push(
            "POST",
            &format!("{SERVER}/v1/tools/search_code"),
            200,
            vec![],
            search_reply(),
        );
        let r = lfrg_with(&mut sys, &["x"]);
        assert_eq!(r.code, 1, "{}", r.err());
        let footer = r.err().lines().last().unwrap_or("").to_string();
        assert!(footer.starts_with("lfrg: complete"), "{footer}");
        assert!(!footer.contains(PAST), "the stale expiry: {footer}");
        let (v, _) = saved(dir.path());
        assert_eq!(v["servers"][SERVER]["access_token"], "AT2");
        if fresh {
            let secs = v["servers"][SERVER]["expires_at"].as_u64().unwrap();
            assert!(secs > PAST_SECS);
            let at = lanternfish_core::time::rfc3339(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs),
            );
            assert!(
                footer.ends_with(&format!(" · expires {at} (renewed automatically)")),
                "{footer}"
            );
        } else {
            assert!(v["servers"][SERVER]["expires_at"].is_null(), "{v}");
            assert!(!footer.contains("expire"), "{footer}");
        }
    }
}

/// A login saved by `lfrg login` against the scripted identity provider.
fn saved_login(dir: &std::path::Path) -> (Mem, Arc<Idp>) {
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT1", "refresh_token": "RT1"}),
    );
    let mut sys = mem(dir, Some(idp.clone()));
    assert_eq!(lfrg_with(&mut sys, &["login", "--client-id", "c"]).code, 0);
    (sys, idp)
}

const MCP_CALL: &str = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"search_code","arguments":{"query":"x"}}}"#;

/// `lfrg mcp` with no token file, variable or command takes the login
/// `lfrg login` saved, and after a 401 refreshes it once and retries.
#[test]
fn mcp_uses_a_saved_login_and_refreshes_it_once_on_a_401() {
    let dir = tmp();
    let (mut sys, idp) = saved_login(dir.path());
    let before = idp.seen.lock().unwrap().len();
    idp.push("POST", &format!("{SERVER}/mcp"), 401, vec![], json!({}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT2"}),
    );
    idp.push(
        "POST",
        &format!("{SERVER}/mcp"),
        200,
        vec![("content-type", "application/json")],
        json!({"jsonrpc": "2.0", "id": 7, "result": {"content": [{"type": "text", "text": "found"}]}}),
    );
    sys.input = std::io::Cursor::new(format!("{MCP_CALL}\n").into_bytes());
    let r = lfrg_with(&mut sys, &["mcp"]);
    assert_eq!(r.code, 0, "{}", r.err());
    let out: Value = serde_json::from_str(r.out().lines().next().unwrap()).unwrap();
    assert_eq!(out["id"], 7, "{}", r.out());
    assert!(out["result"].to_string().contains("found"), "{out}");
    let seen = idp.seen.lock().unwrap();
    let seen = &seen[before..];
    assert_eq!(seen.len(), 3, "call, one refresh, retry: {seen:?}");
    let auth = |i: usize| {
        seen[i]
            .3
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.clone())
    };
    assert_eq!(auth(0).as_deref(), Some("Bearer AT1"));
    assert_eq!(
        seen[1].2,
        "grant_type=refresh_token&refresh_token=RT1&client_id=c"
    );
    assert_eq!(auth(2).as_deref(), Some("Bearer AT2"));
    assert!(!r.out().contains("AT1") && !r.out().contains("AT2"));
    assert!(!r.err().contains("AT1") && !r.err().contains("AT2"));
    let (v, _) = saved(dir.path());
    assert_eq!(v["servers"][SERVER]["access_token"], "AT2");
}

/// A second 401 after the refresh is the bridge's -32001, not a loop.
#[test]
fn mcp_with_a_saved_login_stops_after_a_second_401() {
    let dir = tmp();
    let (mut sys, idp) = saved_login(dir.path());
    let before = idp.seen.lock().unwrap().len();
    idp.push("POST", &format!("{SERVER}/mcp"), 401, vec![], json!({}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT2"}),
    );
    idp.push("POST", &format!("{SERVER}/mcp"), 401, vec![], json!({}));
    sys.input = std::io::Cursor::new(format!("{MCP_CALL}\n").into_bytes());
    let r = lfrg_with(&mut sys, &["mcp"]);
    let out: Value = serde_json::from_str(r.out().lines().next().unwrap()).unwrap();
    assert_eq!(out["id"], 7, "{}", r.out());
    assert_eq!(out["error"]["code"], -32001, "{}", r.out());
    let seen = idp.seen.lock().unwrap();
    let seen = &seen[before..];
    let refreshes = seen
        .iter()
        .filter(|s| s.1.starts_with(&format!("{ISSUER}/token")))
        .count();
    assert_eq!(refreshes, 1, "one refresh, no loop: {seen:?}");
    assert_eq!(seen.len(), 3, "call, refresh, retry, then stop");
}

#[test]
fn a_saved_token_is_used_and_refreshed_once_on_a_401() {
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT1", "refresh_token": "RT1"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    assert_eq!(lfrg_with(&mut sys, &["login", "--client-id", "c"]).code, 0);
    // The search: 401, refresh, retry with the new token.
    idp.push(
        "POST",
        &format!("{SERVER}/v1/tools/search_code"),
        401,
        vec![],
        json!({}),
    );
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT2"}),
    );
    idp.push(
        "POST",
        &format!("{SERVER}/v1/tools/search_code"),
        200,
        vec![],
        json!({"complete": true, "skipped": [], "results": [], "generation": "g", "snapshot": "s"}),
    );
    let r = lfrg_with(&mut sys, &["x"]);
    assert_eq!(r.code, 1, "{}", r.err());
    let seen = idp.seen.lock().unwrap();
    let n = seen.len();
    let auth = |i: usize| {
        seen[i]
            .3
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.clone())
    };
    assert_eq!(auth(n - 3).as_deref(), Some("Bearer AT1"));
    assert_eq!(
        seen[n - 2].2,
        "grant_type=refresh_token&refresh_token=RT1&client_id=c"
    );
    assert_eq!(auth(n - 1).as_deref(), Some("Bearer AT2"));
    let (v, _) = saved(dir.path());
    assert_eq!(v["servers"][SERVER]["access_token"], "AT2");
    assert_eq!(
        v["servers"][SERVER]["refresh_token"], "RT1",
        "a refresh without a new refresh token keeps the old"
    );
    // A second 401 after the refresh: exit 2, no loop.
    idp.push(
        "POST",
        &format!("{SERVER}/v1/tools/search_code"),
        401,
        vec![],
        json!({}),
    );
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        400,
        vec![],
        json!({"error": "invalid_grant"}),
    );
    drop(seen);
    let r = lfrg_with(&mut sys, &["x"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("lfrg login"), "{}", r.err());
}

#[test]
fn pkce_on_loopback_checks_state_and_sends_the_verifier() {
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT-PKCE"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let opened = sys.opened.clone();
    // The "browser": waits for the URL, then follows the redirect with
    // the state it was given.
    let browser = std::thread::spawn(move || {
        let url = loop {
            if let Some(u) = opened.lock().unwrap().first().cloned() {
                break u;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let q = |k: &str| {
            url.split(['?', '&'])
                .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
                .unwrap()
                .to_string()
        };
        let redirect = q("redirect_uri").replace("%3A", ":").replace("%2F", "/");
        let cb = format!("{redirect}?code=THE-CODE&state={}", q("state"));
        let r = HttpTransport::new(None)
            .unwrap()
            .request("GET", &cb, &[], None)
            .unwrap();
        assert_eq!(r.status, 200);
        url
    });
    let r = lfrg_with(
        &mut sys,
        &[
            "login",
            "--browser",
            "--client-id",
            "c",
            "--scope",
            "openid lf",
        ],
    );
    let url = browser.join().unwrap();
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(
        url.starts_with(&format!(
            "{ISSUER}/auth?response_type=code&client_id=c&redirect_uri=http%3A%2F%2F127.0.0.1%3A"
        )),
        "{url}"
    );
    assert!(
        url.contains("&scope=openid%20lf&") && url.contains("&code_challenge_method=S256"),
        "{url}"
    );
    let challenge = url
        .split('&')
        .find_map(|kv| kv.strip_prefix("code_challenge="))
        .unwrap();
    let seen = idp.seen.lock().unwrap();
    let body = &seen.last().unwrap().2;
    let verifier = body
        .split('&')
        .find_map(|kv| kv.strip_prefix("code_verifier="))
        .unwrap();
    assert_eq!(s256(verifier), challenge);
    assert!(
        body.starts_with(
            "grant_type=authorization_code&code=THE-CODE&redirect_uri=http%3A%2F%2F127.0.0.1%3A"
        ),
        "{body}"
    );
    assert_eq!(
        saved(dir.path()).0["servers"][SERVER]["access_token"],
        "AT-PKCE"
    );
}

#[test]
fn pkce_refuses_a_wrong_state() {
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let opened = sys.opened.clone();
    let browser = std::thread::spawn(move || {
        let url = loop {
            if let Some(u) = opened.lock().unwrap().first().cloned() {
                break u;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let redirect = url
            .split('&')
            .find_map(|kv| kv.strip_prefix("redirect_uri="))
            .unwrap()
            .replace("%3A", ":")
            .replace("%2F", "/");
        let _ = HttpTransport::new(None).unwrap().request(
            "GET",
            &format!("{redirect}?code=C&state=forged"),
            &[],
            None,
        );
    });
    let r = lfrg_with(&mut sys, &["login", "--browser", "--client-id", "c"]);
    browser.join().unwrap();
    assert_eq!(r.code, 2);
    assert!(r.err().contains("state does not match"), "{}", r.err());
    assert!(!dir.path().join("config/lanternfish/token.json").exists());
}

#[test]
fn discovery_refuses_metadata_for_another_origin_and_plain_http() {
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    idp.push("POST", &format!("{SERVER}/v1/tools/search_code"), 401,
        vec![("www-authenticate", "Bearer resource_metadata=\"https://search.example.test/.well-known/oauth-protected-resource\"")],
        json!({}));
    idp.push(
        "GET",
        "https://search.example.test/.well-known/oauth-protected-resource",
        200,
        vec![],
        json!({"resource": "https://evil.example.test", "authorization_servers": [ISSUER]}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
    assert_eq!(r.code, 2);
    assert!(
        r.err().contains("is for https://evil.example.test"),
        "{}",
        r.err()
    );
    // An issuer on plain http (not loopback) is refused before any request.
    let idp = Arc::new(Idp::default());
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let r = lfrg_with(
        &mut sys,
        &[
            "login",
            "--client-id",
            "c",
            "--issuer",
            "http://idp.example.test",
        ],
    );
    assert_eq!(r.code, 2);
    assert!(idp.seen.lock().unwrap().is_empty());
    // No client id: exit 2 with where to get one. The server is asked first
    // (R125), and this one is an OIDC server, so the client id is what is
    // missing.
    idp.push(
        "POST",
        &format!("{SERVER}/v1/tools/search_code"),
        401,
        vec![(
            "www-authenticate",
            "Bearer resource_metadata=\"https://search.example.test/.well-known/oauth-protected-resource\"",
        )],
        json!({}),
    );
    let r = lfrg_with(&mut sys, &["login"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("client id"), "{}", r.err());
}

/// R125: a static-token server (a 401 that names no RFC 9728 metadata, as
/// the quick start's does) is a dead end for `lfrg login`; it says so and
/// names the two ways in, with or without a client id, and never tells
/// the user to pass --issuer.
#[test]
fn login_against_a_static_token_server_says_so() {
    for args in [&["login"][..], &["login", "--client-id", "c"]] {
        let dir = tmp();
        let idp = Arc::new(Idp::default());
        idp.push(
            "POST",
            &format!("{SERVER}/v1/tools/search_code"),
            401,
            vec![("www-authenticate", "Bearer")],
            json!({}),
        );
        let mut sys = mem(dir.path(), Some(idp.clone()));
        let r = lfrg_with(&mut sys, args);
        assert_eq!(r.code, 2, "{args:?}");
        let e = r.err();
        assert!(e.contains("static tokens"), "{args:?}: {e}");
        assert!(e.contains("LANTERNFISH_TOKEN_FILE"), "{args:?}: {e}");
        assert!(e.contains("token_file"), "{args:?}: {e}");
        assert!(!e.contains("pass --issuer"), "{args:?}: {e}");
        assert_eq!(idp.seen.lock().unwrap().len(), 1, "{args:?}");
    }
    // An issuer named by the user skips the question: no probe.
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let r = lfrg_with(&mut sys, &["login", "--issuer", "http://idp.example.test"]);
    assert_eq!(r.code, 2);
    assert!(idp.seen.lock().unwrap().is_empty());
}

/// R125: `token_file` in client.toml (what the quick start writes). The
/// environment still wins, a missing or loose file is an error that names
/// the file, and the file's token never appears in a message.
#[test]
fn client_toml_token_file_is_a_token_source() {
    let url = real_server();
    let dir = tmp();
    let mut sys = Mem::default();
    sys.env.insert(
        "XDG_CONFIG_HOME".into(),
        config_home(dir.path()).display().to_string(),
    );
    let cfg = dir.path().join("config/lanternfish");
    std::fs::create_dir_all(&cfg).unwrap();
    let f = cfg.join("quickstart.token");
    std::fs::write(&f, format!("{ALICE}\n")).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(
        cfg.join("client.toml"),
        format!("server = \"{url}\"\ntoken_file = \"{}\"\n", f.display()),
    )
    .unwrap();
    assert_eq!(lfrg_with(&mut sys, &["needle"]).code, 0);
    // The environment's file wins over the config's.
    let other = cfg.join("other.token");
    std::fs::write(&other, "wrong-token\n").unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o600)).unwrap();
    sys.env
        .insert("LANTERNFISH_TOKEN_FILE".into(), other.display().to_string());
    let r = lfrg_with(&mut sys, &["needle"]);
    assert_eq!(r.code, 2, "the environment's token is used");
    assert!(!r.err().contains("wrong-token"));
    sys.env.remove("LANTERNFISH_TOKEN_FILE");
    // Mode 0644: refused, naming the file.
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    let r = lfrg_with(&mut sys, &["needle"]);
    assert_eq!(r.code, 2);
    assert!(
        r.err().contains("chmod 600") && r.err().contains("quickstart.token"),
        "{}",
        r.err()
    );
    assert!(!r.err().contains(ALICE));
    assert!(r.requests.is_empty());
}

#[test]
fn the_real_servers_401_names_its_metadata() {
    use lanternfish_server::http::HttpConfig;
    use lanternfish_server::resource_meta::ResourceMetadata;
    let dir = tmp();
    let m = make_corpus(
        dir.path(),
        &[(
            "h/acme/a",
            "main",
            vec![("main", vec![("a", b"x\n".to_vec())])],
        )],
    );
    let snap = build_index(&m, &dir.path().join("idx"));
    let vis = visibility(json!({"principals": {"alice": ["h/acme/*"]}}));
    let cfg = HttpConfig {
        resource_metadata: Some(Arc::new(
            ResourceMetadata::new("https://search.example.test/mcp", ISSUER).unwrap(),
        )),
        ..HttpConfig::default()
    };
    let url = serve(core(&snap, vis), cfg);
    let r = HttpTransport::new(None)
        .unwrap()
        .request(
            "POST",
            &format!("{url}/v1/tools/search_code"),
            &[("content-type", "application/json".into())],
            Some(b"{}"),
        )
        .unwrap();
    assert_eq!(r.status, 401);
    assert_eq!(
        lanternfish_client::auth::resource_metadata_url(&r).as_deref(),
        Some("https://search.example.test/.well-known/oauth-protected-resource/mcp")
    );
    till_exit(dir);
}

fn real_server() -> String {
    let dir = tmp();
    let m = make_corpus(
        dir.path(),
        &[(
            "h/acme/a",
            "main",
            vec![("main", vec![("a.txt", b"needle\n".to_vec())])],
        )],
    );
    let snap = build_index(&m, &dir.path().join("idx"));
    let vis = visibility(json!({"principals": {"alice": ["h/acme/*"], "bob": ["h/acme/*"]}}));
    let url = serve(core(&snap, vis), Default::default());
    till_exit(dir);
    url
}

#[test]
fn token_sources_in_order_and_the_0600_rule() {
    let url = real_server();
    let dir = tmp();
    let mut sys = Mem::default();
    sys.env.insert(
        "XDG_CONFIG_HOME".into(),
        config_home(dir.path()).display().to_string(),
    );
    sys.env.insert("LANTERNFISH_SERVER".into(), url.clone());
    // No token at all.
    let r = lfrg_with(&mut sys, &["needle"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("no token"), "{}", r.err());
    assert!(r.requests.is_empty());
    // A token file readable by others is refused.
    let f = dir.path().join("tok");
    std::fs::write(&f, format!("{ALICE}\n")).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    let r = lfrg_with(&mut sys, &["--token-file", f.to_str().unwrap(), "needle"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("chmod 600"), "{}", r.err());
    assert!(r.requests.is_empty());
    // 0600: used.
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    let r = lfrg_with(&mut sys, &["--token-file", f.to_str().unwrap(), "needle"]);
    assert_eq!(r.code, 0, "{}", r.err());
    // LANTERNFISH_TOKEN_FILE wins over LANTERNFISH_TOKEN.
    sys.env
        .insert("LANTERNFISH_TOKEN".into(), "wrong-token".into());
    sys.env
        .insert("LANTERNFISH_TOKEN_FILE".into(), f.display().to_string());
    assert_eq!(lfrg_with(&mut sys, &["needle"]).code, 0);
    sys.env.remove("LANTERNFISH_TOKEN_FILE");
    let r = lfrg_with(&mut sys, &["needle"]);
    assert_eq!(r.code, 2, "the wrong env token is now used");
    assert!(!r.err().contains("wrong-token"));
    // token_command from client.toml (after the environment).
    sys.env.remove("LANTERNFISH_TOKEN");
    std::fs::create_dir_all(dir.path().join("config/lanternfish")).unwrap();
    std::fs::write(
        dir.path().join("config/lanternfish/client.toml"),
        format!("token_command = [\"/bin/echo\", \"{ALICE}\"]\n"),
    )
    .unwrap();
    assert_eq!(lfrg_with(&mut sys, &["needle"]).code, 0);
    std::fs::write(
        dir.path().join("config/lanternfish/client.toml"),
        "token_command = [\"/usr/bin/false\"]\n",
    )
    .unwrap();
    assert_eq!(lfrg_with(&mut sys, &["needle"]).code, 2);
    // An unknown key in client.toml is an error, not ignored.
    std::fs::write(
        dir.path().join("config/lanternfish/client.toml"),
        "sever = \"x\"\n",
    )
    .unwrap();
    let r = lfrg_with(&mut sys, &["needle"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("unknown field"), "{}", r.err());
}

#[test]
fn a_token_goes_only_to_https_or_loopback() {
    let dir = tmp();
    let mut sys = mem(dir.path(), None);
    sys.env.insert("LANTERNFISH_TOKEN".into(), "SECRET".into());
    for s in [
        "http://search.example.test",
        "http://user@127.0.0.1:1",
        "ftp://x",
    ] {
        let r = lfrg_with(&mut sys, &["--server", s, "x"]);
        assert_eq!(r.code, 2, "{s}");
        assert!(r.requests.is_empty(), "{s}");
        assert!(!r.err().contains("SECRET"));
    }
}

/// Review M3: the openid-configuration must be the discovered issuer's
/// (OIDC Discovery §4.3), and every endpoint the client posts to must be
/// on the issuer's origin (no mix-up through a hostile server's choice).
#[test]
fn the_issuer_and_its_endpoints_are_checked() {
    let dir = tmp();
    let good = |k: &str| format!("{ISSUER}/{k}");
    let cases = [
        (
            "issuer",
            json!({"issuer": "https://other.example.test/realms/r", "device_authorization_endpoint": good("device"),
                          "authorization_endpoint": good("auth"), "token_endpoint": good("token")}),
            &["login", "--client-id", "c"][..],
        ),
        (
            "issuer",
            json!({"device_authorization_endpoint": good("device"), "token_endpoint": good("token")}),
            &["login", "--client-id", "c"],
        ),
        (
            "token_endpoint",
            json!({"issuer": ISSUER, "device_authorization_endpoint": good("device"),
                          "token_endpoint": "https://evil.example.test/token"}),
            &["login", "--client-id", "c"],
        ),
        (
            "device_authorization_endpoint",
            json!({"issuer": ISSUER, "device_authorization_endpoint": "https://evil.example.test/device",
                          "token_endpoint": good("token")}),
            &["login", "--client-id", "c"],
        ),
        (
            "authorization_endpoint",
            json!({"issuer": ISSUER, "authorization_endpoint": "https://evil.example.test/auth",
                          "token_endpoint": good("token")}),
            &["login", "--browser", "--client-id", "c"],
        ),
    ];
    for (what, oc, args) in cases {
        let idp = Arc::new(Idp::default());
        discovery_with(&idp, oc);
        let mut sys = mem(dir.path(), Some(idp.clone()));
        let r = lfrg_with(&mut sys, args);
        assert_eq!(r.code, 2, "{what}: {}", r.err());
        assert!(r.err().contains(what), "{what}: {}", r.err());
        assert_eq!(
            idp.seen.lock().unwrap().len(),
            3,
            "{what}: nothing is sent past discovery"
        );
        assert!(sys.opened.lock().unwrap().is_empty());
    }
}

/// ...and the user is told where they are signing in before any code or
/// browser.
#[test]
fn the_identity_providers_origin_is_shown_first() {
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
    assert_eq!(r.code, 0, "{}", r.err());
    let err = r.err();
    let at = err
        .find("signing in at https://idp.example.test (named by https://search.example.test)")
        .expect(&err);
    assert!(at < err.find("enter the code").unwrap(), "{err}");
}

/// Review LOW 3: a token file is opened once and checked on the open
/// handle; a symbolic link is not followed. client.toml (which can name a
/// command) must be the user's and not writable by others, and so must
/// the config directory a login writes into.
#[test]
fn secret_and_config_files_are_checked_on_the_open_file() {
    let url = real_server();
    let dir = tmp();
    let mut sys = Mem::default();
    sys.env.insert(
        "XDG_CONFIG_HOME".into(),
        config_home(dir.path()).display().to_string(),
    );
    sys.env.insert("LANTERNFISH_SERVER".into(), url.clone());
    let f = dir.path().join("tok");
    std::fs::write(&f, format!("{ALICE}\n")).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link = dir.path().join("tok-link");
    std::os::unix::fs::symlink(&f, &link).unwrap();
    let r = lfrg_with(
        &mut sys,
        &["--token-file", link.to_str().unwrap(), "needle"],
    );
    assert_eq!(r.code, 2, "a symlinked token file is refused");
    assert!(r.err().contains("symbolic link"), "{}", r.err());
    assert!(r.requests.is_empty());
    // client.toml writable by others: refused before anything runs.
    let cfg = dir.path().join("config/lanternfish");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("client.toml"),
        format!("token_command = [\"/bin/echo\", \"{ALICE}\"]\n"),
    )
    .unwrap();
    std::fs::set_permissions(
        cfg.join("client.toml"),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    let r = lfrg_with(&mut sys, &["needle"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert!(
        r.err().contains("client.toml") && r.err().contains("writable by others"),
        "{}",
        r.err()
    );
    assert!(r.requests.is_empty());
    std::fs::set_permissions(
        cfg.join("client.toml"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert_eq!(lfrg_with(&mut sys, &["needle"]).code, 0);
    // A config directory others can write: login refuses to save there.
    std::fs::remove_file(cfg.join("client.toml")).unwrap();
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o777)).unwrap();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT"}),
    );
    let mut sys = mem(dir.path(), Some(idp));
    let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert!(r.err().contains("writable by others"), "{}", r.err());
    assert!(!cfg.join("token.json").exists());
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// Review LOW 7 (a surviving mutant): a 401 after a successful refresh
/// does not refresh again. Exactly one refresh request, then exit 2.
#[test]
fn a_second_401_after_a_good_refresh_is_not_refreshed() {
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT1", "refresh_token": "RT1"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    assert_eq!(lfrg_with(&mut sys, &["login", "--client-id", "c"]).code, 0);
    let before = idp.seen.lock().unwrap().len();
    for _ in 0..3 {
        idp.push(
            "POST",
            &format!("{SERVER}/v1/tools/search_code"),
            401,
            vec![],
            json!({}),
        );
        idp.push(
            "POST",
            &format!("{ISSUER}/token"),
            200,
            vec![],
            json!({"access_token": "AT2", "refresh_token": "RT2"}),
        );
    }
    let r = lfrg_with(&mut sys, &["x"]);
    assert_eq!(r.code, 2, "{}", r.err());
    let seen = idp.seen.lock().unwrap();
    let refreshes = seen[before..]
        .iter()
        .filter(|s| s.1.ends_with("/token"))
        .count();
    let searches = seen[before..]
        .iter()
        .filter(|s| s.1.contains("search_code"))
        .count();
    assert_eq!((refreshes, searches), (1, 2));
}

/// Review LOW 10: a speculative preconnect that sends nothing, and a
/// stray request, do not end the sign-in; the real callback still does.
#[test]
fn pkce_survives_a_preconnect_and_a_stray_request() {
    use std::io::{Read, Write};
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT-PKCE"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let opened = sys.opened.clone();
    let browser = std::thread::spawn(move || {
        let url = loop {
            if let Some(u) = opened.lock().unwrap().first().cloned() {
                break u;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let q = |k: &str| {
            url.split(['?', '&'])
                .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
                .unwrap()
                .to_string()
        };
        let redirect = q("redirect_uri").replace("%3A", ":").replace("%2F", "/");
        let addr = redirect
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap()
            .to_string();
        // A preconnect: open, send nothing, keep it open.
        let idle = std::net::TcpStream::connect(&addr).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        // A stray request.
        let mut stray = std::net::TcpStream::connect(&addr).unwrap();
        stray
            .write_all(b"GET /favicon.ico HTTP/1.1\r\nhost: x\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        let _ = stray.read_to_string(&mut reply);
        assert!(reply.starts_with("HTTP/1.1 404"), "{reply}");
        let cb = format!("{redirect}?code=THE-CODE&state={}", q("state"));
        let r = HttpTransport::new(None)
            .unwrap()
            .request("GET", &cb, &[], None)
            .unwrap();
        assert_eq!(r.status, 200);
        drop(idle);
    });
    let start = std::time::Instant::now();
    let r = lfrg_with(&mut sys, &["login", "--browser", "--client-id", "c"]);
    browser.join().unwrap();
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(
        saved(dir.path()).0["servers"][SERVER]["access_token"],
        "AT-PKCE"
    );
}

// ---- R113 (audit L4, L5) ----

/// The 401 naming `meta_url`, the RFC 9728 document there naming
/// `issuer`, for `server`.
fn discovery_at(idp: &Idp, server: &str, meta_url: &str, issuer: &str) {
    let h = format!("Bearer resource_metadata=\"{meta_url}\"");
    idp.push(
        "POST",
        &format!("{server}/v1/tools/search_code"),
        401,
        vec![("www-authenticate", h.as_str())],
        json!({}),
    );
    idp.push(
        "GET",
        meta_url,
        200,
        vec![],
        json!({"resource": format!("{server}/mcp"), "authorization_servers": [issuer]}),
    );
}

/// Audit L4: the metadata must be on the server's own origin, and a
/// discovered issuer on loopback or plain http is refused unless it is
/// the loopback server's own origin. No request goes to the refused URL.
#[test]
fn login_refuses_metadata_off_origin_and_loopback_issuers() {
    let dir = tmp();
    // The metadata URL on another origin: not fetched.
    let idp = Arc::new(Idp::default());
    idp.push(
        "POST",
        &format!("{SERVER}/v1/tools/search_code"),
        401,
        vec![(
            "www-authenticate",
            "Bearer resource_metadata=\"http://127.0.0.1:9/.well-known/oauth-protected-resource\"",
        )],
        json!({}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert_eq!(
        idp.seen.lock().unwrap().len(),
        1,
        "the metadata was fetched"
    );
    assert!(
        r.err().contains("not on the server's origin"),
        "{}",
        r.err()
    );
    // A loopback issuer named by an https server: refused, not fetched.
    for issuer in [
        "http://127.0.0.1:9/realms/r",
        "https://127.0.0.1:9/realms/r",
        "http://[::1]:9",
    ] {
        let idp = Arc::new(Idp::default());
        discovery_at(
            &idp,
            SERVER,
            "https://search.example.test/.well-known/oauth-protected-resource",
            issuer,
        );
        let mut sys = mem(dir.path(), Some(idp.clone()));
        let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
        assert_eq!(r.code, 2, "{issuer}: {}", r.err());
        assert_eq!(
            idp.seen.lock().unwrap().len(),
            2,
            "{issuer}: the issuer was fetched"
        );
        assert!(r.err().contains("--issuer"), "{issuer}: {}", r.err());
    }
    // A loopback server: an issuer on another loopback port is refused...
    let local = "http://127.0.0.1:8080";
    let idp = Arc::new(Idp::default());
    discovery_at(
        &idp,
        local,
        "http://127.0.0.1:8080/.well-known/oauth-protected-resource",
        "http://127.0.0.1:8180/realms/r",
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    sys.env.insert("LANTERNFISH_SERVER".into(), local.into());
    let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert_eq!(idp.seen.lock().unwrap().len(), 2);
    // ...and one on the server's own origin is used.
    let iss = "http://127.0.0.1:8080/realms/r";
    let idp = Arc::new(Idp::default());
    discovery_at(
        &idp,
        local,
        "http://127.0.0.1:8080/.well-known/oauth-protected-resource",
        iss,
    );
    idp.push(
        "GET",
        &format!("{iss}/.well-known/openid-configuration"),
        200,
        vec![],
        json!({"issuer": iss, "device_authorization_endpoint": format!("{iss}/device"),
               "token_endpoint": format!("{iss}/token")}),
    );
    idp.push("POST", &format!("{iss}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "http://127.0.0.1:8080/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{iss}/token"),
        200,
        vec![],
        json!({"access_token": "AT1"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    sys.env.insert("LANTERNFISH_SERVER".into(), local.into());
    let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
    assert_eq!(r.code, 0, "{}", r.err());
}

/// Audit L5: an unreadable token.json is an error, never replaced by a
/// store holding only this login (other servers' logins would be lost).
#[test]
fn a_corrupt_token_store_is_an_error_not_replaced() {
    let dir = tmp();
    let cfg = dir.path().join("config/lanternfish");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o700)).unwrap();
    let p = cfg.join("token.json");
    std::fs::write(&p, "{\"version\": 1, \"servers\": {\"https://other\": ").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT1", "refresh_token": "RT1"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert!(r.err().contains("token.json"), "{}", r.err());
    // R113 review L-2: with the remedy.
    assert!(
        r.err().contains("remove it and run `lfrg login` again"),
        "{}",
        r.err()
    );
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        "{\"version\": 1, \"servers\": {\"https://other\": ",
        "the corrupt store was replaced"
    );
}

/// Audit L5: a refreshed token that cannot be saved is reported (the
/// rotated refresh token would be lost), and the run goes on with it.
#[test]
fn a_refresh_that_cannot_be_saved_is_reported() {
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT1", "refresh_token": "RT1"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    assert_eq!(lfrg_with(&mut sys, &["login", "--client-id", "c"]).code, 0);
    // The directory opens to group writes: save refuses it.
    let cfg = dir.path().join("config/lanternfish");
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o770)).unwrap();
    idp.push(
        "POST",
        &format!("{SERVER}/v1/tools/search_code"),
        401,
        vec![],
        json!({}),
    );
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT2", "refresh_token": "RT2"}),
    );
    idp.push(
        "POST",
        &format!("{SERVER}/v1/tools/search_code"),
        200,
        vec![],
        json!({"complete": true, "skipped": [], "results": [], "generation": "g", "snapshot": "s"}),
    );
    let r = lfrg_with(&mut sys, &["x"]);
    assert_eq!(r.code, 1, "{}", r.err());
    assert!(
        r.err().contains("could not save the refreshed token"),
        "{}",
        r.err()
    );
    assert!(!r.err().contains("RT2") && !r.err().contains("AT2"));
}

/// R118 (R116 review LOW): identity-provider bodies are untrusted; no
/// error text quotes them. A body that fails to parse is reported by
/// serde's category, line and column only, and a refused device
/// authorization by its status (and OAuth `error` code) only.
const R118_MARKER: &str = "R118-MARKER-idp-body";

fn assert_no_echo(what: &str, err: &str) {
    assert!(!err.contains(R118_MARKER), "{what}: {err}");
    // serde's own message texts (they can quote input in other shapes).
    for serde_text in [
        "expected value",
        "expected ident",
        "trailing characters",
        "invalid type",
    ] {
        assert!(!err.contains(serde_text), "{what}: {err}");
    }
}

#[test]
fn an_unparseable_openid_configuration_is_not_echoed() {
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    idp.push(
        "POST",
        &format!("{SERVER}/v1/tools/search_code"),
        401,
        vec![(
            "www-authenticate",
            "Bearer resource_metadata=\"https://search.example.test/.well-known/oauth-protected-resource/mcp\"",
        )],
        json!({}),
    );
    idp.push(
        "GET",
        "https://search.example.test/.well-known/oauth-protected-resource/mcp",
        200,
        vec![],
        json!({"resource": "https://search.example.test/mcp", "authorization_servers": [ISSUER]}),
    );
    idp.push_raw(
        "GET",
        &format!("{ISSUER}/.well-known/openid-configuration"),
        200,
        &format!("<html>{R118_MARKER}</html>"),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert_no_echo("openid-configuration", &r.err());
    assert!(
        r.err().contains("bad JSON (syntax at line 1 column 1)"),
        "{}",
        r.err()
    );
}

#[test]
fn a_refused_or_unparseable_device_authorization_is_not_echoed() {
    for (status, body) in [
        (400u16, format!("<html><p>{R118_MARKER}</p></html>")),
        (
            400,
            format!("{{\"error\": \"invalid_client\", \"error_description\": \"{R118_MARKER}\"}}"),
        ),
        (200, format!("tru {R118_MARKER}")),
    ] {
        let dir = tmp();
        let idp = Arc::new(Idp::default());
        discovery(&idp);
        idp.push_raw("POST", &format!("{ISSUER}/device"), status, &body);
        let mut sys = mem(dir.path(), Some(idp.clone()));
        let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
        assert_eq!(r.code, 2, "{}", r.err());
        assert_no_echo(&format!("device {status}"), &r.err());
        if status != 200 {
            assert!(r.err().contains(&format!("(HTTP {status})")), "{}", r.err());
        }
    }
}

#[test]
fn an_unparseable_token_endpoint_body_is_not_echoed() {
    // The device grant's token poll answered 200 with a body that is not
    // JSON.
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push_raw(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        &format!("<html>{R118_MARKER}</html>"),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    let r = lfrg_with(&mut sys, &["login", "--client-id", "c"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert_no_echo("device token poll", &r.err());

    // A refresh answered 200 with a body that is not JSON.
    let dir = tmp();
    let idp = Arc::new(Idp::default());
    discovery(&idp);
    idp.push("POST", &format!("{ISSUER}/device"), 200, vec![],
        json!({"device_code": "DC", "user_code": "U", "verification_uri": "https://idp.example.test/a", "interval": 1}));
    idp.push(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        vec![],
        json!({"access_token": "AT1", "refresh_token": "RT1"}),
    );
    let mut sys = mem(dir.path(), Some(idp.clone()));
    assert_eq!(lfrg_with(&mut sys, &["login", "--client-id", "c"]).code, 0);
    idp.push(
        "POST",
        &format!("{SERVER}/v1/tools/search_code"),
        401,
        vec![],
        json!({}),
    );
    idp.push_raw(
        "POST",
        &format!("{ISSUER}/token"),
        200,
        &format!("nul {R118_MARKER}"),
    );
    let r = lfrg_with(&mut sys, &["x"]);
    assert_ne!(r.code, 0, "{}", r.err());
    assert_no_echo("refresh", &r.err());
}

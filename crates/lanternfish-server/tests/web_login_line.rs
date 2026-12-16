//! R124 A7 (`docs/status/r124-lfrg-member.md`): an enrolled member has
//! one line from the operator, `lfrg setup 'lfe1:<host>:<port>:sha256/<pin>:lfe_…'`.
//! The browser's sign-in form takes that line (or the bundle inside it)
//! as well as the bare token, and uses only the token. Anything that is
//! not exactly that shape is passed on unchanged, so the authenticator
//! refuses it as before; the token is never echoed.

#[path = "support/web.rs"]
mod web;

use web::*;

const TOK: &str = "lfe_Zm9vYmFyYmF6cXV4cXV1eHF1dXhxdXV4cXV1eHF1dXg";

fn srv() -> Srv {
    serve(
        core(),
        tokens_for(&[(TOK, "eval:jane", "eval:jane")]),
        None,
        |_| {},
    )
}

/// POST the sign-in form with `field`; the response.
fn post(s: &Srv, field: &str) -> Resp {
    let r = s.get("/login", None, &[]);
    assert_eq!(r.status, 200);
    let login = r.cookie("lf_login").expect("login cookie");
    let csrf = csrf_field(&r.text()).expect("csrf field");
    s.post_form(
        "/login",
        Some(&login),
        &format!("csrf={}&token={}", enc(&csrf), enc(field)),
    )
}

#[test]
fn sign_in_takes_the_printed_line_the_bundle_or_the_token() {
    let s = srv();
    let pin = format!("sha256/{}", "ab".repeat(32));
    let bundle = format!("lfe1:search.corp.example:8443:{pin}:{TOK}");
    for field in [
        TOK.to_string(),
        bundle.clone(),
        format!("lfrg setup '{bundle}'"),
        format!("  lfrg setup '{bundle}'\n"),
        format!("lfe1:10.0.0.5:443:{pin}:{TOK}"),
        format!("lfe1:[::1]:9:{pin}:{TOK}"),
    ] {
        let r = post(&s, &field);
        assert_eq!(r.status, 303, "{field:?}: {}", r.text());
        assert!(r.cookie("lf_session").is_some(), "{field:?}");
    }
}

#[test]
fn anything_else_is_refused_as_before_and_never_echoed() {
    let s = srv();
    let pin = format!("sha256/{}", "ab".repeat(32));
    let bundle = format!("lfe1:h.example:8443:{pin}:{TOK}");
    for field in [
        format!("lfrg setup {bundle}"),
        format!("lfrg setup \"{bundle}\""),
        format!("lfrg setup '{bundle}"),
        format!("x{bundle}"),
        format!("{bundle}x"),
        format!("{bundle}:x"),
        format!("lfe2:h.example:8443:{pin}:{TOK}"),
        format!("lfe1:h.example:8443:sha1/{}:{TOK}", "ab".repeat(32)),
        format!("lfe1:h.example:8443:sha256/{}:{TOK}", "ab".repeat(31)),
        format!("lfe1:h.example::{pin}:{TOK}"),
        format!("lfe1::8443:{pin}:{TOK}"),
        format!("lfe1:h.example:8443:{pin}:lfe_short"),
        format!("lfe1:h.example:8443:{pin}:tok-alice-0123456789"),
        format!("lfe1:h.example:8443:{pin}:{TOK} {TOK}"),
    ] {
        let r = post(&s, &field);
        assert_eq!(r.status, 200, "{field:?}");
        let t = r.text();
        assert!(t.contains("Sign-in did not complete."), "{field:?}");
        assert!(!t.contains(&TOK[4..20]), "{field:?}: echoed");
        assert!(r.cookie("lf_session").is_none(), "{field:?}");
    }
}

#[test]
fn sign_in_page_names_the_line_not_the_token_file() {
    let s = srv();
    let t = s.get("/login", None, &[]).text();
    assert!(!t.contains("the server's token file"), "{t}");
    assert!(t.contains("lfrg setup"), "{t}");
}

//! Sign-in and sign-out (design `web-ui.md` §5.3–§5.7), and the
//! [`CodeFlow`] seam the daemon's OIDC code flow implements
//! (`lanternfish-daemon` `oidc/login.rs`).
//!
//! OIDC mode (a [`CodeFlow`] in the config): `GET /login` creates a
//! pending sign-in with `state` and a PKCE verifier and answers 303 to the
//! provider; `GET /auth/callback` removes that entry (single use), checks
//! `state` in constant time, redeems the code through
//! [`CodeFlow::exchange`] and authenticates the access token through the
//! bearer path's own `authenticate_header`. Every failure is one fixed
//! page. The token form and `POST /login` are not served.
//!
//! Static-identity mode: `GET /login` creates a pending sign-in (cookie
//! plus CSRF token) and renders a token form; `POST /login` checks the
//! CSRF gate, authenticates `Bearer <token>` through the router's own
//! [`crate::principal::Authenticator::authenticate_header`], creates a
//! session under a new id and answers 303 to the validated return URL.
//! `POST /logout` ends the session (local sign-out only, OD8).
//!
//! **Two failure answers** *(as built)*: a request that fails the CSRF
//! gate (`Origin`, `Sec-Fetch-Site`, body, token) gets the one fixed 403
//! page; a request that passes it with a token the authenticator refuses
//! (unknown, empty, containing a space) gets the sign-in form again with
//! "Sign-in did not complete."

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::Response;

use crate::principal::PrincipalId;
use crate::web::html::{self, Html};
use crate::web::session::{
    IdToken, Secret, Take, cookie, cookie_pairs, ct_eq, mask, unmask_matches,
};
use crate::web::url::{self, b64url, b64url_decode, decode_query};
use crate::web::{UiState, cookie_values, fixed, login_cookie, page, see_other, session_cookie};

/// Largest form body accepted by a UI POST.
pub const MAX_FORM_BYTES: usize = 8 << 10;

/// What [`CodeFlow::authorize_url`] needs from a pending sign-in.
#[derive(Debug, Clone, Copy)]
pub struct AuthRequest<'a> {
    /// The `state` value (base64url).
    pub state: &'a str,
    /// `BASE64URL(SHA256(code_verifier))` (RFC 7636 `S256`).
    pub code_challenge: &'a str,
    /// Exactly `<public_url>/auth/callback`.
    pub redirect_uri: &'a str,
    /// Ask the provider to prompt for credentials again (`prompt=login`):
    /// set while the browser holds the "signed out here" marker (D36).
    pub prompt_login: bool,
    /// The pending sign-in's `nonce` (D39). The implementation sends it
    /// only when it requests an ID token (`openid` in its scopes).
    pub nonce: Option<&'a str>,
}

/// What the token endpoint returned (D39): the access token, and the raw,
/// not yet validated ID token when one was requested and returned.
#[derive(Debug)]
pub struct Exchanged {
    /// The access token.
    pub access_token: Secret,
    /// The ID token, unvalidated: only [`CodeFlow::check_id_token`] reads
    /// it.
    pub id_token: Option<IdToken>,
}

/// What [`CodeFlow::check_id_token`] checks the ID token against (D39).
#[derive(Debug, Clone, Copy)]
pub struct IdTokenCheck<'a> {
    /// The ID token returned with the access token, if any.
    pub id_token: Option<&'a IdToken>,
    /// The `nonce` the authorization request carried.
    pub nonce: &'a str,
    /// The principal the bearer path derived from the access token: the
    /// session's principal, which the ID token never changes.
    pub principal: &'a PrincipalId,
    /// The provider's `auth_time` must not be earlier than this (less the
    /// leeway): the later of the sign-in's start when `prompt=login` was
    /// sent, and the principal's last sign-out remembered server-side (D39
    /// review: whatever the browser's cookies say). `None`: not checked.
    pub reprompt_since: Option<std::time::SystemTime>,
}

/// Why [`CodeFlow::check_id_token`] refused the sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdTokenRefusal {
    /// Missing, malformed, forged, foreign or otherwise invalid.
    Invalid,
    /// Valid, but its `auth_time` shows no provider sign-in since
    /// `reprompt_since`: the retry must send `prompt=login`.
    StaleAuthTime,
}

/// What [`CodeFlow::check_id_token`] found in an acceptable ID token.
#[derive(Debug, Default)]
pub struct IdTokenChecked {
    /// Keep for the provider sign-out form.
    pub keep: Option<IdToken>,
    /// `reprompt_since` was set and `auth_time` showed a provider sign-in
    /// no earlier: the server-side sign-out record may be cleared.
    pub fresh: bool,
}

/// The provider sign-out request (RP-Initiated Logout 1.0 §2), sent as a
/// form POST from the signed-out page (D39): never a URL with the hint.
pub struct EndSessionForm {
    /// The `end_session_endpoint` (https, on the issuer's origin unless
    /// `endpoints_cross_origin`).
    pub action: String,
    /// `id_token_hint`, `client_id`, `post_logout_redirect_uri`.
    pub fields: Vec<(&'static str, String)>,
}

impl Drop for EndSessionForm {
    fn drop(&mut self) {
        // The hint is a copy of the ID token: overwritten like the token.
        for (_, v) in &mut self.fields {
            crate::web::session::wipe_string(std::mem::take(v));
        }
    }
}

impl std::fmt::Debug for EndSessionForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The hint is an ID token: never printed.
        f.debug_struct("EndSessionForm")
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

/// What [`CodeFlow::exchange`] posts to the token endpoint (besides the
/// client authentication, which the implementation holds).
#[derive(Clone, Copy)]
pub struct TokenRequest<'a> {
    /// The `code` of the callback.
    pub code: &'a str,
    /// The pending sign-in's PKCE verifier.
    pub code_verifier: &'a str,
    /// The same `redirect_uri` the authorization request carried.
    pub redirect_uri: &'a str,
}

impl std::fmt::Debug for TokenRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The code and the verifier are credentials: never printed.
        f.debug_struct("TokenRequest")
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

/// The registered OAuth error codes of an authorization error response
/// (RFC 6749 §4.1.2.1). Any other `error` value is logged as `other`.
pub const OAUTH_ERRORS: [&str; 7] = [
    "invalid_request",
    "unauthorized_client",
    "access_denied",
    "unsupported_response_type",
    "invalid_scope",
    "server_error",
    "temporarily_unavailable",
];

/// How one OIDC sign-in attempt ended (design §5.4): the
/// `lf_ui_login_total{outcome}` label. Operator-facing only; every failure
/// renders the same page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginOutcome {
    /// A session was created.
    Ok,
    /// The provider's endpoints are not known, or PKCE `S256` is not
    /// confirmed: sign-in was not started (503).
    Unavailable,
    /// No pending sign-in for the cookie (missing, expired, replayed).
    NoPending,
    /// `state` did not match.
    State,
    /// The provider answered with an error (a registered code, or
    /// `other`), or without a code.
    IdpError(&'static str),
    /// The token endpoint call failed.
    Exchange,
    /// The bearer path refused the access token.
    TokenRefused,
    /// The session table is full.
    Full,
    /// The ID token was missing, invalid, for another subject, for another
    /// nonce, or showed no re-authentication after `prompt=login` (D39).
    IdToken,
}

impl LoginOutcome {
    /// The metric label.
    pub fn as_str(self) -> &'static str {
        match self {
            LoginOutcome::Ok => "ok",
            LoginOutcome::Unavailable => "unavailable",
            LoginOutcome::NoPending => "no_pending",
            LoginOutcome::State => "state",
            LoginOutcome::IdpError(_) => "idp_error",
            LoginOutcome::Exchange => "exchange",
            LoginOutcome::TokenRefused => "token_refused",
            LoginOutcome::Full => "full",
            LoginOutcome::IdToken => "id_token",
        }
    }
}

/// The OIDC authorization-code flow with PKCE (design §5.4), implemented
/// by the daemon next to its bearer authenticator (`oidc/login.rs`). With
/// a code flow in [`crate::web::UiConfig`] the UI is in OIDC mode: `GET
/// /login` starts the flow and `GET /auth/callback` finishes it; the token
/// form is not served.
pub trait CodeFlow: Send + Sync + std::fmt::Debug {
    /// The provider URL to send the browser to, or `None` while the
    /// provider's endpoints are not known (discovery not done) or PKCE
    /// `S256` is not confirmed: the page then says sign-in is unavailable
    /// (503). No I/O.
    fn authorize_url(&self, a: &AuthRequest<'_>) -> Option<String>;
    /// The origin of the authorization endpoint (`https://host[:port]`),
    /// listed in the CSP's `form-action` (§5.4, OD18). `None` while
    /// unknown. No I/O.
    fn form_action_origin(&self) -> Option<String>;
    /// The provider's `end_session_endpoint`, linked from the signed-out
    /// page (OD8), with `client_id` and `post_logout_redirect_uri` (D36).
    /// The return address is the server's fixed `<public_url>/login?
    /// signed_out=1`, never taken from a request. `None` when the provider
    /// has no such endpoint: no link is shown. No I/O.
    fn end_session_url(&self, post_logout_redirect_uri: &str) -> Option<String>;
    /// The provider sign-out as a form POST carrying `hint` as
    /// `id_token_hint` (D39), with `client_id` and the same fixed return
    /// address. `None` when the provider has no `end_session_endpoint`.
    /// No I/O.
    fn end_session_form(
        &self,
        _post_logout_redirect_uri: &str,
        _hint: &IdToken,
    ) -> Option<EndSessionForm> {
        None
    }
    /// The origin of the `end_session_endpoint`, for the CSP's
    /// `form-action` (D39). No I/O.
    fn end_session_origin(&self) -> Option<String> {
        None
    }
    /// Redeem the code. Blocking I/O: called on the blocking pool. Returns
    /// the access token (and the raw ID token, when one was requested); the
    /// reason for a failure goes to the operator log and a counter only.
    #[allow(clippy::result_unit_err)]
    fn exchange(&self, t: &TokenRequest<'_>) -> Result<Exchanged, ()>;
    /// Validate the ID token after the access token was accepted (D39):
    /// signature, `iss`, `aud`, `azp`, times, `nonce`, the subject where it
    /// is comparable with the session's principal, and `auth_time` after a
    /// `reprompt_since`. `Ok` with `keep`: keep it for the provider
    /// sign-out (none: none requested, or keeping it could put a lanternfish
    /// credential in a page); `Err`: refuse the sign-in (the reason goes to
    /// the operator log). Never changes the principal. No I/O.
    fn check_id_token(&self, _c: &IdTokenCheck<'_>) -> Result<IdTokenChecked, IdTokenRefusal> {
        Ok(IdTokenChecked::default())
    }
    /// Record how a sign-in attempt ended (counter and sampled log).
    fn observe(&self, outcome: LoginOutcome);
    /// A callback was refused because `max_concurrent_exchanges` token
    /// requests were already running (M1). Called in addition to
    /// `observe(Exchange)`, whose label it does not change, so an operator
    /// can tell a callback flood from a provider outage. No request input
    /// is passed.
    fn exchange_bound_full(&self) {}
}

/// An `https://host[:port]` origin safe to place in a header: no path and
/// none of the characters that could end or add a CSP directive.
pub fn safe_origin(o: &str) -> bool {
    o.strip_prefix("https://").is_some_and(|a| {
        !a.is_empty()
            && a.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    })
}

const FAILED: &str = "Sign-in did not complete.";

fn login_form(st: &UiState, csrf: &[u8; 32], failed: bool) -> String {
    let mut h = Html::new();
    html::open(
        &mut h,
        &html::Frame {
            title: "Sign in",
            ..Default::default()
        },
        &st.assets,
    );
    h.raw("<h1>Sign in</h1>");
    if failed {
        h.raw("<p class=\"warn\" role=\"alert\">")
            .raw(FAILED)
            .raw("</p>");
    }
    h.raw("<form class=\"login\" method=\"post\" action=\"/login\">")
        .raw("<input type=\"hidden\" name=\"csrf\"")
        .attr("value", &mask(csrf))
        .raw("><label for=\"token\">Access token</label>")
        .raw("<input id=\"token\" name=\"token\" type=\"password\" autocomplete=\"off\" required autofocus>")
        .raw("<button type=\"submit\">Sign in</button></form>")
        .raw("<p class=\"meta\">Paste the line your operator sent you (<code>lfrg setup '…'</code>), or the access token alone. Only the token in it is used, and nothing you paste is kept.</p>");
    html::close(&mut h);
    h.finish()
}

/// `GET /login`: the token form, or the signed-out notice with
/// `signed_out=1`.
pub(crate) async fn login_page(State(st): State<Arc<UiState>>, req: Request) -> Response {
    let pairs = decode_query(req.uri().query().unwrap_or("")).unwrap_or_default();
    let param = |n: &str| pairs.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
    if param("signed_out") == Some("1") {
        // A browser that still holds a live session is not told it is
        // signed out (live check U7): it goes to its search page.
        if crate::web::require_session(&st, req.headers()).is_ok() {
            return see_other("/search");
        }
        let mut h = Html::new();
        html::open(
            &mut h,
            &html::Frame {
                title: "Signed out",
                ..Default::default()
            },
            &st.assets,
        );
        // Local sign-out only (OD8). The provider's own sign-out, when
        // discovery named one: with this browser's logout ticket (D39), a
        // form POST carrying the ID token as `id_token_hint`; without one,
        // a link with `client_id` (D36). An https URL from discovery,
        // escaped; the return address is fixed.
        let back = format!("{}/login?signed_out=1", st.public.origin());
        let ticket = cookie(cookie_values(req.headers()), &st.cookies.logout);
        let hint = ticket.and_then(|t| st.store.take_ticket(t));
        let cf = st.code_flow.as_ref();
        let form = hint
            .as_ref()
            .and_then(|t| cf.and_then(|cf| cf.end_session_form(&back, t)))
            .filter(|f| f.action.starts_with("https://"));
        let link = if form.is_none() {
            cf.and_then(|cf| cf.end_session_url(&back))
                .filter(|u| u.starts_with("https://"))
        } else {
            None
        };
        h.raw("<h1>Signed out</h1><p>You are signed out of lanternfish.</p>");
        if let Some(f) = &form {
            h.raw("<p>Your identity provider session may still be active.</p>")
                .raw("<form class=\"idp-signout\" method=\"post\"")
                .attr("action", &f.action)
                .raw(">");
            for (k, v) in &f.fields {
                h.raw("<input type=\"hidden\"")
                    .attr("name", k)
                    .attr("value", v)
                    .raw(">");
            }
            h.raw("<button type=\"submit\">Sign out of your identity provider</button></form>");
        } else if let Some(end) = &link {
            h.raw("<p>Your identity provider session may still be active.</p><p><a")
                .attr("href", end)
                .raw(">Sign out of your identity provider</a></p>");
        } else if cf.is_some() {
            h.raw(
                "<p>Your identity provider session may still be active, and lanternfish cannot \
                 end it: your identity provider offers no sign-out address. On a shared \
                 computer, sign out at your identity provider itself.</p>",
            );
        }
        h.raw("<p><a href=\"/login\">Sign in again</a></p>");
        html::close(&mut h);
        let mut r = page(200, h.finish());
        if ticket.is_some() {
            // The ticket was taken (single use) or was unknown: either way
            // the cookie is spent.
            set_cookie(&mut r, &st.cookies.clear(&st.cookies.logout));
        }
        return r;
    }
    let back = url::return_to(param("return_to").unwrap_or("/"));
    if let Some(cf) = &st.code_flow {
        return oidc_start(&st, cf.as_ref(), back, req.headers());
    }
    let (id, csrf) = st.store.create_pending(back);
    let mut r = page(200, login_form(&st, &csrf, false));
    set_cookie(&mut r, &st.cookies.set_login(&id));
    r
}

fn set_cookie(r: &mut Response, v: &str) {
    if let Ok(v) = HeaderValue::from_str(v) {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
}

/// The CSRF gate's header rules (§5.5, 1, 2 and 4's content type): the
/// exact public `Origin`, `Sec-Fetch-Site: same-origin` when present, a
/// form content type.
fn gate_headers(st: &UiState, h: &HeaderMap) -> bool {
    let origin_ok = h
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|o| o == st.public.origin());
    let site_ok = h
        .get("sec-fetch-site")
        .is_none_or(|v| v.to_str().ok() == Some("same-origin"));
    let ct_ok = h
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| {
            v.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        });
    origin_ok && site_ok && ct_ok
}

/// The decoded form of a POST that passed the header rules, or `None`.
async fn form(st: &UiState, req: Request) -> Option<(HeaderMap, Vec<(String, String)>)> {
    if !gate_headers(st, req.headers()) {
        return None;
    }
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_FORM_BYTES).await.ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let pairs = decode_query(text).ok()?;
    Some((parts.headers, pairs))
}

fn field<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let mut it = pairs.iter().filter(|(k, _)| k == name);
    let v = it.next()?;
    if it.next().is_some() {
        return None;
    }
    Some(&v.1)
}

/// What the sign-in form's token field holds (R124 A7): an enrolled
/// member was given one line, `lfrg setup 'lfe1:<host>:<port>:sha256/<pin>:lfe_…'`
/// (`team-eval.md` §2.2), and pastes it whole. From exactly that line, or
/// the bundle inside it, only the `lfe_` token is taken; the host, port
/// and pin are not checked here (the token alone authenticates, and lfrg
/// checks the pin). Anything that is not exactly that shape is returned
/// unchanged, so the authenticator refuses it as before. Never logged.
fn sign_in_token(field: &str) -> &str {
    bundle_token(field.trim()).unwrap_or(field)
}

fn bundle_token(s: &str) -> Option<&str> {
    let s = match s.strip_prefix("lfrg setup '") {
        Some(inner) => inner.strip_suffix('\'')?,
        None => s,
    };
    let rest = s.strip_prefix("lfe1:")?;
    let (rest, token) = rest.rsplit_once(':')?;
    let (host_port, pin) = rest.rsplit_once(':')?;
    let (host, port) = host_port.rsplit_once(':')?;
    let hex = pin.strip_prefix("sha256/")?;
    let body = token.strip_prefix("lfe_")?;
    let ok = !host.is_empty()
        && !host.contains('\'')
        && host.bytes().all(|b| b.is_ascii_graphic())
        && !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && hex.len() == 64
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && body.len() == 43
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then_some(token)
}

fn forbidden(st: &UiState) -> Response {
    fixed(st, 403, "Forbidden", "This request was refused.")
}

/// `POST /login` (static mode; refused with the fixed 403 in OIDC mode,
/// where the token form is not served).
pub(crate) async fn login_post(State(st): State<Arc<UiState>>, req: Request) -> Response {
    if st.code_flow.is_some() {
        return forbidden(&st);
    }
    let Some((headers, pairs)) = form(&st, req).await else {
        return forbidden(&st);
    };
    let Some(pid) = login_cookie(&st, &headers) else {
        return forbidden(&st);
    };
    let Some((csrf, back)) = st.store.pending(pid) else {
        return forbidden(&st);
    };
    if !field(&pairs, "csrf").is_some_and(|m| unmask_matches(m, &csrf)) {
        return forbidden(&st);
    }
    let token = sign_in_token(field(&pairs, "token").unwrap_or(""));
    // The bearer path's own shape rules and principal derivation.
    let principal = match st
        .auth
        .authenticate_header(Some(&format!("Bearer {token}")))
    {
        Ok(p) => p,
        // Not a wrong token (R124): the fixed 503 page, the pending
        // sign-in kept.
        Err(crate::principal::AuthError::Unavailable) => {
            return crate::web::unavailable(&st);
        }
        Err(crate::principal::AuthError::Unauthorized) => {
            return page(200, login_form(&st, &csrf, true));
        }
    };
    let id = match st.store.create(Secret::new(token), principal) {
        Ok(id) => id,
        Err(_) => {
            return fixed(
                &st,
                503,
                "Sign-in unavailable",
                "Too many sessions are open. Try again later.",
            );
        }
    };
    st.store.take_pending(pid);
    let mut r = see_other(&url::return_location(&back));
    set_cookie(&mut r, &st.cookies.set_session(&id));
    set_cookie(&mut r, &st.cookies.clear(&st.cookies.login));
    r
}

/// `POST /logout`: ends the session, clears the cookie and the cache, and
/// answers 303 to the signed-out page. Without a live session there is
/// nothing to end; the answer is the same redirect.
pub(crate) async fn logout_post(State(st): State<Arc<UiState>>, req: Request) -> Response {
    let Some((headers, pairs)) = form(&st, req).await else {
        return forbidden(&st);
    };
    let mut id_token = None;
    if let Some(id) = session_cookie(&st, &headers) {
        if let Some(live) = st.store.lookup(id) {
            if !field(&pairs, "csrf").is_some_and(|m| unmask_matches(m, &live.csrf)) {
                return forbidden(&st);
            }
            id_token = st.store.end(id);
            // D39 review: the principal's next sign-in, from any browser,
            // must show a provider sign-in after this moment.
            st.store.record_sign_out(live.principal.id.as_str());
        }
    }
    let mut r = see_other("/login?signed_out=1");
    set_cookie(&mut r, &st.cookies.clear(&st.cookies.session));
    if st.code_flow.is_some() {
        // D36: the next sign-in from this browser asks the provider for
        // credentials again. Set whether or not a session was live, so the
        // answer stays the same.
        set_cookie(&mut r, &st.cookies.set_signed_out());
        // D39: the ended session's ID token moves to a logout ticket for
        // the signed-out page. The cookie is set in every OIDC sign-out
        // (a random id that names nothing when there is no token), so the
        // answer has the same shape either way.
        let ticket = match id_token {
            Some(t) => st.store.put_ticket(t),
            None => crate::web::url::b64url(&crate::web::session::random32()),
        };
        set_cookie(&mut r, &st.cookies.set_logout(&ticket));
    }
    r.headers_mut()
        .insert("clear-site-data", HeaderValue::from_static("\"cache\""));
    r
}

// ------------------------------------------------------------- OIDC mode

/// The OIDC start (§5.4): a pending sign-in with `state` and a PKCE
/// verifier, its cookie, and a 303 to the provider. Without known
/// endpoints (or without confirmed `S256`) the fixed 503, and nothing is
/// stored.
fn oidc_start(st: &UiState, cf: &dyn CodeFlow, back: String, headers: &HeaderMap) -> Response {
    let redirect_uri = callback_uri(st);
    // Ask first with a throwaway request: no pending entry is created
    // while sign-in is unavailable.
    let prompt_login = cookie(cookie_values(headers), &st.cookies.signed_out).is_some();
    let probe = AuthRequest {
        state: "",
        code_challenge: "",
        redirect_uri: &redirect_uri,
        prompt_login,
        nonce: None,
    };
    if cf.authorize_url(&probe).is_none() {
        cf.observe(LoginOutcome::Unavailable);
        return unavailable(st);
    }
    let (id, state, verifier, nonce) = st.store.create_pending_oidc(back, prompt_login);
    let challenge = s256(&verifier);
    let state = b64url(&state);
    let Some(to) = cf.authorize_url(&AuthRequest {
        state: &state,
        code_challenge: &challenge,
        redirect_uri: &redirect_uri,
        prompt_login,
        nonce: Some(&nonce),
    }) else {
        st.store.take_pending(&id);
        cf.observe(LoginOutcome::Unavailable);
        return unavailable(st);
    };
    let mut r = see_other(&to);
    if !r.headers().contains_key(header::LOCATION) {
        // Not a valid header value: never a 303 without a target.
        st.store.take_pending(&id);
        cf.observe(LoginOutcome::Unavailable);
        return unavailable(st);
    }
    for name in pending_to_drop(st, headers) {
        set_cookie(&mut r, &st.cookies.clear(&name));
    }
    let name = st.cookies.login_for(&state);
    set_cookie(&mut r, &st.cookies.set_login_named(&name, &id));
    r
}

/// Pending-login cookies this browser sent that a new sign-in drops
/// (D36): names sent twice, ids with no live entry, and then the oldest
/// live ones (by the entry's own `created`, whose entries are removed)
/// until `pending_per_browser - 1` are left for the new one to join. Only
/// ids this browser presented are touched. At most
/// [`MAX_PENDING_COOKIES_READ`] names are read; the rest are ignored.
fn pending_to_drop(st: &UiState, headers: &HeaderMap) -> Vec<String> {
    let sent: Vec<(&str, &str)> = cookie_pairs(cookie_values(headers))
        .filter(|(n, _)| st.cookies.is_login_name(n))
        .take(MAX_PENDING_COOKIES_READ)
        .collect();
    let mut drop: Vec<String> = Vec::new();
    let mut live = Vec::new();
    for (i, (n, v)) in sent.iter().enumerate() {
        if sent.iter().filter(|(m, _)| m == n).count() > 1 {
            if !sent[..i].iter().any(|(m, _)| m == n) {
                drop.push(n.to_string());
            }
            continue;
        }
        match st.store.pending_created(v) {
            Some(t) => live.push((t, *n, *v)),
            None => drop.push(n.to_string()),
        }
    }
    live.sort_by_key(|(t, _, _)| *t);
    let keep = st.store.limits().pending_per_browser.saturating_sub(1);
    let excess = live.len().saturating_sub(keep);
    for (_, n, v) in live.into_iter().take(excess) {
        st.store.take_pending(v);
        drop.push(n.to_string());
    }
    drop
}

/// Pending-login cookie names read from one request.
const MAX_PENDING_COOKIES_READ: usize = 16;

/// `BASE64URL(SHA256(ASCII(verifier)))` (RFC 7636 §4.2).
pub fn s256(verifier: &str) -> String {
    use sha2::Digest;
    b64url(&sha2::Sha256::digest(verifier.as_bytes()))
}

/// `<public_url>/auth/callback`, exactly.
fn callback_uri(st: &UiState) -> String {
    format!("{}/auth/callback", st.public.origin())
}

fn unavailable(st: &UiState) -> Response {
    fixed(
        st,
        503,
        "Sign-in unavailable",
        "Sign-in is unavailable right now. Try again later.",
    )
}

/// The one page every failed callback gets (§5.4): fixed bytes, a "Try
/// again" link, and a `Set-Cookie` that clears `pending`, the pending-login
/// cookie the callback's own `state` names (D36). With `mark` (a stale
/// `auth_time` from a browser without the marker, D39 review) a second one
/// sets the "signed out here" marker. It never restarts the flow by
/// itself.
fn login_failed(
    st: &UiState,
    cf: &dyn CodeFlow,
    why: LoginOutcome,
    pending: &str,
    mark: bool,
) -> Response {
    cf.observe(why);
    let mut h = Html::new();
    html::open(
        &mut h,
        &html::Frame {
            title: "Sign-in did not complete",
            ..Default::default()
        },
        &st.assets,
    );
    h.raw("<h1>Sign-in did not complete</h1><p>")
        .raw(FAILED)
        .raw("</p><p><a href=\"/login\">Try again</a></p>");
    html::close(&mut h);
    let mut r = page(400, h.finish());
    set_cookie(&mut r, &st.cookies.clear(pending));
    if mark {
        set_cookie(&mut r, &st.cookies.set_signed_out());
    }
    r
}

/// `GET /auth/callback` (OIDC mode, §5.4 steps 1–8).
///
/// The callback touches only the pending login its own `state` names
/// (D36): the cookie `<login>_<prefix of H(state)>`, and that entry only if
/// its full `state` matches, in constant time. Every refusal is the same
/// page whose one `Set-Cookie` clears that name: a function of the
/// request's `state` alone, never of which check failed. The one exception
/// (D39 review): a stale `auth_time`, which needs this browser's own
/// pending sign-in and a valid code, also sets the marker if absent.
pub(crate) async fn callback(State(st): State<Arc<UiState>>, req: Request) -> Response {
    let Some(cf) = st.code_flow.clone() else {
        return forbidden(&st);
    };
    // Duplicated or undecodable parameters are a failure, never a guess.
    let pairs = decode_query(req.uri().query().unwrap_or("")).unwrap_or_default();
    let one = |n: &str| -> Option<&str> {
        let mut it = pairs.iter().filter(|(k, _)| k == n);
        let v = it.next()?;
        it.next().is_none().then_some(v.1.as_str())
    };
    // The cookie name this request's `state` gives (the first one sent, or
    // the empty string): the only pending cookie this callback reads or
    // clears.
    let first_state = pairs
        .iter()
        .find(|(k, _)| k == "state")
        .map_or("", |(_, v)| v.as_str());
    let name = st.cookies.login_for(first_state);
    let fail = |why: LoginOutcome| login_failed(&st, cf.as_ref(), why, &name, false);
    // 1. Exactly one `state`, a cookie of its name, and an entry under
    // that cookie whose `state` matches (2., in constant time). Only then
    // is the entry removed, whatever happens next (single use); a
    // mismatch leaves it as it was.
    let Some(state) = one("state") else {
        return fail(LoginOutcome::NoPending);
    };
    let signed_out_here = cookie(cookie_values(req.headers()), &st.cookies.signed_out).is_some();
    // Whether `prompt=login` went out is the pending sign-in's own record
    // (D39), not this request's cookie.
    let Some(id) = cookie(cookie_values(req.headers()), &name) else {
        return fail(LoginOutcome::NoPending);
    };
    let got = b64url_decode(state).and_then(|b| <[u8; 32]>::try_from(b).ok());
    let matches = |p: &crate::web::session::Pending| match (&got, p.state()) {
        (Some(g), Some(w)) => ct_eq(g, w) && p.code_verifier().is_some(),
        _ => false,
    };
    let pending = match st.store.take_pending_if(id, matches) {
        Take::Taken(p) => p,
        Take::Mismatch => return fail(LoginOutcome::State),
        Take::None => return fail(LoginOutcome::NoPending),
    };
    let verifier = pending.code_verifier().unwrap_or_default();
    // 3. A provider error: its text is never rendered; only a registered
    // code reaches the log.
    if pairs.iter().any(|(k, _)| k == "error") {
        let code = one("error")
            .and_then(|e| OAUTH_ERRORS.iter().find(|c| **c == e).copied())
            .unwrap_or("other");
        return fail(LoginOutcome::IdpError(code));
    }
    let Some(code) = one("code").filter(|c| !c.is_empty()).map(str::to_string) else {
        return fail(LoginOutcome::IdpError("other"));
    };
    // 4–6 on the blocking pool: the token request. An ID token is not
    // looked at here (7b, D39).
    // At most `max_concurrent_exchanges` run at once (M1): past the bound
    // the answer is the same failure page, at once, with the same outcome.
    // The permit moves into the blocking task, so a client that goes away
    // does not free it while the token request is still running.
    // The entry is already consumed here and the refusal clears its
    // cookie like every other one (the one-page rule); the person's "Try
    // again" starts a new sign-in (residual in §5.4).
    let Ok(permit) = st.exchanges.clone().try_acquire_owned() else {
        cf.exchange_bound_full();
        return fail(LoginOutcome::Exchange);
    };
    let redirect_uri = callback_uri(&st);
    let verifier = verifier.to_string();
    let cf2 = cf.clone();
    let done = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        cf2.exchange(&TokenRequest {
            code: &code,
            code_verifier: &verifier,
            redirect_uri: &redirect_uri,
        })
        .map_err(|()| LoginOutcome::Exchange)
    })
    .await;
    let Exchanged {
        access_token: token,
        id_token,
    } = match done {
        Ok(Ok(x)) => x,
        Ok(Err(why)) => return fail(why),
        Err(_) => return fail(LoginOutcome::Exchange),
    };
    // 7. The bearer path's own check, outside the exchange permit: a token
    // signed by a key the cached set lacks (the provider rotated) waits,
    // bounded, for the one key-set refetch and is checked once more.
    let principal = match crate::principal::authenticate_header_waiting(
        st.auth.as_ref(),
        Some(&format!("Bearer {}", token.expose())),
    )
    .await
    {
        Ok(p) => p,
        Err(_) => return fail(LoginOutcome::TokenRefused),
    };
    // 7b. The ID token (D39), after the access token: it never names the
    // principal, but a missing, invalid or foreign one, or one showing no
    // re-authentication after `prompt=login`, refuses the sign-in. What is
    // kept serves only the provider sign-out form.
    // The bound is the later of this sign-in's start (when `prompt=login`
    // went out) and the principal's last sign-out remembered server-side
    // (D39 review): clearing the browser's cookies does not skip it.
    let recorded = st.store.signed_out_at(principal.id.as_str());
    let prompted = pending.prompt_login().then(|| pending.created());
    let checked = match cf.check_id_token(&IdTokenCheck {
        id_token: id_token.as_ref(),
        nonce: pending.nonce().unwrap_or_default(),
        principal: &principal.id,
        reprompt_since: recorded.into_iter().chain(prompted).max(),
    }) {
        Ok(k) => k,
        // A stale `auth_time` (D39 review): mark the browser so "Try
        // again" sends `prompt=login`, but only if it is not marked already:
        // never renewed, so a loop against a provider that ignores the
        // prompt (or whose clock is behind) lapses 24 h after it began.
        // Reaching this needs this browser's own pending sign-in and a
        // valid code: a forged callback never gets here, and sets nothing.
        Err(IdTokenRefusal::StaleAuthTime) => {
            return login_failed(
                &st,
                cf.as_ref(),
                LoginOutcome::IdToken,
                &name,
                !signed_out_here,
            );
        }
        Err(IdTokenRefusal::Invalid) => return fail(LoginOutcome::IdToken),
    };
    if checked.fresh
        && let Some(at) = recorded
    {
        st.store.clear_sign_out(principal.id.as_str(), at);
    }
    let keep = checked.keep;
    drop(id_token);
    // 8. A session under a new id; the pending cookie cleared.
    let id = match st.store.create_with(token, principal, keep) {
        Ok(id) => id,
        Err(_) => {
            cf.observe(LoginOutcome::Full);
            return fixed(
                &st,
                503,
                "Sign-in unavailable",
                "Too many sessions are open. Try again later.",
            );
        }
    };
    cf.observe(LoginOutcome::Ok);
    let mut r = see_other(&url::return_location(pending.return_to()));
    set_cookie(&mut r, &st.cookies.set_session(&id));
    set_cookie(&mut r, &st.cookies.clear(&name));
    if signed_out_here {
        // A completed sign-in ends the "signed out here" state (D36). A
        // refused callback leaves it, so a retry still prompts.
        set_cookie(&mut r, &st.cookies.clear(&st.cookies.signed_out));
    }
    r
}

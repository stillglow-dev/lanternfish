//! The web UI (design `docs/design/web-ui.md`): server-rendered pages over
//! the same tool calls the HTTP API makes.
//!
//! - **One read path.** A page builds the argument JSON an API caller would
//!   post and runs it through [`crate::http::run_tool`] (transport `ui` in
//!   the query log), then renders the returned JSON. This module does not
//!   import the core's internal types, so a page cannot hold anything the
//!   API would not have returned.
//! - **One credential per surface.** UI routes authenticate a server-side
//!   session cookie, never a bearer header; API routes never accept the
//!   cookie. The session holds a bearer token that is re-authenticated on
//!   every request through the router's own [`Authenticator`], and the
//!   session ends when the principal it yields changes.
//! - **Uniform signed-out answer.** Without a valid session every page
//!   route answers the same 303 to `/login?return_to=<rebuilt>`, before any
//!   tool call: a function of the request alone.
//! - **Guards on every UI request,** in this order: `Host` must equal the
//!   public authority (400, DNS rebinding; R159: with a loopback public
//!   URL, a page `GET`/`HEAD` on `localhost` at its port is a `302` to the
//!   same path and query on the public URL instead); a cross-site or same-site page
//!   GET must be a top-level document navigation (403, fetch metadata);
//!   then the session. State-changing POSTs also need the exact `Origin`,
//!   `Sec-Fetch-Site: same-origin` when present, a form body of at most
//!   8 KiB and the masked CSRF token (one fixed 403).
//! - **Headers** (§6.2) on every UI response: a strict CSP with no inline
//!   script or style, `nosniff`, `DENY` framing, `Referrer-Policy: same-origin` (not `no-referrer`, under which browsers send `Origin: null` on form POSTs), COOP and
//!   CORP `same-origin`, HSTS over https; `no-store` and `Vary: Cookie` on
//!   everything but the embedded assets.
//!
//! Modules: [`html`] (the escaping writer), [`url`] (codec, permalinks,
//! return URLs, the public URL), [`session`] (sessions, cookies, CSRF),
//! [`login`] (sign-in and sign-out, the [`login::CodeFlow`] seam),
//! [`view`] (envelope mirrors, honesty panel), [`search`] (the search
//! page), [`spans`] (match spans), [`file`] (the file view, ref switcher
//! and permalinks), [`lex`] (the lexical highlighter), [`browse`] (the
//! repository list and the directory view, design §15), [`find`] (the
//! file finder, §17.3), [`explain`] (query help, §17.4), [`copy`] (copy
//! as tool call and citation, §17.5), [`history`] (the History tab and
//! Blame view, design `history.md` §7.4; routed only when history is
//! served).
//! - **`Server-Timing`** (§17.6): measured but **not sent**
//!   ([`SEND_SERVER_TIMING`] is `false`) until owner question Q4 is
//!   answered. When on, a signed-in page response that is not a redirect
//!   carries `tool;dur=<ms>, total;dur=<ms>`, whole milliseconds: `tool`
//!   is the wall time inside tool calls (measured around each call of the
//!   [`crate::http::ToolCaller`]), `total` from the handler's entry.

pub mod browse;
pub mod commits;
pub mod compare;
pub mod copy;
pub mod explain;
pub mod file;
pub mod find;
pub mod history;
pub mod html;
pub mod lex;
pub mod login;
pub mod search;
pub mod session;
pub mod spans;
pub mod symbol;
pub mod url;
pub mod view;

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::clock::{Clock, SystemClock};
use crate::core::Core;
use crate::principal::{AuthError, Authenticator, Principal};
use crate::query_log::QueryLog;
use html::AssetPaths;
use session::{Cookies, Limits, Store, cookie};
use url::PublicUrl;

/// UI configuration (design §5.8): the browser-facing origin, session
/// limits and the clock sessions expire by.
#[derive(Debug, Clone)]
pub struct UiConfig {
    /// The public URL. Redirects, cookie names and the `Origin` and `Host`
    /// checks all come from it; no forwarded header is ever read.
    pub public_url: PublicUrl,
    /// Session limits [T].
    pub limits: Limits,
    /// The clock.
    pub clock: Arc<dyn Clock>,
    /// The OIDC code flow (`None`: static-identity mode, the token form).
    pub code_flow: Option<Arc<dyn login::CodeFlow>>,
    /// Code exchanges (token requests) running at once **[T]**. A callback
    /// past the bound gets the failure page at once (outcome `exchange`)
    /// instead of waiting on the blocking pool (design §5.4).
    pub max_concurrent_exchanges: usize,
}

/// The default [`UiConfig::max_concurrent_exchanges`] **[T]**.
pub const DEFAULT_MAX_CONCURRENT_EXCHANGES: usize = 16;

impl UiConfig {
    /// A config for `public_url` with the default limits and the system
    /// clock. Refuses a URL that is not `https://host[:port]` or
    /// `http://<loopback>[:port]`.
    pub fn new(public_url: &str) -> Result<UiConfig, String> {
        Ok(UiConfig {
            public_url: PublicUrl::parse(public_url)?,
            limits: Limits::default(),
            clock: Arc::new(SystemClock),
            code_flow: None,
            max_concurrent_exchanges: DEFAULT_MAX_CONCURRENT_EXCHANGES,
        })
    }
}

/// Shared by every UI handler.
#[derive(Debug)]
pub(crate) struct UiState {
    pub(crate) core: Arc<Core>,
    pub(crate) auth: Arc<dyn Authenticator>,
    pub(crate) log: Option<Arc<QueryLog>>,
    pub(crate) public: PublicUrl,
    pub(crate) cookies: Cookies,
    pub(crate) store: Store,
    pub(crate) assets: AssetPaths,
    pub(crate) code_flow: Option<Arc<dyn login::CodeFlow>>,
    /// Permits for code exchanges (M1): one is moved into each blocking
    /// exchange and released when it ends, so unauthenticated callbacks
    /// can hold at most this many blocking threads.
    pub(crate) exchanges: Arc<tokio::sync::Semaphore>,
    csp: HeaderValue,
}

impl UiState {
    /// The CSP of this response (§6.2): static mode's constant, or in OIDC
    /// mode `form-action` with the authorization endpoint's origin once it
    /// is known (§5.4, OD18).
    fn csp(&self) -> HeaderValue {
        let Some(cf) = self.code_flow.as_ref() else {
            return self.csp.clone();
        };
        // The authorization endpoint's origin, and the end-session
        // endpoint's when it differs (D39: the signed-out page's form posts
        // there).
        let mut origins: Vec<String> = Vec::new();
        for o in [cf.form_action_origin(), cf.end_session_origin()]
            .into_iter()
            .flatten()
        {
            if login::safe_origin(&o) && !origins.contains(&o) {
                origins.push(o);
            }
        }
        if origins.is_empty() {
            return self.csp.clone();
        }
        HeaderValue::from_str(&csp_with_form_action(&origins.join(" ")))
            .unwrap_or_else(|_| self.csp.clone())
    }
}

/// The CSP with `form-action 'self' <origins>` (space-separated).
pub fn csp_with_form_action(origin: &str) -> String {
    CSP.replace(
        "form-action 'self'",
        &format!("form-action 'self' {origin}"),
    )
}

/// A signed-in request.
#[derive(Debug)]
pub(crate) struct Signed {
    pub(crate) principal: Principal,
    pub(crate) csrf: [u8; 32],
}

impl Signed {
    /// The name the frame shows.
    pub(crate) fn display(&self) -> &str {
        if self.principal.display.is_empty() {
            self.principal.id.as_str()
        } else {
            &self.principal.display
        }
    }
}

// ------------------------------------------------------------------ assets

/// The embedded assets: `(name, content type, bytes)`.
const ASSETS: [(&str, &str, &[u8]); 3] = [
    (
        "app.css",
        "text/css; charset=utf-8",
        include_bytes!("assets/app.css"),
    ),
    (
        "app.js",
        "text/javascript; charset=utf-8",
        include_bytes!("assets/app.js"),
    ),
    (
        "icon.svg",
        "image/svg+xml",
        include_bytes!("assets/icon.svg"),
    ),
];

/// `(name, hash)` of every asset: BLAKE3, 16 hex characters.
fn asset_hashes() -> &'static [(&'static str, String); 3] {
    static H: OnceLock<[(&'static str, String); 3]> = OnceLock::new();
    H.get_or_init(|| {
        ASSETS.map(|(name, _, bytes)| (name, blake3::hash(bytes).to_hex()[..16].to_string()))
    })
}

/// The served path of each asset.
pub fn asset_paths() -> AssetPaths {
    let path = |n: &str| {
        let (name, h) = asset_hashes()
            .iter()
            .find(|(name, _)| *name == n)
            .expect("asset");
        format!("/assets/{h}/{name}")
    };
    AssetPaths {
        css: path("app.css"),
        js: path("app.js"),
        icon: path("icon.svg"),
    }
}

/// The embedded asset sources, for the tests' grep checks.
pub fn asset_sources() -> Vec<(&'static str, &'static [u8])> {
    ASSETS.iter().map(|(n, _, b)| (*n, *b)).collect()
}

async fn asset(Path((hash, name)): Path<(String, String)>) -> Response {
    let hit = ASSETS
        .iter()
        .zip(asset_hashes().iter())
        .find(|((n, _, _), (_, h))| *n == name && *h == hash);
    match hit {
        Some(((_, ct, bytes), _)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static(ct)),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=31536000, immutable"),
                ),
            ],
            *bytes,
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )],
            "not found",
        )
            .into_response(),
    }
}

// --------------------------------------------------------------- responses

/// An HTML page.
pub(crate) fn page(status: u16, body: String) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

/// Run `f` on the blocking pool through [`crate::http::run_tools`]
/// (transport `ui`), with a caller that adds up the wall time of each tool
/// call (§17.6 R12): the call itself and its log line, not the wait for
/// the blocking pool. Returns `f`'s value (or the pool's failure) and that
/// time.
pub(crate) async fn run_timed<T, F>(
    st: &UiState,
    p: Principal,
    f: F,
) -> (Result<T, crate::error::ToolError>, Duration)
where
    T: Send + 'static,
    F: FnOnce(&mut crate::http::ToolCaller<'_>) -> T + Send + 'static,
{
    let r = crate::http::run_tools(st.core.clone(), st.log.clone(), "ui", p, move |call| {
        let mut tool = Duration::ZERO;
        let out = {
            let mut timed = |name: &str, args: &serde_json::Value| {
                let t = Instant::now();
                let r = call(name, args);
                tool += t.elapsed();
                r
            };
            f(&mut timed)
        };
        (out, tool)
    })
    .await;
    match r {
        Ok((v, d)) => (Ok(v), d),
        Err(e) => (Err(e), Duration::ZERO),
    }
}

/// Whether signed-in pages send `Server-Timing` (§17.6, Q4). Off: on
/// `/explain` (and `/search` with no ref in scope) the tool's time is
/// mostly pre-ACL planning over the whole index, and the header would hand
/// it to a UI reader as a clean number, network noise removed. `total`
/// alone carries nearly the same figure there, so dropping only `tool`
/// would not close it. Undecided (Q4); until it is decided, fail closed.
pub(crate) const SEND_SERVER_TIMING: bool = false;

/// `r` with `Server-Timing: tool;dur=<ms>, total;dur=<ms>` (§17.6), unless
/// it is a redirect or [`SEND_SERVER_TIMING`] is off. Only signed-in page
/// handlers call this.
pub(crate) fn timed(mut r: Response, started: Instant, tool: Duration) -> Response {
    if !SEND_SERVER_TIMING || r.status().is_redirection() {
        return r;
    }
    let v = format!(
        "tool;dur={}, total;dur={}",
        tool.as_millis(),
        started.elapsed().as_millis()
    );
    if let Ok(v) = HeaderValue::from_str(&v) {
        r.headers_mut().insert("server-timing", v);
    }
    r
}

/// A 303 to a relative URL built by [`url`].
pub(crate) fn see_other(location: &str) -> Response {
    let mut r = StatusCode::SEE_OTHER.into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        r.headers_mut().insert(header::LOCATION, v);
    }
    r
}

/// A fixed page with a constant message: the same bytes for every request
/// that gets it.
pub(crate) fn fixed(st: &UiState, status: u16, title: &'static str, msg: &'static str) -> Response {
    let mut h = html::Html::new();
    html::open(
        &mut h,
        &html::Frame {
            title,
            ..Default::default()
        },
        &st.assets,
    );
    h.raw("<h1>")
        .raw(title)
        .raw("</h1><p>")
        .raw(msg)
        .raw("</p>");
    html::close(&mut h);
    page(status, h.finish())
}

/// The uniform signed-out answer (§6.3): 303 to the sign-in page with a
/// return URL rebuilt from the request's own route and parameters. No
/// cookie is set and nothing is looked up.
pub(crate) fn signed_out(uri: &axum::http::Uri) -> Response {
    let target = match uri.query() {
        Some(q) => format!("{}?{q}", uri.path()),
        None => uri.path().to_string(),
    };
    let back = url::return_to(&target);
    if back == "/" {
        see_other("/login")
    } else {
        see_other(&url::link("/login", &[("return_to", &back)]))
    }
}

/// Why a page has no session ([`require_session`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoSession {
    /// Signed out: the uniform redirect to the sign-in page.
    SignedOut,
    /// The authenticator could not read its state (R124): the session is
    /// kept and the page answers the fixed 503 page.
    Unavailable,
}

impl NoSession {
    /// The page's answer.
    pub(crate) fn answer(self, st: &UiState, uri: &axum::http::Uri) -> Response {
        match self {
            NoSession::SignedOut => signed_out(uri),
            NoSession::Unavailable => unavailable(st),
        }
    }
}

/// The fixed 503 page of an authenticator that could not read its state
/// (R124): the same bytes on every page and on the sign-in form.
pub(crate) fn unavailable(st: &UiState) -> Response {
    fixed(
        st,
        503,
        "Temporarily unavailable",
        "The server cannot check sign-ins right now. Try again shortly.",
    )
}

/// The request's session, re-authenticated through the bearer path's own
/// `authenticate_header`. A missing cookie, an unknown or expired id, a
/// refused token and a token that now names another principal are all
/// [`NoSession::SignedOut`]; the last two also end the session. An
/// authenticator that could not decide ([`AuthError::Unavailable`]) keeps
/// the session: [`NoSession::Unavailable`].
pub(crate) fn require_session(st: &UiState, headers: &HeaderMap) -> Result<Signed, NoSession> {
    let id = session_cookie(st, headers).ok_or(NoSession::SignedOut)?;
    let live = st.store.lookup(id).ok_or(NoSession::SignedOut)?;
    let header = format!("Bearer {}", live.token.expose());
    match st.auth.authenticate_header(Some(&header)) {
        Ok(p) if p == live.principal => Ok(Signed {
            principal: p,
            csrf: live.csrf,
        }),
        Err(AuthError::Unavailable) => Err(NoSession::Unavailable),
        _ => {
            st.store.remove(id);
            Err(NoSession::SignedOut)
        }
    }
}

pub(crate) fn cookie_values(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
}

pub(crate) fn session_cookie<'a>(st: &UiState, headers: &'a HeaderMap) -> Option<&'a str> {
    cookie(cookie_values(headers), &st.cookies.session)
}

pub(crate) fn login_cookie<'a>(st: &UiState, headers: &'a HeaderMap) -> Option<&'a str> {
    cookie(cookie_values(headers), &st.cookies.login)
}

// ------------------------------------------------------------------ guards

fn one_header(h: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut it = h.get_all(name).iter();
    let v = it.next()?;
    if it.next().is_some() {
        return None;
    }
    v.to_str().ok()
}

/// The fetch-metadata policy on page GETs (§2.4): a cross-site or
/// same-site request is served only as a top-level document navigation.
/// Absent headers are allowed.
fn fetch_metadata_ok(h: &HeaderMap) -> bool {
    let site = h.get("sec-fetch-site").and_then(|v| v.to_str().ok());
    match site {
        Some("cross-site") | Some("same-site") => {
            h.get("sec-fetch-mode").and_then(|v| v.to_str().ok()) == Some("navigate")
                && h.get("sec-fetch-dest").and_then(|v| v.to_str().ok()) == Some("document")
        }
        _ => true,
    }
}

/// The refusal for a loopback name that is another way to write the public
/// address (R125): the same 400, and the page names the address to use. It
/// is built from the configured `public_url` only, never from the request.
fn alias_refused(st: &UiState) -> Response {
    let mut h = html::Html::new();
    html::open(
        &mut h,
        &html::Frame {
            title: "Bad request",
            ..Default::default()
        },
        &st.assets,
    );
    h.raw("<h1>Bad request</h1><p>This address is not served here. Open ")
        .text(st.public.origin())
        .raw(" instead.</p>");
    html::close(&mut h);
    page(400, h.finish())
}

/// R159: a page `GET` or `HEAD` on `localhost` (any case, the public
/// URL's port) with a loopback public URL answers `302` to the same path
/// and query on the public URL. Before the fetch-metadata check, the
/// session and CSRF: no cookie is read or set. The `Location` is the
/// configured origin followed by the request's origin-form target, which
/// must start with one `/`; an absolute-form target (or HTTP/2
/// `:authority`) or a `//` path gets no redirect. The body is fixed.
fn localhost_redirect(st: &UiState, host: &str, req: &Request) -> Option<Response> {
    if !(req.method() == Method::GET || req.method() == Method::HEAD)
        || !st.public.localhost_redirects(host)
    {
        return None;
    }
    let uri = req.uri();
    if uri.scheme().is_some() || uri.authority().is_some() {
        return None;
    }
    let target = uri.path_and_query()?.as_str();
    if !target.starts_with('/') || target.starts_with("//") {
        return None;
    }
    let location = HeaderValue::from_str(&format!("{}{target}", st.public.origin())).ok()?;
    let mut r = (
        StatusCode::FOUND,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        "Moved to the server's public address.\n",
    )
        .into_response();
    r.headers_mut().insert(header::LOCATION, location);
    Some(r)
}

async fn guard(State(st): State<Arc<UiState>>, req: Request, next: Next) -> Response {
    let host = one_header(req.headers(), header::HOST);
    let mut r = if host != Some(st.public.authority()) {
        if let Some(r) = host.and_then(|h| localhost_redirect(&st, h, &req)) {
            r
        } else if host.is_some_and(|h| st.public.is_loopback_alias(h)) {
            alias_refused(&st)
        } else {
            fixed(&st, 400, "Bad request", "This address is not served here.")
        }
    } else if (req.method() == Method::GET || req.method() == Method::HEAD)
        && !req.uri().path().starts_with("/assets/")
        && !fetch_metadata_ok(req.headers())
    {
        fixed(&st, 403, "Forbidden", "This request was refused.")
    } else {
        let who = session_cookie(&st, req.headers()).and_then(|id| st.store.who(id));
        let r = next.run(req).await;
        match who {
            Some(who) => crate::http::until_sent(&st.core, &who, r)
                .await
                .unwrap_or_else(|_| {
                    fixed(
                        &st,
                        429,
                        "Too many open pages",
                        "The server holds as many unread pages for you as it can. Try again \
                         shortly.",
                    )
                }),
            // Signed out: a small fixed page, a redirect or an asset.
            None => r,
        }
    };
    let h = r.headers_mut();
    h.insert(header::CONTENT_SECURITY_POLICY, st.csp());
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    if st.public.secure() {
        h.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000"),
        );
    }
    if !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        h.insert(header::VARY, HeaderValue::from_static("Cookie"));
    }
    r
}

/// The CSP of static mode (§6.2).
pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
                       form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

async fn root(State(st): State<Arc<UiState>>, req: Request) -> Response {
    match require_session(&st, req.headers()) {
        Ok(_) => see_other("/search"),
        Err(n) => n.answer(&st, req.uri()),
    }
}

/// The UI routes (design §2.4), with their own guard layer and no
/// fallback of their own: any other path keeps the API router's answer.
pub fn routes(
    core: Arc<Core>,
    auth: Arc<dyn Authenticator>,
    log: Option<Arc<QueryLog>>,
    cfg: &UiConfig,
) -> Router {
    let st = Arc::new(UiState {
        core,
        auth,
        log,
        cookies: Cookies::new(cfg.public_url.secure(), cfg.public_url.port()),
        public: cfg.public_url.clone(),
        store: Store::new(cfg.clock.clone(), cfg.limits),
        assets: asset_paths(),
        code_flow: cfg.code_flow.clone(),
        exchanges: Arc::new(tokio::sync::Semaphore::new(
            cfg.max_concurrent_exchanges.max(1),
        )),
        csp: HeaderValue::from_static(CSP),
    });
    let mut r = Router::new();
    if cfg.code_flow.is_some() {
        r = r.route("/auth/callback", get(login::callback));
    }
    // History pages (S3) only when the tool set serves history: with it
    // off these paths keep the API router's answer, as any unknown path.
    if st.core.toolset().has_history() {
        r = r
            .route("/commits", get(commits::commits_page))
            .route("/commit", get(commits::commit_page))
            .route("/history", get(history::history_page))
            .route("/blame", get(history::blame_page));
    }
    r.route("/", get(root))
        .route("/search", get(search::search_page))
        .route("/file", get(file::file_page))
        .route("/repos", get(browse::repos_page))
        .route("/tree", get(browse::tree_page))
        .route("/compare", get(compare::compare_page))
        .route("/symbol", get(symbol::symbol_page))
        .route("/find", get(find::find_page))
        .route("/explain", get(explain::explain_page))
        .route("/login", get(login::login_page).post(login::login_post))
        .route("/logout", axum::routing::post(login::logout_post))
        .route("/assets/{hash}/{name}", get(asset))
        .layer(middleware::from_fn_with_state(st.clone(), guard))
        .with_state(st)
}

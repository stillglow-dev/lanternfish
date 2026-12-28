//! Transports (design §9): HTTP/JSON at `POST /v1/tools/<tool>` and MCP
//! Streamable HTTP at `/mcp`, in one axum router, plus `GET /healthz`.
//!
//! - **Auth before the body.** One middleware authenticates every route
//!   except `/healthz` from `Authorization: Bearer <token>` only, before
//!   any body is read, and puts the [`Principal`] in the request
//!   extensions. A missing header, a malformed header and an unknown token
//!   all get the identical 401.
//! - **Host first (R128).** Every route but `/healthz` and the RFC 9728
//!   document (the API, `/mcp`, the UI's pages and unknown paths) checks
//!   `Host` against [`HttpConfig::allowed_hosts`] plus the UI's public
//!   authority before anything else: before the `Origin` check, the token
//!   and the body (DNS-rebinding defense). A refused `Host` gets one fixed
//!   `403 forbidden_host`, a function of the `Host` header alone, so it
//!   says nothing about tokens, routes or repositories.
//! - **Origin.** A present `Origin` header must be in the configured
//!   allowlist (DNS-rebinding defense); absence is allowed for non-browser
//!   clients.
//! - **Stateless MCP.** `/mcp` runs rmcp's Streamable HTTP service without
//!   sessions (JSON responses; `GET`/`DELETE` are 405). Every request is
//!   authenticated on its own, so no session id can carry a principal.
//! - **`Lanternfish-Answer: text`** on a `/mcp` request asks for the text of
//!   an answer alone: [`mcp_result_in_form`] then leaves `structuredContent`
//!   out of a successful answer whose text says all of it
//!   ([`tools::text_alone`]). Any other value, every error, every answer
//!   of a frozen arm ([`AnswerForm::on`]) and `/v1/tools` are unchanged.
//! - Both transports call [`tools::call`] on a blocking thread; dropping
//!   the request (client disconnect) or an MCP cancel sets the
//!   [`CancelToken`].
//! - `POST /api/search` is the Zoekt-shaped harness endpoint
//!   ([`crate::zoekt_api`]), behind the same auth.
//! - **Per-principal in-flight caps** ([`crate::admission::InFlight`], D46
//!   item 1) admit every tool call (in [`tools::call_as`], so `/v1`,
//!   `/mcp` and the web UI alike) and every `/api/search` request, on the
//!   blocking thread that runs it: a client that hangs up keeps its slot
//!   until the cancelled work has stopped. Over the cap: `overloaded`,
//!   `429` with `Retry-After` over HTTP, the same tool error over MCP.
//! - Every call on the three surfaces goes to the opt-in
//!   [`QueryLog`] when one is configured, and to the core's
//!   [`crate::tool_metrics`] counters always.
//! - `GET /v1/identity` (authenticated, AllVisible servers only) reports
//!   the corpus and engine identity as hashes ([`crate::identity`]).
//! - `GET /v1/whoami` (authenticated, every server and state) reports the
//!   caller's own principal id, kind and credential expiries (the
//!   principal's and the token's), nothing else (R124). Not in the OpenAPI document yet (deferred to R92's re-bless).
//! - `GET /healthz` is unauthenticated and answers `ok`, or
//!   `refresh_failing` (503) while index refreshes fail; nothing else.
//! - With [`HttpConfig::resource_metadata`] set (the daemon in OIDC mode
//!   with `auth.oidc.resource`), the RFC 9728 document is served
//!   unauthenticated beside `/healthz` ([`crate::resource_meta`]), and
//!   every 401 carries `resource_metadata` in its one constant challenge.
//!   Unset (static tokens, the dev binary): no document, and the challenge
//!   is plain `Bearer`.
//! - With [`HttpConfig::ui`] set, the browser UI's routes ([`crate::web`])
//!   are merged after the bearer layer, with their own session guard: a
//!   cookie never authenticates an API route and a bearer header never
//!   authenticates a UI route. With `None` the router is exactly the API.

use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::{Bytes, HttpBody};
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CompleteRequestParams, CompleteResult,
    ContentBlock, Implementation, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler};
use serde_json::{Value, json};

use crate::admission::CancelToken;
use crate::core::Core;
use crate::error::{ErrorCode, ToolError};
use crate::identity::{self, IdentityInfo};
use crate::principal::{Authenticator, Principal, PrincipalId};
use crate::query_log::{Entry, LogOutcome, QueryLog, class_of};
use crate::resource_meta::ResourceMetadata;
use crate::tool_metrics::Outcome;
use crate::tools::{self, AnswerForm};
use crate::zoekt_api;

/// The default request body limit (both transports); a deployment sets
/// its own in [`HttpConfig::max_body_bytes`].
pub const MAX_BODY_BYTES: usize = 64 << 10;

/// Transport configuration.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// The opt-in query log (`None`: off).
    pub query_log: Option<Arc<QueryLog>>,
    /// Browser origins allowed to call (`scheme://host[:port]`). A request
    /// with any other `Origin` is refused; no `Origin` is allowed.
    pub allowed_origins: Vec<String>,
    /// `Host` values every route but `/healthz` and the RFC 9728 document
    /// accepts (hostnames, any port; or `host:port`, that port only),
    /// besides the UI's public authority when the UI is on. Empty: only
    /// that authority (no UI: every `Host` is refused).
    pub allowed_hosts: Vec<String>,
    /// What `GET /v1/identity` reports (`None`: the route answers the
    /// fixed refusal).
    pub identity: Option<Arc<IdentityInfo>>,
    /// The browser UI (`None`: off, the default).
    pub ui: Option<crate::web::UiConfig>,
    /// Request body limit in bytes (REST, `/api/search` and MCP).
    pub max_body_bytes: usize,
    /// `/api/search`'s partial-results policy (default: `error`,
    /// relaxable per request).
    pub api_search: zoekt_api::ApiSearchPolicy,
    /// RFC 9728 metadata to serve and name in the 401 challenge (`None`:
    /// no document, challenge `Bearer`).
    pub resource_metadata: Option<Arc<ResourceMetadata>>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        HttpConfig {
            query_log: None,
            allowed_origins: Vec::new(),
            allowed_hosts: LOOPBACK_HOSTS.iter().map(|h| h.to_string()).collect(),
            identity: None,
            ui: None,
            max_body_bytes: MAX_BODY_BYTES,
            api_search: zoekt_api::ApiSearchPolicy::default(),
            resource_metadata: None,
        }
    }
}

#[derive(Debug, Clone)]
struct AppState {
    core: Arc<Core>,
    auth: Arc<dyn Authenticator>,
    origins: Arc<Vec<String>>,
    log: Option<Arc<QueryLog>>,
    identity: Option<Arc<IdentityInfo>>,
    max_body: usize,
    api_search: zoekt_api::ApiSearchPolicy,
    challenge: HeaderValue,
}

/// Sets the token when dropped: a dropped handler future (client gone)
/// cancels the work on the blocking pool.
struct CancelOnDrop(CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// One tool call, its query-log line and its operator metrics, on the
/// calling thread: the body that [`run_tool`] and [`run_tools`] run on the
/// blocking pool. Public so tests can drive it with their own
/// [`CancelToken`].
pub fn call_logged(
    core: &Core,
    log: Option<&QueryLog>,
    transport: &'static str,
    p: &Principal,
    tool: &str,
    args: &Value,
    cancel: CancelToken,
) -> Result<tools::ToolOutput, ToolError> {
    let form = AnswerForm::Both;
    call_logged_in_form(core, log, transport, p, tool, args, cancel, form)
}

/// [`call_logged`] for a caller that asked for `form`.
#[expect(clippy::too_many_arguments, reason = "call_logged's, and the form")]
pub fn call_logged_in_form(
    core: &Core,
    log: Option<&QueryLog>,
    transport: &'static str,
    p: &Principal,
    tool: &str,
    args: &Value,
    cancel: CancelToken,
    form: AnswerForm,
) -> Result<tools::ToolOutput, ToolError> {
    let started = Instant::now();
    // Measured here, on the thread that runs the call, so a dropped
    // request still finishes and counts once (`cancelled`), and a panic
    // counts once (`internal`) when `call` drops.
    let call = core.tool_metrics().start(transport, tool);
    let r = tools::call_in_form(core, p, tool, args, cancel, transport == "ui", form);
    let overloaded = matches!(&r, Err(e) if e.code == ErrorCode::Overloaded);
    if let Some(call) = call {
        if overloaded {
            call.refused(tools::admission_class(core, tool, args));
        }
        call.finish(Outcome::of(&r));
    }
    if let Some(log) = log {
        // A refusal over the cap logs the class the cap used, so an
        // operator sees which cap was hit; other outcomes keep the log's
        // own class.
        let class = if overloaded {
            tools::admission_class(core, tool, args).as_str()
        } else {
            class_of(tool, args)
        };
        log.record(&Entry {
            principal: p,
            transport,
            tool,
            class,
            args,
            outcome: &LogOutcome::of(&r),
            elapsed: started.elapsed(),
        });
    }
    r
}

/// Run one tool call on the blocking pool, and log it when a query log
/// is configured. The web UI calls this too (transport `ui`), so its reads
/// go through the same dispatcher, gating, cancel-on-drop and log.
#[expect(clippy::too_many_arguments, reason = "a call, and the form")]
pub(crate) async fn run_tool(
    core: Arc<Core>,
    log: Option<Arc<QueryLog>>,
    transport: &'static str,
    p: Principal,
    tool: String,
    args: Value,
    cancel: CancelToken,
    form: AnswerForm,
) -> Result<tools::ToolOutput, ToolError> {
    let c = cancel.clone();
    let _guard = CancelOnDrop(cancel);
    tokio::task::spawn_blocking(move || {
        call_logged_in_form(&core, log.as_deref(), transport, &p, &tool, &args, c, form)
    })
    .await
    .unwrap_or_else(|_| Err(ToolError::internal()))
}

/// A sequence of tool calls for one request, as one principal.
pub type ToolCaller<'a> = dyn FnMut(&str, &Value) -> Result<Value, ToolError> + 'a;

/// Run `f` on the blocking pool with a caller that makes each tool call
/// through [`call_logged`] (one query-log line per call) and returns the
/// structured envelope. Dropping the future (client gone) cancels every
/// call `f` has yet to finish. The web UI's file view uses this to read
/// several windows and the ref list under one snapshot token.
pub(crate) async fn run_tools<T, F>(
    core: Arc<Core>,
    log: Option<Arc<QueryLog>>,
    transport: &'static str,
    p: Principal,
    f: F,
) -> Result<T, ToolError>
where
    T: Send + 'static,
    F: FnOnce(&mut ToolCaller<'_>) -> T + Send + 'static,
{
    let cancel = CancelToken::new();
    let c = cancel.clone();
    let _guard = CancelOnDrop(cancel);
    tokio::task::spawn_blocking(move || {
        let mut call = |tool: &str, args: &Value| {
            call_logged(&core, log.as_deref(), transport, &p, tool, args, c.clone())
                .map(|o| o.structured)
        };
        f(&mut call)
    })
    .await
    .map_err(|_| crate::oplog::internal_at("http.blocking_task", "task_failed"))
}

/// The `Retry-After` of a `429` (whole seconds, rounded up).
fn retry_after() -> HeaderValue {
    HeaderValue::from(crate::admission::RETRY_AFTER_MS.div_ceil(1000))
}

/// The response of a tool error: its status ([`tools::http_status`]) and
/// `{"error": …}`, with `Retry-After` on a `429`.
fn tool_error_response(e: &ToolError) -> Response {
    let status = StatusCode::from_u16(tools::http_status(e.code))
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut r = json_response(status, &e.to_json());
    if status == StatusCode::TOO_MANY_REQUESTS {
        r.headers_mut().insert(header::RETRY_AFTER, retry_after());
    }
    r
}

fn json_response(status: StatusCode, v: &Value) -> Response {
    let body = serde_json::to_vec(v).unwrap_or_default();
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response()
}

/// The one 401: the same body for every cause, and the same challenge
/// (`challenge`, fixed per server).
fn unauthorized(challenge: &HeaderValue) -> Response {
    let mut r = json_response(
        StatusCode::UNAUTHORIZED,
        &json!({"error": {"code": "unauthorized"}}),
    );
    r.headers_mut()
        .insert(header::WWW_AUTHENTICATE, challenge.clone());
    r
}

/// The `WWW-Authenticate` value of every 401 under `cfg`.
fn challenge_of(cfg: &HttpConfig) -> HeaderValue {
    match &cfg.resource_metadata {
        Some(m) => m.challenge().clone(),
        None => HeaderValue::from_static("Bearer"),
    }
}

/// Mount the RFC 9728 document (when configured) beside `/healthz`:
/// after the bearer layer, so no authentication, origin or body check
/// applies, and the listener's limits and timeouts do. The bytes are
/// fixed at build time.
fn with_resource_metadata<S>(r: Router<S>, cfg: &HttpConfig) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let Some(m) = cfg.resource_metadata.clone() else {
        return r;
    };
    let body = Bytes::copy_from_slice(m.body());
    m.paths().iter().fold(r, |r, p| {
        let body = body.clone();
        r.route(
            p,
            get(move || async move {
                (
                    [
                        (
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        ),
                        (
                            header::ACCESS_CONTROL_ALLOW_ORIGIN,
                            HeaderValue::from_static("*"),
                        ),
                    ],
                    body,
                )
            })
            .options(metadata_preflight),
        )
    })
}

/// The answer to an `OPTIONS` preflight of the metadata document: any
/// origin, `GET` only (`HEAD` and `OPTIONS` are the implicit ones), no
/// credentials (`Access-Control-Allow-Credentials` is never sent). The
/// document is public and fixed, so nothing here depends on the request.
/// Only the metadata routes use it: no other route answers a preflight.
async fn metadata_preflight() -> Response {
    (
        StatusCode::NO_CONTENT,
        [
            (
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            ),
            (
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, HEAD, OPTIONS"),
            ),
            // `*` does not cover `Authorization` (Fetch standard), so the
            // headers a browser MCP client may send are named.
            (
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Authorization, Content-Type, MCP-Protocol-Version"),
            ),
            (
                header::ACCESS_CONTROL_MAX_AGE,
                HeaderValue::from_static("86400"),
            ),
        ],
    )
        .into_response()
}

// ---- Host (R128) ----------------------------------------------------------

/// The UI's public authority as an allowlist entry, and whether it writes
/// out its scheme's default port (`https://x.test:443`): a browser then
/// sends `Host: x.test`, which must match it too.
fn ui_entry(cfg: &HttpConfig) -> Option<(String, bool)> {
    let ui = cfg.ui.as_ref()?;
    let a = ui.public_url.authority();
    let default = if ui.public_url.secure() { 443 } else { 80 };
    let explicit_default = request_authority(a).is_some_and(|(_, p)| p == Some(default));
    Some((a.to_string(), explicit_default))
}

/// The allowed `Host` values as rmcp takes them (its own check on `/mcp`,
/// behind [`check_host`]): [`HttpConfig::allowed_hosts`] and, with the UI
/// on, its public authority, added here only (the daemon does not list
/// it). A public URL with an explicit default port adds its bare host as
/// well, so rmcp never refuses a portless `Host` the layer let through;
/// the layer itself keeps that entry to the default port.
fn host_entries(cfg: &HttpConfig) -> Vec<String> {
    let mut v = cfg.allowed_hosts.clone();
    if let Some((a, explicit_default)) = ui_entry(cfg) {
        if explicit_default && let Some((h, _)) = request_authority(&a) {
            v.push(h);
        }
        v.push(a);
    }
    v
}

/// A host name, ASCII-lowercased, IPv6 brackets removed, and an optional
/// port: the form both sides of the comparison take.
type Authority = (String, Option<u16>);

fn normalize_host(h: &str) -> String {
    h.trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

/// A request's authority: `None` for anything but a plain `host[:port]`
/// (empty, unparsable, carrying user info, or a port that is not decimal
/// digits fitting a `u16`: `http` accepts `127.0.0.1:notaport` and reports
/// no port, which would then match a bare entry).
fn request_authority(s: &str) -> Option<Authority> {
    if s.is_empty() || s.contains('@') {
        return None;
    }
    let a = axum::http::uri::Authority::try_from(s).ok()?;
    if a.host().is_empty() {
        return None;
    }
    let port = match a.as_str().strip_prefix(a.host())? {
        "" => None,
        p => {
            let d = p.strip_prefix(':')?;
            if d.is_empty() || !d.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(d.parse::<u16>().ok()?)
        }
    };
    Some((normalize_host(a.host()), port))
}

/// One allowlist entry: a host, the port it requires (`None`: any), and
/// whether a request without a port matches too (the UI's public URL with
/// its default port written out).
#[derive(Debug)]
struct HostEntry {
    host: String,
    port: Option<u16>,
    portless_too: bool,
}

impl HostEntry {
    fn parse(e: &str, portless_too: bool) -> HostEntry {
        let (host, port) = request_authority(e).unwrap_or_else(|| (normalize_host(e), None));
        HostEntry {
            host,
            port,
            portless_too,
        }
    }

    fn matches(&self, (host, port): &Authority) -> bool {
        *host == self.host
            && match self.port {
                None => true,
                Some(p) => *port == Some(p) || (self.portless_too && port.is_none()),
            }
    }
}

/// The allowlist, parsed once per router. An entry is matched as rmcp
/// matches it: the host exactly (after normalizing), and the port only
/// when the entry names one. A bare IPv6 entry (`::1`) is a host.
#[derive(Debug, Clone)]
struct HostAllowlist(Arc<Vec<HostEntry>>);

impl HostAllowlist {
    fn of(cfg: &HttpConfig) -> Self {
        let mut v: Vec<HostEntry> = cfg
            .allowed_hosts
            .iter()
            .map(|e| e.trim())
            .filter(|e| !e.is_empty())
            .map(|e| HostEntry::parse(e, false))
            .collect();
        if let Some((a, explicit_default)) = ui_entry(cfg) {
            v.push(HostEntry::parse(&a, explicit_default));
        }
        HostAllowlist(Arc::new(v))
    }

    fn allowed(&self, a: &Authority) -> bool {
        self.0.iter().any(|e| e.matches(a))
    }

    /// At most one `Host` header, and every authority the request names
    /// allowed: the `Host` header's and, when the request target carries
    /// one (absolute-form, which RFC 9112 §3.2.2 says takes precedence, or
    /// HTTP/2's `:authority`), the target's. At least one must be present.
    /// Anything else is refused: fail closed.
    fn allows(&self, req: &Request) -> bool {
        let mut hs = req.headers().get_all(header::HOST).iter();
        let host = match (hs.next(), hs.next()) {
            (None, _) => None,
            (Some(h), None) => match h.to_str().ok().and_then(request_authority) {
                Some(a) => Some(a),
                None => return false,
            },
            (Some(_), Some(_)) => return false,
        };
        let target = match req.uri().authority() {
            None => None,
            Some(a) => match request_authority(a.as_str()) {
                Some(a) => Some(a),
                None => return false,
            },
        };
        if host.is_none() && target.is_none() {
            return false;
        }
        host.iter().chain(target.iter()).all(|a| self.allowed(a))
    }
}

/// The loopback names every listener allows by default (R128): the
/// default [`HttpConfig::allowed_hosts`], and the tokenless operator
/// listener's list (R129).
pub const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// R128's `Host` layer around another router (R129: the daemon's operator
/// listener without `ops.token`): every route and the fallback of `r`
/// answer the one fixed `403 forbidden_host` for a `Host` outside
/// `hosts`, matched exactly as on the query listener. Routes added to the
/// result afterwards (`/healthz`) stay outside it. An empty list refuses
/// every `Host` (fail closed).
pub fn with_host_check<S>(r: Router<S>, hosts: &[String]) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let list = HostAllowlist(Arc::new(
        hosts
            .iter()
            .map(|e| e.trim())
            .filter(|e| !e.is_empty())
            .map(|e| HostEntry::parse(e, false))
            .collect(),
    ));
    r.layer(middleware::from_fn_with_state(list, check_host))
}

/// The one refusal of a `Host` outside the allowlist, on every route it
/// guards: fixed bytes, no challenge, nothing from the request.
fn forbidden_host() -> Response {
    json_response(
        StatusCode::FORBIDDEN,
        &json!({"error": {"code": "forbidden_host"}}),
    )
}

/// The outermost layer of every guarded route: the `Host` check runs
/// before the `Origin` check, the token and the body.
async fn check_host(State(hosts): State<HostAllowlist>, req: Request, next: Next) -> Response {
    if hosts.allows(&req) {
        next.run(req).await
    } else {
        forbidden_host()
    }
}

fn auth_header(h: &HeaderMap) -> Result<Option<&str>, ()> {
    match h.get(header::AUTHORIZATION) {
        None => Ok(None),
        Some(v) => v.to_str().map(Some).map_err(|_| ()),
    }
}

async fn authenticate(State(st): State<AppState>, req: Request, next: Next) -> Response {
    check_auth(&st.auth, &st.origins, &st.challenge, req, next).await
}

/// The origin check and bearer authentication of every authenticated
/// route (the serving and the not-ready router share it, so a refusal is
/// the same in both).
async fn check_auth(
    auth: &Arc<dyn Authenticator>,
    origins: &[String],
    challenge: &HeaderValue,
    mut req: Request,
    next: Next,
) -> Response {
    if let Some(o) = req.headers().get(header::ORIGIN) {
        let ok = o.to_str().is_ok_and(|o| origins.iter().any(|a| a == o));
        if !ok {
            return json_response(
                StatusCode::FORBIDDEN,
                &json!({"error": {"code": "forbidden_origin"}}),
            );
        }
    }
    let Ok(h) = auth_header(req.headers()) else {
        return unauthorized(challenge);
    };
    match crate::principal::authenticate_header_waiting(auth.as_ref(), h).await {
        Ok(p) => {
            req.extensions_mut().insert(p);
            next.run(req).await
        }
        // The authenticator could not read its state (R124): not a
        // refusal. The not-ready 503, byte-identical in both routers.
        Err(crate::principal::AuthError::Unavailable) => not_ready_response(),
        Err(crate::principal::AuthError::Unauthorized) => unauthorized(challenge),
    }
}

/// `GET /v1/whoami` (R124, `team-eval.md` §3.1): the caller's own
/// principal id, kind and credential expiry (`null` when none is known),
/// in the same shape in every mode and state. Nothing else. `expires_at`
/// is the principal's end of access (an enrolled token's);
/// `token_expires_at` the presented token's own (an identity provider's
/// access token: its verified `exp`), each unix ms or `null`.
async fn whoami_route(State(st): State<AppState>, req: Request) -> Response {
    whoami(&st.auth, &st.challenge, &req)
}

async fn not_ready_whoami(State(st): State<NotReadyState>, req: Request) -> Response {
    whoami(&st.auth, &st.challenge, &req)
}

fn whoami(auth: &Arc<dyn Authenticator>, challenge: &HeaderValue, req: &Request) -> Response {
    let Some(p) = req.extensions().get::<Principal>() else {
        return unauthorized(challenge);
    };
    json_response(
        StatusCode::OK,
        &json!({
            "principal": p.id.as_str(),
            "kind": p.kind,
            "expires_at": auth.principal_expiry(&p.id),
            "token_expires_at": p.token_expires_at,
        }),
    )
}

async fn tool_route(
    State(st): State<AppState>,
    Path(tool): Path<String>,
    req: Request,
) -> Response {
    let Some(p) = req.extensions().get::<Principal>().cloned() else {
        return unauthorized(&st.challenge);
    };
    let max = st.max_body;
    let body: Bytes = match axum::body::to_bytes(req.into_body(), max).await {
        Ok(b) => b,
        Err(_) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json!({"error": {"code": "cap", "detail": format!("request body over {max} bytes")}}),
            );
        }
    };
    let args: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v @ Value::Object(_)) => v,
            Ok(_) | Err(_) => {
                let e = ToolError::new(ErrorCode::InvalidArgument)
                    .detail("the body must be a JSON object of tool arguments");
                return json_response(StatusCode::BAD_REQUEST, &e.to_json());
            }
        }
    };
    match run_tool(
        st.core.clone(),
        st.log.clone(),
        "http",
        p,
        tool,
        args,
        CancelToken::new(),
        AnswerForm::Both,
    )
    .await
    {
        Ok(o) => json_response(StatusCode::OK, &o.structured),
        Err(e) => tool_error_response(&e),
    }
}

/// A reply, and the room it takes until it was sent.
struct Sent(
    Vec<u8>,
    #[expect(dead_code, reason = "held until it is dropped")] crate::core::Taken,
);

impl AsRef<[u8]> for Sent {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Marks a response whose body counts already.
#[derive(Clone, Copy)]
struct Counted;

/// `r`, a reply to `who`, counted against the memory all callers share
/// until it was sent or the client is gone ([`crate::core::room`]),
/// so what a client leaves unread is bounded. No room: `Err`, the refusal to send instead. A body of unknown length is passed
/// as it is; no route here that answers with content sends one.
pub(crate) async fn until_sent(
    core: &Core,
    who: &PrincipalId,
    r: Response,
) -> Result<Response, ToolError> {
    if r.extensions().get::<Counted>().is_some() {
        return Ok(r);
    }
    let bytes = match r.body().size_hint().exact() {
        None | Some(0) => return Ok(r),
        Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
    };
    let taken = core.take_reply(who, bytes).map_err(|_| {
        core.tool_metrics().reply_refused();
        crate::admission::reply_without_room()
    })?;
    let (parts, body) = r.into_parts();
    let body = axum::body::to_bytes(body, bytes)
        .await
        .map_err(|_| crate::oplog::internal_at("http.reply", "body"))?;
    // A copy of its own size: the buffer it was written to can be twice as
    // large.
    let body = Bytes::from_owner(Sent(body.to_vec(), taken));
    Ok(Response::from_parts(parts, body.into()))
}

/// [`until_sent`] for every reply to an authenticated caller.
async fn count_replies(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let who = req.extensions().get::<Principal>().map(|p| p.id.clone());
    let r = next.run(req).await;
    match who {
        Some(who) => until_sent(&st.core, &who, r)
            .await
            .unwrap_or_else(|e| tool_error_response(&e)),
        None => r,
    }
}

/// `POST /api/search` ([`zoekt_api`]).
async fn api_search_route(State(st): State<AppState>, req: Request) -> Response {
    let Some(p) = req.extensions().get::<Principal>().cloned() else {
        return unauthorized(&st.challenge);
    };
    if st.core.backend_name().is_some() {
        // The harness talks to Zoekt directly; this endpoint runs the
        // lanternfish engine, which an alt-backend server does not serve.
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({"error": "not served with --backend"}),
        );
    }
    // Read before the body consumes the request; only `partial` is used.
    let query = req.uri().query().map(str::to_string);
    let policy = st.api_search;
    let max = st.max_body;
    let body: Bytes = match axum::body::to_bytes(req.into_body(), max).await {
        Ok(b) => b,
        Err(_) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json!({"Error": format!("cap: request body over {max} bytes")}),
            );
        }
    };
    let cancel = zoekt_api::cancel_token(&body);
    let c = cancel.clone();
    let _guard = CancelOnDrop(cancel);
    let core = st.core.clone();
    let log = st.log.clone();
    let started = Instant::now();
    let reply = tokio::task::spawn_blocking(move || {
        let call = core
            .tool_metrics()
            .start("api_search", crate::tool_metrics::API_SEARCH_TOOL);
        let r = zoekt_api::api_search_with(&core, &p, &body, query.as_deref(), &policy, c);
        // A body that is not the request JSON (`log_args` null) is a
        // malformed request, not a search: not counted, like a `/v1` body
        // that is not an object.
        match call {
            Some(call) if !r.log_args.is_null() => {
                if r.outcome.error == Some(ErrorCode::Overloaded.as_str()) {
                    call.refused(crate::admission::Class::Batch);
                }
                call.finish(Outcome::of_api(&r.outcome))
            }
            Some(call) => call.discard(),
            None => {}
        }
        if let Some(log) = &log {
            log.record(&Entry {
                principal: &p,
                transport: "api_search",
                tool: "search",
                class: "batch",
                args: &r.log_args,
                outcome: &r.outcome,
                elapsed: started.elapsed(),
            });
        }
        r
    })
    .await;
    match reply {
        Ok(r) => {
            let status =
                StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut resp = (
                status,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                )],
                Bytes::from_owner(Sent(r.body, r.taken)),
            )
                .into_response();
            if status == StatusCode::OK {
                // Counted before it was made.
                resp.extensions_mut().insert(Counted);
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, retry_after());
            }
            resp
        }
        Err(_) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"Error": "internal"}),
        ),
    }
}

/// `GET /v1/identity` ([`identity`]): behind auth; a fixed 404 refusal
/// unless the server has identity info and serves AllVisible.
async fn identity_route(State(st): State<AppState>) -> Response {
    match st.identity.as_deref() {
        Some(info) if info.all_visible => {
            let core = st.core.clone();
            let info = info.clone();
            match tokio::task::spawn_blocking(move || identity::identity(&core, &info)).await {
                Ok(v) => json_response(StatusCode::OK, &v),
                Err(_) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &ToolError::internal().to_json(),
                ),
            }
        }
        _ => json_response(StatusCode::NOT_FOUND, &identity::refusal()),
    }
}

/// Unauthenticated: `200 ok`, or `503 refresh_failing` while refreshing
/// the index keeps failing (the server still answers from its last good
/// generation). Nothing else: the internal generation moves on private
/// pushes and segment sizes derive from private content, so generation
/// numbers and pin counts go to the operator's log only (design
/// `serving-incremental.md` §5.3, amended).
async fn healthz(State(st): State<AppState>) -> (StatusCode, &'static str) {
    if st.core.refresh_failing_since().is_some() {
        (StatusCode::SERVICE_UNAVAILABLE, "refresh_failing")
    } else {
        (StatusCode::OK, "ok")
    }
}

/// The MCP server: the same tools, through [`tools::call`].
#[derive(Debug, Clone)]
pub struct McpHandler {
    core: Arc<Core>,
    log: Option<Arc<QueryLog>>,
}

impl McpHandler {
    /// A handler over `core`.
    pub fn new(core: Arc<Core>) -> Self {
        McpHandler { core, log: None }
    }

    /// A handler over `core` that logs every call to `log`.
    pub fn with_log(core: Arc<Core>, log: Option<Arc<QueryLog>>) -> Self {
        McpHandler { core, log }
    }

    /// The default arm's `tools/list` tools (not frozen, D44 item 1; pinned
    /// by `tests/golden/tools_list.json`).
    pub fn tools() -> Vec<Tool> {
        as_tools(tools::definitions())
    }

    /// The `tools/list` tools this handler serves (its core's toolset).
    pub fn served_tools(&self) -> Vec<Tool> {
        as_tools(self.core.toolset().definitions())
    }

    /// The `initialize` instructions this handler sends.
    pub fn instructions(&self) -> String {
        self.core.toolset().instructions()
    }
}

fn as_tools(defs: Vec<Value>) -> Vec<Tool> {
    defs.into_iter()
        .map(|d| serde_json::from_value(d).expect("tool definitions are valid MCP tools"))
        .collect()
}

/// The MCP result of a tool outcome: `structuredContent` is the envelope
/// (or the `{"error": …}` object), the text is its rendering; errors are
/// `isError` results the model can read.
pub fn mcp_result(r: Result<tools::ToolOutput, ToolError>) -> CallToolResult {
    match r {
        Ok(o) => {
            let mut c = CallToolResult::success(vec![ContentBlock::text(o.text)]);
            c.structured_content = Some(o.structured);
            c
        }
        Err(e) => {
            let mut c = CallToolResult::error(vec![ContentBlock::text(tools::error_text(&e))]);
            c.structured_content = Some(e.to_json());
            c
        }
    }
}

/// [`mcp_result`] for a caller that asked for `form`: a successful answer
/// whose text says all of it ([`tools::text_alone`]) is sent without
/// `structuredContent`. Every other answer, and every error, is
/// [`mcp_result`]'s.
pub fn mcp_result_in_form(
    form: AnswerForm,
    tool: &str,
    args: &Value,
    r: Result<tools::ToolOutput, ToolError>,
) -> CallToolResult {
    let alone = matches!(&r, Ok(o) if tools::text_alone(form, tool, args, o));
    let mut c = mcp_result(r);
    if alone {
        c.structured_content = None;
    }
    c
}

/// The answers rmcp 3.10 gave to `resources/list`,
/// `resources/templates/list`, `prompts/list` and `completion/complete`
/// (empty results), kept in both handlers. rmcp 3.11 and later (checked
/// on 3.12.1) answer these with JSON-RPC -32601 when the capability is not
/// advertised (rust-sdk #1446). Adopting that would be a change clients
/// can observe, and D54 item 5 (docs/decisions.md) keeps the empty
/// answers (docs/status/rmcp-upgrade.md).
macro_rules! empty_unadvertised_lists {
    () => {
        async fn list_resources(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListResourcesResult, ErrorData> {
            Ok(ListResourcesResult::default())
        }

        async fn list_resource_templates(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListResourceTemplatesResult, ErrorData> {
            Ok(ListResourceTemplatesResult::default())
        }

        async fn list_prompts(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListPromptsResult, ErrorData> {
            Ok(ListPromptsResult::default())
        }

        async fn complete(
            &self,
            _request: CompleteRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CompleteResult, ErrorData> {
            Ok(CompleteResult::default())
        }
    };
}

impl ServerHandler for McpHandler {
    empty_unadvertised_lists!();

    fn get_info(&self) -> ServerConfig {
        let mut c = ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(self.instructions());
        c.server_info = Implementation::new("lanternfish", env!("CARGO_PKG_VERSION"));
        c
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.served_tools().into_iter().find(|t| t.name == name)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        serde_json::from_value(json!({ "tools": self.served_tools() }))
            .map_err(|_| ErrorData::internal_error("tools", None))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Set by the auth middleware; rmcp hands the HTTP request parts
        // to the handler. Without them there is no principal: refuse.
        let parts = context.extensions.get::<axum::http::request::Parts>();
        let Some(p) = parts
            .and_then(|parts| parts.extensions.get::<Principal>())
            .cloned()
        else {
            return Err(ErrorData::internal_error("unauthenticated", None));
        };
        // `Lanternfish-Answer`, from the same request parts: only `/mcp`
        // reads the header, and only for this call.
        let form = parts.map_or(AnswerForm::Both, |parts| {
            let values = parts.headers.get_all(tools::ANSWER_HEADER);
            AnswerForm::of_header(values.iter().map(HeaderValue::as_bytes))
        });
        // A frozen arm keeps both forms: its text is the one it was frozen
        // with.
        let form = form.on(self.core.toolset().arm());
        // An unknown tool is a protocol error (JSON-RPC -32602), not a tool
        // result. The name is the caller's own string, and the set is
        // fixed for the server's life, so the answer depends on the request
        // alone.
        let set = self.core.toolset();
        if !set.contains(request.name.as_ref()) {
            return Err(ErrorData::invalid_params(
                format!("unknown tool; tools: {}", set.names().join(", ")),
                None,
            ));
        }
        let args = request.arguments.map(Value::Object).unwrap_or(json!({}));
        let asked = args.clone();
        let cancel = CancelToken::new();
        let ct = context.ct.clone();
        let on_cancel = cancel.clone();
        let watch = tokio::spawn(async move {
            ct.cancelled().await;
            on_cancel.cancel();
        });
        let r = run_tool(
            self.core.clone(),
            self.log.clone(),
            "mcp",
            p,
            request.name.to_string(),
            args,
            cancel,
            form,
        )
        .await;
        watch.abort();
        Ok(mcp_result_in_form(form, request.name.as_ref(), &asked, r).into())
    }
}

fn mcp_config(cfg: &HttpConfig) -> StreamableHttpServerConfig {
    // rmcp's own `Host` check keeps the same list as [`check_host`], which
    // runs first; it never refuses what the layer let through.
    StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .with_max_request_body_bytes(cfg.max_body_bytes)
        .with_allowed_hosts(host_entries(cfg))
        .with_allowed_origins(cfg.allowed_origins.clone())
        .enforce_origin_validation()
}

/// The router: `/v1/tools/{tool}`, `/v1/identity`, `/api/search` and
/// `/mcp` behind the `Host` check and auth,
/// `/healthz` (and the RFC 9728 document, when configured) open.
pub fn router(core: Arc<Core>, auth: Arc<dyn Authenticator>, cfg: &HttpConfig) -> Router {
    let st = AppState {
        core: core.clone(),
        auth,
        origins: Arc::new(cfg.allowed_origins.clone()),
        log: cfg.query_log.clone(),
        identity: cfg.identity.clone(),
        max_body: cfg.max_body_bytes,
        api_search: cfg.api_search,
        challenge: challenge_of(cfg),
    };
    let mcp_cfg = mcp_config(cfg);
    let ui = cfg
        .ui
        .as_ref()
        .map(|u| crate::web::routes(core.clone(), st.auth.clone(), cfg.query_log.clone(), u));
    let handler = McpHandler::with_log(core, cfg.query_log.clone());
    let mcp = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        mcp_cfg,
    );
    let mut api = Router::new()
        .route("/v1/tools/{tool}", post(tool_route))
        .route(zoekt_api::PATH, post(api_search_route))
        .route("/v1/identity", get(identity_route))
        .route("/v1/whoami", get(whoami_route))
        .nest_service("/mcp", mcp);
    if ui.is_some() {
        // `Router::merge` keeps a fallback only when it was set
        // explicitly; axum's default one is replaced, and with it the
        // bearer layer that wraps it. An explicit fallback with the
        // default's answer (an empty 404), set before the layer, keeps
        // unknown paths answering 401 / 403 / 404 exactly as without the
        // UI (design web-ui §2.4, §13 A4).
        api = api.fallback(|| async { StatusCode::NOT_FOUND });
    }
    let hosts = HostAllowlist::of(cfg);
    let api = api
        .layer(middleware::from_fn_with_state(st.clone(), count_replies))
        .layer(middleware::from_fn_with_state(st.clone(), authenticate))
        .layer(DefaultBodyLimit::max(cfg.max_body_bytes))
        .layer(middleware::from_fn_with_state(hosts.clone(), check_host))
        .route("/healthz", get(healthz));
    let api = with_resource_metadata(api, cfg).with_state(st);
    match ui {
        // Merged after the bearer layer; the UI has no fallback of its
        // own, so unknown paths keep the API's answers. The `Host` layer
        // wraps the UI's own guard, so a foreign `Host` gets the API's
        // refusal there too.
        Some(ui) => api.merge(ui.layer(middleware::from_fn_with_state(hosts, check_host))),
        None => api,
    }
}

// ---- not ready ------------------------------------------------------------

/// The not-ready router's state: authentication only (no index).
#[derive(Debug, Clone)]
struct NotReadyState {
    auth: Arc<dyn Authenticator>,
    origins: Arc<Vec<String>>,
    challenge: HeaderValue,
}

async fn authenticate_not_ready(
    State(st): State<NotReadyState>,
    req: Request,
    next: Next,
) -> Response {
    check_auth(&st.auth, &st.origins, &st.challenge, req, next).await
}

async fn not_ready_route() -> Response {
    not_ready_response()
}

/// The not-ready 503 body (also the answer to an authenticator that could
/// not read its state).
fn not_ready_response() -> Response {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &ToolError::not_ready().to_json(),
    )
}

async fn not_ready_healthz() -> (StatusCode, &'static str) {
    (StatusCode::SERVICE_UNAVAILABLE, "not_ready")
}

/// The MCP server while no generation is servable: `initialize` and
/// `tools/list` answer exactly as the serving handler of the same
/// [`crate::toolset::Toolset`] (they name nothing); every known tool call
/// is the [`ToolError::not_ready`] tool error, and an unknown tool the same
/// protocol error as when serving.
#[derive(Debug, Clone)]
pub struct NotReadyMcp {
    toolset: Arc<crate::toolset::Toolset>,
}

impl NotReadyMcp {
    pub fn new(toolset: Arc<crate::toolset::Toolset>) -> Self {
        NotReadyMcp { toolset }
    }
}

impl ServerHandler for NotReadyMcp {
    empty_unadvertised_lists!();

    fn get_info(&self) -> ServerConfig {
        let mut c = ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(self.toolset.instructions());
        c.server_info = Implementation::new("lanternfish", env!("CARGO_PKG_VERSION"));
        c
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        as_tools(self.toolset.definitions())
            .into_iter()
            .find(|t| t.name == name)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        serde_json::from_value(json!({ "tools": as_tools(self.toolset.definitions()) }))
            .map_err(|_| ErrorData::internal_error("tools", None))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<Principal>())
            .is_none()
        {
            return Err(ErrorData::internal_error("unauthenticated", None));
        }
        if !self.toolset.contains(request.name.as_ref()) {
            return Err(ErrorData::invalid_params(
                format!("unknown tool; tools: {}", self.toolset.names().join(", ")),
                None,
            ));
        }
        Ok(mcp_result(Err(ToolError::not_ready())).into())
    }
}

/// The router of a server with no servable generation yet (a daemon's
/// first build, a format-mismatch rebuild, a restored store;
/// security-gaps §7). The same routes, origin and `Host` checks and
/// authentication as [`router`]: a refused caller gets the same 401, and
/// every authenticated request gets `503 not_ready` (MCP: the tool error),
/// never a partial or empty answer. `/healthz` answers `503 not_ready`;
/// the RFC 9728 document, which names no index state, is served as when
/// serving.
pub fn not_ready_router(
    toolset: crate::toolset::Toolset,
    auth: Arc<dyn Authenticator>,
    cfg: &HttpConfig,
) -> Router {
    let st = NotReadyState {
        auth,
        origins: Arc::new(cfg.allowed_origins.clone()),
        challenge: challenge_of(cfg),
    };
    let handler = NotReadyMcp::new(Arc::new(toolset));
    let mcp = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        mcp_config(cfg),
    );
    let r = Router::new()
        .route("/v1/tools/{tool}", post(not_ready_route))
        .route(zoekt_api::PATH, post(not_ready_route))
        .route("/v1/identity", get(not_ready_route))
        .route("/v1/whoami", get(not_ready_whoami))
        .nest_service("/mcp", mcp)
        .layer(middleware::from_fn_with_state(
            st.clone(),
            authenticate_not_ready,
        ))
        .layer(DefaultBodyLimit::max(cfg.max_body_bytes))
        .layer(middleware::from_fn_with_state(
            HostAllowlist::of(cfg),
            check_host,
        ))
        .route("/healthz", get(not_ready_healthz));
    with_resource_metadata(r, cfg).with_state(st)
}

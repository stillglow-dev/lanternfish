//! The browser UI's OIDC authorization-code flow with PKCE (design
//! `web-ui.md` §5.4): the daemon's implementation of the server's
//! [`web::login::CodeFlow`] seam, next to the bearer authenticator whose
//! principal derivation it reuses.
//!
//! - **Endpoints** come from `[serve.ui.oidc]` (explicit) or from the
//!   discovery document the key set fetcher already reads
//!   ([`super::jwks::DiscoveryCell`]). Both must be https and on the
//!   issuer's origin unless `endpoints_cross_origin`. Until discovery has
//!   run, sign-in is unavailable (the UI's fixed 503).
//! - **PKCE `S256` is required at start.** Discovery must list `S256` in
//!   `code_challenge_methods_supported`, or the operator sets
//!   `pkce_s256_confirmed = true` (`check-config` demands it for explicit
//!   endpoints). Otherwise the flow does not start: fail closed, never a
//!   code without a verifier.
//! - **The token request** goes over [`UreqTransport`]: https only, no
//!   redirects, the `auth.oidc.ca_file` trust, 10 s, a 64 KiB body cap.
//!   The answer is read with the duplicate-rejecting JSON reader;
//!   `token_type` must be `Bearer` (case-insensitive, RFC 6749 §4.2.2,
//!   §5.1) and `access_token` a non-empty string. A refresh token is
//!   dropped unparsed; so is an ID token unless `openid` is in `scopes`.
//! - **The principal** is not derived here: the server authenticates the
//!   returned access token through the router's own
//!   `Authenticator::authenticate_header`, exactly as a bearer call.
//! - **The ID token** (D39, revising D36), only with `openid` in `scopes`:
//!   a `nonce` goes with every authorization request; the token response
//!   must carry an ID token, checked after the access token
//!   ([`CodeFlow::check_id_token`]): signature on the same key set,
//!   `iss`, `aud` (the UI's `client_id`), `azp`, `exp`, `iat`, the
//!   `nonce`, the subject where it is comparable with the session's
//!   principal, and after a `prompt=login` an `auth_time` no earlier than
//!   the sign-in's start (absent: accepted and counted as unverified). It
//!   never names the principal. It is kept, for the provider sign-out
//!   form's `id_token_hint` only, when the provider has an
//!   `end_session_endpoint` and the token would **not** pass the bearer
//!   path (a provider that puts the lanternfish audience in ID tokens,
//!   Dex's cross-client audience: keeping it would put a lanternfish
//!   credential in a page).
//! - **Operator signals:** `lf_ui_login_total{outcome}` and a sampled
//!   `ui_login_failed` event carrying the outcome (and a registered OAuth
//!   error code) only. No code, verifier, token, cookie or secret is ever
//!   logged.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lanternfish_scm::cred::Secret;
use lanternfish_scm::http::{HeaderValue, Method, Request, UreqTransport};
use lanternfish_server::clock::Clock;
use lanternfish_server::web::login::{
    self as web_login, AuthRequest, EndSessionForm, Exchanged, IdTokenCheck, IdTokenChecked,
    IdTokenRefusal, LoginOutcome, TokenRequest,
};
use lanternfish_server::web::session::{IdToken, Secret as SessionSecret, wipe, wipe_string};
use lanternfish_server::web::url::encode_component;
use serde_json::{Map, Value};

use super::jwks::{DiscoveryCell, JwksCache, block_once, split_url};
use super::{claims, json, jws};
use crate::config::{LogLevel, OidcConfig, TokenEndpointAuth, UiOidcConfig};
use crate::log;

/// Largest token endpoint answer read.
pub const MAX_TOKEN_BODY: u64 = 64 * 1024;
/// Token endpoint timeout.
pub const TOKEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Every `outcome` label, in metrics order.
pub const OUTCOMES: [&str; 9] = [
    "ok",
    "unavailable",
    "no_pending",
    "state",
    "idp_error",
    "exchange",
    "token_refused",
    "full",
    "id_token",
];

/// Every `result` label of `lf_ui_reprompt_total` (D39).
pub const REPROMPT_RESULTS: [&str; 3] = ["verified", "unverified", "refused"];

/// `lf_ui_login_total{outcome}`.
#[derive(Debug, Default)]
pub struct LoginCounters {
    by: [AtomicU64; 9],
    /// `lf_ui_login_exchange_bound_full_total`: callbacks refused because
    /// `max_concurrent_exchanges` token requests were running (also
    /// counted as `exchange`).
    pub bound_full: AtomicU64,
    /// `lf_ui_reprompt_total{result}` (D39): sign-ins after `prompt=login`
    /// whose ID token's `auth_time` showed a fresh sign-in, had none, or
    /// was too old (refused, also `outcome="id_token"`).
    reprompt: [AtomicU64; 3],
    /// `lf_ui_id_token_not_kept_total` (D39): valid ID tokens not kept for
    /// the sign-out hint because the bearer path would accept them.
    pub id_token_not_kept: AtomicU64,
}

impl LoginCounters {
    pub fn add(&self, outcome: &str) {
        if let Some(i) = OUTCOMES.iter().position(|o| *o == outcome) {
            self.by[i].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `(result, count)` of `lf_ui_reprompt_total`.
    pub fn reprompt(&self) -> Vec<(&'static str, u64)> {
        REPROMPT_RESULTS
            .iter()
            .zip(&self.reprompt)
            .map(|(o, n)| (*o, n.load(Ordering::Relaxed)))
            .collect()
    }

    fn reprompted(&self, result: usize) {
        self.reprompt[result].fetch_add(1, Ordering::Relaxed);
    }

    /// `(outcome, count)` for every label.
    pub fn snapshot(&self) -> Vec<(&'static str, u64)> {
        OUTCOMES
            .iter()
            .zip(&self.by)
            .map(|(o, n)| (*o, n.load(Ordering::Relaxed)))
            .collect()
    }
}

/// The endpoints the flow uses right now.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoints {
    authorize: String,
    token: String,
    end_session: Option<String>,
}

/// The daemon's [`web_login::CodeFlow`].
pub struct CodeFlow {
    last_busy_log: Mutex<Option<Instant>>,
    client_id: String,
    secret: Option<Secret>,
    method: TokenEndpointAuth,
    scope: String,
    issuer_origin: String,
    explicit: Option<(String, String)>,
    cross_origin: bool,
    pkce_confirmed: bool,
    discovery: Option<DiscoveryCell>,
    ca_pem: Option<Vec<u8>>,
    pub counters: Arc<LoginCounters>,
    last_log: Mutex<Option<Instant>>,
    warned_pkce: AtomicBool,
    /// `openid` is in `scopes`: an ID token is requested and checked (D39).
    openid: bool,
    keys: Arc<JwksCache>,
    clock: Arc<dyn Clock>,
    algorithms: Vec<jws::Alg>,
    rules: claims::Rules,
    /// One `ui_login_reprompt_unverified` / `ui_id_token_not_kept` /
    /// `ui_login_reprompt_refused` event per [`ID_TOKEN_NOTICE_INTERVAL`].
    notices: Mutex<super::Sampler<3>>,
}

/// At most one `ui_login_reprompt_unverified` and one
/// `ui_id_token_not_kept` event per this interval (D39): they describe the
/// provider, not a person.
pub const ID_TOKEN_NOTICE_INTERVAL: Duration = Duration::from_secs(600);

impl std::fmt::Debug for CodeFlow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The secret is never printed.
        f.debug_struct("CodeFlow")
            .field("client_id", &self.client_id)
            .field("issuer_origin", &self.issuer_origin)
            .finish_non_exhaustive()
    }
}

/// Equality of two equal-length strings without an early exit.
fn ct_eq_str(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && std::hint::black_box(a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y))) == 0
}

/// Standard base64 with padding (RFC 4648 §4), for HTTP Basic.
fn b64_std(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for ch in b.chunks(3) {
        let n = (u32::from(ch[0]) << 16)
            | (u32::from(*ch.get(1).unwrap_or(&0)) << 8)
            | u32::from(*ch.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= ch.len() {
                out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The token response's fields: moved out of `doc` (no copy left in it
/// but what the caller then overwrites).
fn token_response(doc: &mut Map<String, Value>, openid: bool) -> Result<Exchanged, &'static str> {
    let bearer = doc
        .get("token_type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("bearer"));
    if !bearer {
        return Err("token_type");
    }
    // `refresh_token` is never read; `id_token` only when requested (D39),
    // and then only checked after the access token.
    let access = match doc.remove("access_token") {
        Some(Value::String(tok)) if !tok.is_empty() => {
            let a = SessionSecret::new(&tok);
            wipe_string(tok);
            a
        }
        other => {
            if let Some(v) = other {
                wipe_value(v);
            }
            return Err("access_token");
        }
    };
    let id_token = if openid {
        match doc.remove("id_token") {
            None => None,
            Some(Value::String(t)) if !t.is_empty() => {
                let i = IdToken::new(&t);
                wipe_string(t);
                Some(i)
            }
            Some(other) => {
                wipe_value(other);
                return Err("id_token");
            }
        }
    } else {
        None
    };
    Ok(Exchanged {
        access_token: access,
        id_token,
    })
}

/// Overwrite every string inside `v` (token material from a response).
fn wipe_value(v: Value) {
    match v {
        Value::String(s) => wipe_string(s),
        Value::Array(a) => a.into_iter().for_each(wipe_value),
        Value::Object(o) => o.into_iter().for_each(|(k, v)| {
            wipe_string(k);
            wipe_value(v)
        }),
        _ => {}
    }
}

/// `Basic base64(urlencode(id) ":" urlencode(secret))` (RFC 6749 §2.3.1).
pub fn basic_auth(client_id: &str, secret: &str) -> String {
    let pair = format!(
        "{}:{}",
        encode_component(client_id),
        encode_component(secret)
    );
    format!("Basic {}", b64_std(pair.as_bytes()))
}

impl CodeFlow {
    /// Build the flow from a validated config. `discovery` is the key set
    /// fetcher's cell (`None` when `jwks_uri` is explicit: the endpoints
    /// are then explicit too, which `check-config` enforces).
    pub fn new(
        ui: &UiOidcConfig,
        oidc: &OidcConfig,
        discovery: Option<DiscoveryCell>,
        keys: Arc<JwksCache>,
        clock: Arc<dyn Clock>,
    ) -> Result<CodeFlow> {
        let ca_pem = match &oidc.ca_file {
            Some(p) => Some(
                std::fs::read(p).with_context(|| format!("auth.oidc.ca_file {}", p.display()))?,
            ),
            None => None,
        };
        let secret = match &ui.client_secret {
            Some(s) => Some(s.resolve().context("serve.ui.oidc.client_secret")?),
            None => None,
        };
        let (issuer_origin, _) = split_url(&oidc.issuer).context("auth.oidc.issuer")?;
        let explicit = match (&ui.authorization_endpoint, &ui.token_endpoint) {
            (Some(a), Some(t)) => Some((a.clone(), t.clone())),
            _ => None,
        };
        Ok(CodeFlow {
            client_id: ui.client_id.clone(),
            secret,
            method: ui.auth_method(),
            scope: ui.scopes.join(" "),
            issuer_origin,
            explicit,
            cross_origin: ui.endpoints_cross_origin,
            pkce_confirmed: ui.pkce_s256_confirmed,
            discovery,
            ca_pem,
            counters: Arc::new(LoginCounters::default()),
            last_log: Mutex::new(None),
            last_busy_log: Mutex::new(None),
            warned_pkce: AtomicBool::new(false),
            openid: ui.scopes.iter().any(|s| s == "openid"),
            keys,
            clock,
            algorithms: super::algorithms(oidc),
            rules: super::rules(oidc),
            notices: Mutex::new(super::Sampler::new(ID_TOKEN_NOTICE_INTERVAL)),
        })
    }

    /// A sampled operator notice about the provider (D39).
    fn notice(&self, slot: usize, event: &'static str, fields: &[(&str, Value)]) {
        let ok = self
            .notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allow(slot, Instant::now());
        if ok {
            log::event(LogLevel::Warn, "serve", event, fields);
        }
    }

    fn now_s(&self) -> f64 {
        self.clock
            .now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    }

    /// D39: the ID token's own checks (OpenID Connect Core §3.1.3.7), the
    /// subject against the session's principal, and `auth_time` against
    /// `reprompt_since`. `Ok(true)`: `auth_time` was checked and fresh.
    /// `Err` carries the `detail` logged with `outcome="id_token"`.
    fn id_token_claims(
        &self,
        m: &Map<String, Value>,
        c: &IdTokenCheck<'_>,
        now: f64,
    ) -> Result<bool, &'static str> {
        let leeway = self.rules.leeway_s as f64;
        if m.get("iss").and_then(Value::as_str) != Some(self.rules.issuer.as_str()) {
            return Err("claims");
        }
        let aud_ok = match m.get("aud") {
            Some(Value::String(a)) => *a == self.client_id,
            Some(Value::Array(a)) => {
                a.iter().all(Value::is_string)
                    && a.iter()
                        .any(|v| v.as_str() == Some(self.client_id.as_str()))
            }
            _ => false,
        };
        if !aud_ok {
            return Err("claims");
        }
        let multi = m
            .get("aud")
            .and_then(Value::as_array)
            .is_some_and(|a| a.len() > 1);
        match m.get("azp") {
            Some(Value::String(z)) if *z == self.client_id => {}
            None if !multi => {}
            _ => return Err("claims"),
        }
        let num = |k: &str| m.get(k).and_then(Value::as_f64).filter(|x| x.is_finite());
        match num("exp") {
            Some(exp) if now < exp + leeway => {}
            _ => return Err("claims"),
        }
        match num("iat") {
            Some(iat) if iat <= now + leeway => {}
            _ => return Err("claims"),
        }
        let nonce_ok = m.get("nonce").and_then(Value::as_str).is_some_and(|n| {
            !c.nonce.is_empty() && n.len() == c.nonce.len() && ct_eq_str(n, c.nonce)
        });
        if !nonce_ok {
            return Err("nonce");
        }
        // OpenID Connect Core §2: `sub` is required in every ID token.
        let Some(sub) = m
            .get("sub")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err("subject");
        };
        // The subject, where both tokens name it comparably: the same
        // claim in both (Keycloak and Dex `sub`, now always present; Entra
        // `oid` with the profile scope), or Okta's ID-token `sub` against
        // the access token's `uid`. Otherwise (Entra's pairwise `sub`, an
        // `oid` missing without the profile scope) there is nothing to
        // compare.
        let claim = self.rules.principal_claim.as_str();
        let id_value = match m.get(claim) {
            Some(Value::String(v)) => Some(v.as_str()),
            Some(_) => return Err("subject"),
            None if claim == "uid" => Some(sub),
            None => None,
        };
        if let Some(v) = id_value
            && format!("{}{v}", self.rules.principal_prefix) != c.principal.as_str()
        {
            return Err("subject");
        }
        let Some(since) = c.reprompt_since else {
            return Ok(false);
        };
        let since = since
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        match m.get("auth_time") {
            None => {
                self.counters.reprompted(1);
                self.notice(
                    0,
                    "ui_login_reprompt_unverified",
                    &[("reason", Value::from("no_auth_time"))],
                );
                Ok(false)
            }
            Some(v) => match v.as_f64().filter(|x| x.is_finite()) {
                Some(at) if at + leeway >= since => {
                    self.counters.reprompted(0);
                    Ok(true)
                }
                at => {
                    self.counters.reprompted(2);
                    // Numbers only, so an IdP clock behind ours (a gap just
                    // past the leeway, every time) can be told from an
                    // ignored prompt (hours).
                    let mut f = vec![("leeway_s", Value::from(self.rules.leeway_s))];
                    match at {
                        Some(at) => f.push((
                            "auth_time_behind_s",
                            Value::from((since - at).round() as i64),
                        )),
                        None => f.push(("reason", Value::from("not_a_number"))),
                    }
                    self.notice(2, "ui_login_reprompt_refused", &f);
                    Err("auth_time")
                }
            },
        }
    }

    /// An https URL on the issuer's origin (unless cross-origin is
    /// allowed): its `(origin, path)`.
    fn allowed(&self, url: &str) -> Option<(String, String)> {
        let (origin, path) = split_url(url)?;
        (origin == self.issuer_origin || self.cross_origin).then_some((origin, path))
    }

    fn endpoints(&self) -> Option<Endpoints> {
        if let Some((a, t)) = &self.explicit {
            // `check-config` required pkce_s256_confirmed for these.
            if !self.pkce_confirmed {
                return None;
            }
            self.allowed(a)?;
            self.allowed(t)?;
            return Some(Endpoints {
                authorize: a.clone(),
                token: t.clone(),
                end_session: None,
            });
        }
        let d = self
            .discovery
            .as_ref()?
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let s256 = d
            .code_challenge_methods_supported
            .as_ref()
            .is_some_and(|m| m.iter().any(|x| x == "S256"));
        if !s256 && !self.pkce_confirmed {
            if !self.warned_pkce.swap(true, Ordering::Relaxed) {
                log::event(LogLevel::Warn, "serve", "ui_login_pkce_unconfirmed", &[]);
            }
            return None;
        }
        let authorize = d.authorization_endpoint?;
        let token = d.token_endpoint?;
        self.allowed(&authorize)?;
        self.allowed(&token)?;
        let end_session = d.end_session_endpoint.filter(|e| self.allowed(e).is_some());
        Some(Endpoints {
            authorize,
            token,
            end_session,
        })
    }

    fn post_token(&self, t: &TokenRequest<'_>) -> Result<Exchanged, &'static str> {
        let ep = self.endpoints().ok_or("unavailable")?;
        let (origin, path) = self.allowed(&ep.token).ok_or("token_endpoint")?;
        let transport = match &self.ca_pem {
            Some(pem) => UreqTransport::with_ca(&origin, TOKEN_TIMEOUT, MAX_TOKEN_BODY, pem),
            None => UreqTransport::new(&origin, TOKEN_TIMEOUT, MAX_TOKEN_BODY),
        }
        .map_err(|_| "transport_config")?;
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", t.code),
            ("redirect_uri", t.redirect_uri),
            ("code_verifier", t.code_verifier),
        ];
        let mut headers = vec![
            (
                "content-type".to_string(),
                HeaderValue::plain("application/x-www-form-urlencoded"),
            ),
            ("accept".to_string(), HeaderValue::plain("application/json")),
        ];
        let secret = self.secret.as_ref().map(|s| s.expose()).unwrap_or("");
        match self.method {
            TokenEndpointAuth::ClientSecretBasic => headers.push((
                "authorization".to_string(),
                HeaderValue::sensitive(basic_auth(&self.client_id, secret)),
            )),
            TokenEndpointAuth::ClientSecretPost => {
                form.push(("client_id", &self.client_id));
                form.push(("client_secret", secret));
            }
            TokenEndpointAuth::None => form.push(("client_id", &self.client_id)),
        }
        let body = form
            .iter()
            .map(|(k, v)| format!("{k}={}", encode_component(v)))
            .collect::<Vec<_>>()
            .join("&");
        let mut r = block_once(
            &transport,
            Request {
                method: Method::Post,
                path_and_query: path,
                headers,
                body: Some(body.into_bytes()),
            },
        )
        .map_err(|_| "transport")?;
        if r.status != 200 {
            return Err("status");
        }
        let parsed = json::object(&r.body, MAX_TOKEN_BODY as usize);
        // The raw body holds every token: overwritten once parsed.
        wipe(&mut r.body);
        let mut doc = parsed.ok_or("malformed")?;
        let out = token_response(&mut doc, self.openid);
        // Every string the response carried (access, ID and refresh
        // tokens) is overwritten, not just freed.
        for (_, v) in doc {
            wipe_value(v);
        }
        out
    }

    fn log_failure(&self, outcome: &'static str, detail: Option<&'static str>) {
        // Sampled: at most one event per second.
        let now = Instant::now();
        let mut last = self.last_log.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)) {
            return;
        }
        *last = Some(now);
        drop(last);
        let mut fields = vec![("outcome", Value::from(outcome))];
        if let Some(d) = detail {
            fields.push(("detail", Value::from(d)));
        }
        log::event(LogLevel::Info, "serve", "ui_login_failed", &fields);
    }
}

impl web_login::CodeFlow for CodeFlow {
    fn authorize_url(&self, a: &AuthRequest<'_>) -> Option<String> {
        let ep = self.endpoints()?;
        let sep = if ep.authorize.contains('?') { '&' } else { '?' };
        let mut q = vec![
            ("response_type", "code"),
            ("client_id", self.client_id.as_str()),
            ("redirect_uri", a.redirect_uri),
            ("scope", self.scope.as_str()),
            ("state", a.state),
            ("code_challenge", a.code_challenge),
            ("code_challenge_method", "S256"),
        ];
        if a.prompt_login {
            // After a local sign-out (D36): ask for credentials again. With
            // `openid`, the ID token's `auth_time` is checked (D39).
            q.push(("prompt", "login"));
        }
        if self.openid
            && let Some(n) = a.nonce
        {
            q.push(("nonce", n));
        }
        let q = q
            .iter()
            .map(|(k, v)| format!("{k}={}", encode_component(v)))
            .collect::<Vec<_>>()
            .join("&");
        Some(format!("{}{sep}{q}", ep.authorize))
    }

    fn form_action_origin(&self) -> Option<String> {
        let ep = self.endpoints()?;
        self.allowed(&ep.authorize).map(|(o, _)| o)
    }

    fn end_session_url(&self, post_logout_redirect_uri: &str) -> Option<String> {
        // RP-initiated logout without `id_token_hint` (OIDC RP-Initiated
        // Logout 1.0 §2): `client_id` lets the provider check the return
        // address against the client's registered post-logout URIs.
        let end = self.endpoints()?.end_session?;
        let sep = if end.contains('?') { '&' } else { '?' };
        Some(format!(
            "{end}{sep}client_id={}&post_logout_redirect_uri={}",
            encode_component(&self.client_id),
            encode_component(post_logout_redirect_uri)
        ))
    }

    fn end_session_form(&self, back: &str, hint: &IdToken) -> Option<EndSessionForm> {
        // RP-Initiated Logout 1.0 §2 allows GET or POST; POST keeps the ID
        // token out of every URL (history, the provider's request log).
        let end = self.endpoints()?.end_session?;
        self.allowed(&end)?;
        Some(EndSessionForm {
            action: end,
            fields: vec![
                ("id_token_hint", hint.expose().to_string()),
                ("client_id", self.client_id.clone()),
                ("post_logout_redirect_uri", back.to_string()),
            ],
        })
    }

    fn end_session_origin(&self) -> Option<String> {
        let end = self.endpoints()?.end_session?;
        self.allowed(&end).map(|(o, _)| o)
    }

    fn exchange(&self, t: &TokenRequest<'_>) -> Result<Exchanged, ()> {
        self.post_token(t).map_err(|why| {
            self.log_failure("exchange", Some(why));
        })
    }

    fn check_id_token(&self, c: &IdTokenCheck<'_>) -> Result<IdTokenChecked, IdTokenRefusal> {
        if !self.openid {
            // No ID token was requested (and any returned was dropped):
            // nothing to check or keep; a re-prompt is unverifiable.
            if c.reprompt_since.is_some() {
                self.counters.reprompted(1);
                self.notice(
                    0,
                    "ui_login_reprompt_unverified",
                    &[("reason", Value::from("no_openid"))],
                );
            }
            return Ok(IdTokenChecked::default());
        }
        let fail = |detail: &'static str| {
            self.log_failure("id_token", Some(detail));
        };
        // OpenID Connect Core §3.1.3.3: the token response to an `openid`
        // request carries an ID token.
        let Some(raw) = c.id_token else {
            fail("missing");
            return Err(IdTokenRefusal::Invalid);
        };
        if raw.len() > jws::MAX_TOKEN {
            fail("size");
            return Err(IdTokenRefusal::Invalid);
        }
        // The ID token's own header rule: `typ` absent or `JWT`.
        let m = match super::signed_payload(raw.expose(), &self.algorithms, false, &self.keys) {
            Ok(m) => m,
            Err(_) => {
                fail("signature");
                return Err(IdTokenRefusal::Invalid);
            }
        };
        let now = self.now_s();
        let fresh = self.id_token_claims(&m, c, now).map_err(|detail| {
            fail(detail);
            if detail == "auth_time" {
                IdTokenRefusal::StaleAuthTime
            } else {
                IdTokenRefusal::Invalid
            }
        })?;
        let none = IdTokenChecked { keep: None, fresh };
        // Keep it only for a provider sign-out, and never when its `aud`
        // names the lanternfish audience (D39 review): whatever the time
        // (`nbf`, `exp`) or header, it is then a lanternfish credential or
        // may become one, and the sign-out form would put it in a page.
        if self.endpoints().and_then(|e| e.end_session).is_none() {
            return Ok(none);
        }
        let audience = &self.rules.audience;
        let lanternfish_aud = match m.get("aud") {
            Some(Value::String(a)) => a == audience,
            Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(audience.as_str())),
            _ => false,
        };
        if lanternfish_aud {
            self.counters
                .id_token_not_kept
                .fetch_add(1, Ordering::Relaxed);
            self.notice(
                1,
                "ui_id_token_not_kept",
                &[("reason", Value::from("lanternfish_audience"))],
            );
            return Ok(none);
        }
        Ok(IdTokenChecked {
            keep: Some(IdToken::new(raw.expose())),
            fresh,
        })
    }

    fn exchange_bound_full(&self) {
        self.counters.bound_full.fetch_add(1, Ordering::Relaxed);
        // Its own sampler (one event per 10 s), so a flood cannot hide the
        // other failure events, nor they it. No request input in it.
        let now = Instant::now();
        let mut last = self.last_busy_log.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| now.duration_since(t) < Duration::from_secs(10)) {
            return;
        }
        *last = Some(now);
        drop(last);
        log::event(
            LogLevel::Warn,
            "serve",
            "ui_login_exchange_bound_full",
            &[(
                "total",
                Value::from(self.counters.bound_full.load(Ordering::Relaxed)),
            )],
        );
    }

    fn observe(&self, outcome: LoginOutcome) {
        self.counters.add(outcome.as_str());
        match outcome {
            LoginOutcome::Ok => {}
            // The exchange and the ID-token check logged their own reason.
            LoginOutcome::Exchange | LoginOutcome::IdToken => {}
            LoginOutcome::IdpError(code) => self.log_failure("idp_error", Some(code)),
            o => self.log_failure(o.as_str(), None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_auth_form_encodes_before_base64() {
        // RFC 6749 §2.3.1: each part is form-urlencoded, then joined.
        assert_eq!(b64_std(b""), "");
        assert_eq!(b64_std(b"f"), "Zg==");
        assert_eq!(b64_std(b"fo"), "Zm8=");
        assert_eq!(b64_std(b"foo"), "Zm9v");
        assert_eq!(
            basic_auth("ui client", "s:e/c+r"),
            format!("Basic {}", b64_std(b"ui+client:s%3Ae%2Fc%2Br"))
        );
    }

    #[test]
    fn outcomes_cover_the_server_labels() {
        for o in [
            LoginOutcome::Ok,
            LoginOutcome::Unavailable,
            LoginOutcome::NoPending,
            LoginOutcome::State,
            LoginOutcome::IdpError("other"),
            LoginOutcome::Exchange,
            LoginOutcome::TokenRefused,
            LoginOutcome::Full,
            LoginOutcome::IdToken,
        ] {
            assert!(OUTCOMES.contains(&o.as_str()), "{o:?}");
        }
    }
}

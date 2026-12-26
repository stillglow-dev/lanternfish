//! Sessions, pending sign-ins, cookies and CSRF tokens (design
//! `web-ui.md` §5.2, §5.5).
//!
//! - **The session holds a bearer token**, the same kind an API caller
//!   sends; every request re-authenticates it (`web::require_session`).
//! - **Ids** are 32 random bytes, base64url. Both tables are keyed by the
//!   BLAKE3 hash of the id, so a dump of the keys yields no cookie.
//! - **Lifetimes and caps [T]:** 8 h idle, 24 h absolute; 16 sessions per
//!   principal (its own least recently used is evicted); 50,000 in total
//!   (expired entries are swept, then new sign-ins are refused). Pending
//!   sign-ins: 10 minutes, 10,000, oldest evicted. One principal's
//!   sign-ins never evict another's session.
//! - **In memory only.** A restart signs everyone out.
//! - **The ID token** (D39, revising D36): an OIDC session may also hold
//!   the provider's ID token, only to send as `id_token_hint` in the
//!   provider sign-out form. It lives in the session (never in [`Live`],
//!   which every request copies), goes when the session goes (sign-out,
//!   expiry, eviction), and on sign-out moves to a **logout ticket**: 10
//!   minutes, single use, referenced by an opaque `HttpOnly` cookie and
//!   taken by the signed-out page that renders the form. [`IdToken`]'s
//!   `Debug` prints a placeholder; nothing here writes it anywhere.
//! - **CSRF tokens** are 32 random bytes per session (or pending sign-in),
//!   sent masked: `base64url(pad ‖ pad ⊕ token)` with a fresh pad per
//!   response, so a compressing proxy cannot leak them by length.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use rand::RngCore;

use crate::clock::Clock;
use crate::principal::{Principal, PrincipalId};
use crate::web::url::{b64url, b64url_decode};

/// The default [`Limits::pending_per_browser`] **[T]**.
pub const PENDING_PER_BROWSER: usize = 4;

/// Session and pending-login limits [T].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Idle lifetime.
    pub idle: Duration,
    /// Absolute lifetime.
    pub max: Duration,
    /// Sessions per principal.
    pub per_principal: usize,
    /// Sessions in total.
    pub total: usize,
    /// Pending sign-in lifetime.
    pub pending_ttl: Duration,
    /// Pending sign-ins in total.
    pub pending_max: usize,
    /// OIDC pending-login cookies one browser keeps (D36): a new sign-in
    /// past it drops that browser's oldest.
    pub pending_per_browser: usize,
    /// Logout ticket lifetime (D39).
    pub ticket_ttl: Duration,
    /// Logout tickets in total (oldest evicted).
    pub ticket_max: usize,
    /// How long a principal's sign-out is remembered server-side (D39
    /// review): the marker cookie's lifetime.
    pub signout_ttl: Duration,
    /// Principals' sign-outs remembered in total (oldest evicted).
    pub signout_max: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            idle: Duration::from_secs(8 * 3600),
            max: Duration::from_secs(24 * 3600),
            per_principal: 16,
            total: 50_000,
            pending_ttl: Duration::from_secs(600),
            pending_max: 10_000,
            pending_per_browser: PENDING_PER_BROWSER,
            ticket_ttl: Duration::from_secs(LOGOUT_TICKET_TTL_S),
            ticket_max: 10_000,
            signout_ttl: Duration::from_secs(SIGNED_OUT_MAX_AGE_S),
            signout_max: SIGNOUT_MAX,
        }
    }
}

/// A bearer token held server-side: redacted `Debug`, overwritten on drop.
pub struct Secret(Box<[u8]>);

impl Secret {
    /// Hold `s`.
    pub fn new(s: &str) -> Self {
        Secret(s.as_bytes().into())
    }

    /// The token.
    pub fn expose(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("")
    }
}

impl Clone for Secret {
    fn clone(&self) -> Self {
        Secret(self.0.clone())
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Overwrite `b` with zeros (best effort: kept from being optimized away).
pub fn wipe(b: &mut [u8]) {
    for x in b.iter_mut() {
        *x = std::hint::black_box(0);
    }
}

/// Overwrite and drop `s` (token material held in a plain `String`).
pub fn wipe_string(s: String) {
    let mut b = s.into_bytes();
    wipe(&mut b);
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// The provider's ID token, held server-side only for the provider sign-out
/// form's `id_token_hint` (D39). Redacted `Debug`, overwritten on drop, no
/// `Display`, no `Clone`: it moves from the sign-in to the session to a
/// logout ticket to the one page that renders it.
pub struct IdToken(Secret);

impl IdToken {
    /// Hold `s`.
    pub fn new(s: &str) -> Self {
        IdToken(Secret::new(s))
    }

    /// The token, for the sign-out form only.
    pub fn expose(&self) -> &str {
        self.0.expose()
    }

    /// Its length in bytes.
    pub fn len(&self) -> usize {
        self.0.0.len()
    }

    /// Never true for a token that was accepted.
    pub fn is_empty(&self) -> bool {
        self.0.0.is_empty()
    }
}

impl fmt::Debug for IdToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IdToken(<redacted>)")
    }
}

/// Lifetime of a logout ticket and its cookie **[T]**: 10 minutes.
pub const LOGOUT_TICKET_TTL_S: u64 = 600;

/// 32 random bytes.
pub fn random32() -> [u8; 32] {
    let mut b = [0u8; 32];
    rand::rng().fill_bytes(&mut b);
    b
}

/// Constant-time equality of two 32-byte values.
pub fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut d = 0u8;
    for i in 0..32 {
        d |= a[i] ^ b[i];
    }
    std::hint::black_box(d) == 0
}

/// The token masked with a fresh pad: 86 base64url characters.
pub fn mask(token: &[u8; 32]) -> String {
    let pad = random32();
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&pad);
    for i in 0..32 {
        out[32 + i] = pad[i] ^ token[i];
    }
    b64url(&out)
}

/// Does the masked value carry `token`? Constant time in the token.
pub fn unmask_matches(masked: &str, token: &[u8; 32]) -> bool {
    let Some(b) = b64url_decode(masked) else {
        return false;
    };
    if b.len() != 64 {
        return false;
    }
    let mut t = [0u8; 32];
    for i in 0..32 {
        t[i] = b[i] ^ b[32 + i];
    }
    ct_eq(&t, token)
}

fn key(id: &str) -> [u8; 32] {
    *blake3::hash(id.as_bytes()).as_bytes()
}

/// What a valid session lookup gives the request.
#[derive(Debug, Clone)]
pub struct Live {
    /// The bearer token, to re-authenticate.
    pub token: Secret,
    /// The principal stored at sign-in.
    pub principal: Principal,
    /// The session's CSRF token.
    pub csrf: [u8; 32],
}

#[derive(Debug)]
struct Session {
    token: Secret,
    csrf: [u8; 32],
    principal: Principal,
    created: SystemTime,
    last_seen: SystemTime,
    /// For the provider sign-out form only (D39).
    id_token: Option<IdToken>,
}

/// A logout ticket (D39): an ended session's ID token, for its signed-out
/// page.
#[derive(Debug)]
struct Ticket {
    id_token: IdToken,
    created: SystemTime,
}

/// A sign-in in progress (before a session exists). The OIDC fields are
/// filled by the code flow (slice 3); static mode uses only the CSRF token
/// and the return URL.
#[derive(Debug)]
pub struct Pending {
    csrf: [u8; 32],
    return_to: String,
    created: SystemTime,
    state: Option<[u8; 32]>,
    code_verifier: Option<String>,
    /// The OIDC `nonce` (D39): 32 random bytes, base64url.
    nonce: Option<String>,
    /// `prompt=login` was sent for this sign-in (D36).
    prompt_login: bool,
}

impl Pending {
    /// When the sign-in started: after a `prompt=login`, the provider's
    /// `auth_time` must not be earlier (D39).
    pub fn created(&self) -> SystemTime {
        self.created
    }

    /// The `nonce` sent with the authorization request (code flow only).
    pub fn nonce(&self) -> Option<&str> {
        self.nonce.as_deref()
    }

    /// Whether the authorization request carried `prompt=login`.
    pub fn prompt_login(&self) -> bool {
        self.prompt_login
    }

    /// The validated return URL.
    pub fn return_to(&self) -> &str {
        &self.return_to
    }

    /// The pending login's CSRF token.
    pub fn csrf(&self) -> &[u8; 32] {
        &self.csrf
    }

    /// The OIDC `state` (code flow only).
    pub fn state(&self) -> Option<&[u8; 32]> {
        self.state.as_ref()
    }

    /// The PKCE `code_verifier` (code flow only).
    pub fn code_verifier(&self) -> Option<&str> {
        self.code_verifier.as_deref()
    }
}

/// What [`Store::take_pending_if`] found.
#[derive(Debug)]
pub enum Take {
    /// No live entry under that id.
    None,
    /// An entry, but the check failed: it was left untouched.
    Mismatch,
    /// The entry, now removed (single use).
    Taken(Pending),
}

/// The session table is full of live sessions: sign-in refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full;

/// Sessions and pending sign-ins.
pub struct Store {
    clock: Arc<dyn Clock>,
    limits: Limits,
    sessions: Mutex<HashMap<[u8; 32], Session>>,
    pending: Mutex<HashMap<[u8; 32], Pending>>,
    tickets: Mutex<HashMap<[u8; 32], Ticket>>,
    /// Principal id → time of its last sign-out (D39 review): after it, a
    /// sign-in by that principal must show a fresh provider sign-in,
    /// whatever the browser's cookies say.
    signouts: Mutex<HashMap<String, SystemTime>>,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("sessions", &self.session_count())
            .field("pending", &self.pending_count())
            .field("tickets", &self.ticket_count())
            .field("signouts", &self.signout_count())
            .finish()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn older(now: SystemTime, t: SystemTime, d: Duration) -> bool {
    now.duration_since(t).is_ok_and(|age| age >= d)
}

impl Store {
    /// An empty store.
    pub fn new(clock: Arc<dyn Clock>, limits: Limits) -> Self {
        Store {
            clock,
            limits,
            sessions: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            tickets: Mutex::new(HashMap::new()),
            signouts: Mutex::new(HashMap::new()),
        }
    }

    fn expired(&self, s: &Session, now: SystemTime) -> bool {
        older(now, s.last_seen, self.limits.idle) || older(now, s.created, self.limits.max)
    }

    /// Create a session (a new id: no fixation). Evicts the principal's own
    /// least recently used session past the per-principal cap; when the
    /// table is full, sweeps expired entries and refuses if still full.
    pub fn create(&self, token: Secret, principal: Principal) -> Result<String, Full> {
        self.create_with(token, principal, None)
    }

    /// [`Store::create`], holding the provider's ID token for sign-out
    /// (D39). It is dropped with the session.
    pub fn create_with(
        &self,
        token: Secret,
        principal: Principal,
        id_token: Option<IdToken>,
    ) -> Result<String, Full> {
        let now = self.clock.now();
        let mut t = lock(&self.sessions);
        let mine: Vec<([u8; 32], SystemTime)> = t
            .iter()
            .filter(|(_, s)| s.principal.id == principal.id)
            .map(|(k, s)| (*k, s.last_seen))
            .collect();
        if mine.len() >= self.limits.per_principal {
            let mut mine = mine;
            mine.sort_by_key(|(_, seen)| *seen);
            for (k, _) in mine.iter().take(mine.len() + 1 - self.limits.per_principal) {
                t.remove(k);
            }
        }
        if t.len() >= self.limits.total {
            t.retain(|_, s| !self.expired(s, now));
            if t.len() >= self.limits.total {
                return Err(Full);
            }
        }
        let id = b64url(&random32());
        t.insert(
            key(&id),
            Session {
                token,
                csrf: random32(),
                principal,
                created: now,
                last_seen: now,
                id_token,
            },
        );
        Ok(id)
    }

    /// The live session for a cookie value; an expired one is removed.
    /// Touches `last_seen`.
    pub fn lookup(&self, id: &str) -> Option<Live> {
        let now = self.clock.now();
        let k = key(id);
        let mut t = lock(&self.sessions);
        let s = t.get_mut(&k)?;
        if self.expired(s, now) {
            t.remove(&k);
            return None;
        }
        s.last_seen = now;
        Some(Live {
            token: s.token.clone(),
            principal: s.principal.clone(),
            csrf: s.csrf,
        })
    }

    /// Whose live session this is. Not a use of it: `last_seen` stays, and
    /// nothing is authenticated.
    pub(crate) fn who(&self, id: &str) -> Option<PrincipalId> {
        let now = self.clock.now();
        lock(&self.sessions)
            .get(&key(id))
            .filter(|s| !self.expired(s, now))
            .map(|s| s.principal.id.clone())
    }

    /// End a session.
    pub fn remove(&self, id: &str) {
        lock(&self.sessions).remove(&key(id));
    }

    /// End a session and hand back its ID token, if it held one (D39: for
    /// the logout ticket). An expired session gives nothing.
    pub fn end(&self, id: &str) -> Option<IdToken> {
        let now = self.clock.now();
        let s = lock(&self.sessions).remove(&key(id))?;
        if self.expired(&s, now) {
            return None;
        }
        s.id_token
    }

    /// Does the live session `id` hold an ID token? (Tests and operator
    /// checks; the token itself is never handed out but through
    /// [`Store::end`].)
    pub fn has_id_token(&self, id: &str) -> bool {
        lock(&self.sessions)
            .get(&key(id))
            .is_some_and(|s| s.id_token.is_some())
    }

    /// A logout ticket for `id_token` (D39): its cookie value. Past the cap,
    /// expired tickets are swept and then the oldest is evicted.
    pub fn put_ticket(&self, id_token: IdToken) -> String {
        let now = self.clock.now();
        let mut t = lock(&self.tickets);
        let ttl = self.limits.ticket_ttl;
        if t.len() >= self.limits.ticket_max {
            t.retain(|_, x| !older(now, x.created, ttl));
            while t.len() >= self.limits.ticket_max.max(1) {
                let Some(oldest) = t.iter().min_by_key(|(_, x)| x.created).map(|(k, _)| *k) else {
                    break;
                };
                t.remove(&oldest);
            }
        }
        let id = b64url(&random32());
        t.insert(
            key(&id),
            Ticket {
                id_token,
                created: now,
            },
        );
        id
    }

    /// Remove and return the ticket's ID token (single use); `None` when
    /// unknown or expired.
    pub fn take_ticket(&self, id: &str) -> Option<IdToken> {
        let now = self.clock.now();
        let x = lock(&self.tickets).remove(&key(id))?;
        (!older(now, x.created, self.limits.ticket_ttl)).then_some(x.id_token)
    }

    /// Remember that `principal` signed out now (D39 review). Past the cap,
    /// expired entries are swept and then the oldest is evicted: that
    /// principal falls back to the browser's marker alone.
    pub fn record_sign_out(&self, principal: &str) {
        let now = self.clock.now();
        let mut t = lock(&self.signouts);
        let ttl = self.limits.signout_ttl;
        if !t.contains_key(principal) && t.len() >= self.limits.signout_max {
            t.retain(|_, at| !older(now, *at, ttl));
            while t.len() >= self.limits.signout_max.max(1) {
                let Some(oldest) = t.iter().min_by_key(|(_, at)| **at).map(|(k, _)| k.clone())
                else {
                    break;
                };
                t.remove(&oldest);
            }
        }
        t.insert(principal.to_string(), now);
    }

    /// When `principal` last signed out, within [`Limits::signout_ttl`].
    pub fn signed_out_at(&self, principal: &str) -> Option<SystemTime> {
        let now = self.clock.now();
        let mut t = lock(&self.signouts);
        let at = *t.get(principal)?;
        if older(now, at, self.limits.signout_ttl) {
            t.remove(principal);
            return None;
        }
        Some(at)
    }

    /// Forget `principal`'s sign-out after a sign-in proved a fresh
    /// provider sign-in since `at`; a later sign-out (another browser) is
    /// kept.
    pub fn clear_sign_out(&self, principal: &str, at: SystemTime) {
        let mut t = lock(&self.signouts);
        if t.get(principal).is_some_and(|x| *x <= at) {
            t.remove(principal);
        }
    }

    /// Principals' sign-outs held.
    pub fn signout_count(&self) -> usize {
        lock(&self.signouts).len()
    }

    /// Logout tickets held.
    pub fn ticket_count(&self) -> usize {
        lock(&self.tickets).len()
    }

    /// Live and expired sessions held.
    pub fn session_count(&self) -> usize {
        lock(&self.sessions).len()
    }

    /// Create a pending sign-in; past the cap, expired entries are swept
    /// and then the oldest is evicted.
    pub fn create_pending(&self, return_to: String) -> (String, [u8; 32]) {
        self.insert_pending(return_to, None, false)
    }

    /// Create a pending sign-in for the OIDC code flow (§5.4 start, step
    /// 1): a fresh `state` (32 random bytes), PKCE `code_verifier` and
    /// `nonce` (32 random bytes each, base64url: 43 unreserved characters),
    /// and whether `prompt=login` is sent. Returns the cookie id and the
    /// stored entry's `state`, verifier and nonce.
    pub fn create_pending_oidc(
        &self,
        return_to: String,
        prompt_login: bool,
    ) -> (String, [u8; 32], String, String) {
        let state = random32();
        let verifier = b64url(&random32());
        let nonce = b64url(&random32());
        let (id, _) = self.insert_pending(
            return_to,
            Some((state, verifier.clone(), nonce.clone())),
            prompt_login,
        );
        (id, state, verifier, nonce)
    }

    fn insert_pending(
        &self,
        return_to: String,
        oidc: Option<([u8; 32], String, String)>,
        prompt_login: bool,
    ) -> (String, [u8; 32]) {
        let now = self.clock.now();
        let mut t = lock(&self.pending);
        if t.len() >= self.limits.pending_max {
            let ttl = self.limits.pending_ttl;
            t.retain(|_, p| !older(now, p.created, ttl));
            while t.len() >= self.limits.pending_max {
                let Some(oldest) = t.iter().min_by_key(|(_, p)| p.created).map(|(k, _)| *k) else {
                    break;
                };
                t.remove(&oldest);
            }
        }
        let id = b64url(&random32());
        let csrf = random32();
        let (state, code_verifier, nonce) = match oidc {
            Some((s, v, n)) => (Some(s), Some(v), Some(n)),
            None => (None, None, None),
        };
        t.insert(
            key(&id),
            Pending {
                csrf,
                return_to,
                created: now,
                state,
                code_verifier,
                nonce,
                prompt_login,
            },
        );
        (id, csrf)
    }

    /// The pending sign-in's CSRF token and return URL, if it is live.
    pub fn pending(&self, id: &str) -> Option<([u8; 32], String)> {
        let now = self.clock.now();
        let k = key(id);
        let mut t = lock(&self.pending);
        let p = t.get(&k)?;
        if older(now, p.created, self.limits.pending_ttl) {
            t.remove(&k);
            return None;
        }
        Some((p.csrf, p.return_to.clone()))
    }

    /// Remove and return a pending sign-in (single use).
    pub fn take_pending(&self, id: &str) -> Option<Pending> {
        let now = self.clock.now();
        let p = lock(&self.pending).remove(&key(id))?;
        (!older(now, p.created, self.limits.pending_ttl)).then_some(p)
    }

    /// Remove and return the pending sign-in `id` only if `matches` holds
    /// for it (the OIDC callback's `state` check, D36): a mismatch leaves
    /// the entry exactly as it was. An expired entry is removed and is
    /// [`Take::None`].
    pub fn take_pending_if(&self, id: &str, matches: impl FnOnce(&Pending) -> bool) -> Take {
        let now = self.clock.now();
        let k = key(id);
        let mut t = lock(&self.pending);
        let Some(p) = t.get(&k) else {
            return Take::None;
        };
        if older(now, p.created, self.limits.pending_ttl) {
            t.remove(&k);
            return Take::None;
        }
        if !matches(p) {
            return Take::Mismatch;
        }
        match t.remove(&k) {
            Some(p) => Take::Taken(p),
            None => Take::None,
        }
    }

    /// When the live pending sign-in `id` was created; `None` when it is
    /// unknown or expired. Changes nothing.
    pub fn pending_created(&self, id: &str) -> Option<SystemTime> {
        let now = self.clock.now();
        let t = lock(&self.pending);
        let p = t.get(&key(id))?;
        (!older(now, p.created, self.limits.pending_ttl)).then_some(p.created)
    }

    /// The limits this store was built with.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Pending sign-ins held.
    pub fn pending_count(&self) -> usize {
        lock(&self.pending).len()
    }
}

/// The cookie names and attributes of one public URL (§5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cookies {
    /// The session cookie's name.
    pub session: String,
    /// The pending-login cookie's name (static mode; the prefix of the
    /// OIDC names, [`Cookies::login_for`]).
    pub login: String,
    /// The "signed out here" marker's name (OIDC mode, D36).
    pub signed_out: String,
    /// The logout ticket's name (OIDC mode, D39).
    pub logout: String,
    secure: bool,
}

/// Principals whose last sign-out is remembered server-side, at most
/// **[T]** (D39 review): twice the session cap. One entry per principal,
/// made only by a CSRF-checked sign-out of a live session.
pub const SIGNOUT_MAX: usize = 100_000;

/// Lifetime of the "signed out here" marker **[T]**: 24 hours, the default
/// `session_max_s`. While it is held, sign-ins from this browser send
/// `prompt=login`; it is cleared by the next completed sign-in.
pub const SIGNED_OUT_MAX_AGE_S: u64 = 86_400;

impl Cookies {
    /// `__Host-lf_session` / `__Host-lf_login` over https;
    /// `lf_session_<port>` / `lf_login_<port>` without `Secure` on a
    /// plain-HTTP loopback URL.
    pub fn new(secure: bool, port: u16) -> Self {
        if secure {
            Cookies {
                session: "__Host-lf_session".into(),
                login: "__Host-lf_login".into(),
                signed_out: "__Host-lf_signed_out".into(),
                logout: "__Host-lf_logout".into(),
                secure,
            }
        } else {
            Cookies {
                session: format!("lf_session_{port}"),
                login: format!("lf_login_{port}"),
                signed_out: format!("lf_signed_out_{port}"),
                logout: format!("lf_logout_{port}"),
                secure,
            }
        }
    }

    fn attrs(&self) -> &'static str {
        if self.secure {
            "; Path=/; Secure; HttpOnly; SameSite=Lax"
        } else {
            "; Path=/; HttpOnly; SameSite=Lax"
        }
    }

    /// `Set-Cookie` for a new session (a browser-session cookie).
    pub fn set_session(&self, id: &str) -> String {
        format!("{}={id}{}", self.session, self.attrs())
    }

    /// `Set-Cookie` for a pending login (10 minutes).
    pub fn set_login(&self, id: &str) -> String {
        format!("{}={id}{}; Max-Age=600", self.login, self.attrs())
    }

    /// `Set-Cookie` that deletes `name`.
    pub fn clear(&self, name: &str) -> String {
        format!("{name}={}; Max-Age=0", self.attrs())
    }

    /// The OIDC pending-login cookie for a sign-in whose `state` (as sent,
    /// base64url) is `state` (D36): `<login>_<prefix>`, where the prefix is
    /// [`LOGIN_NAME_CHARS`] base64url characters (132 bits) of a
    /// domain-separated BLAKE3 hash of the state string. One cookie per
    /// sign-in, so sign-ins started in one browser do not overwrite each
    /// other. Any string has a name, so a callback's refusal can clear the
    /// name its own `state` gives without looking anything up.
    pub fn login_for(&self, state: &str) -> String {
        let h = blake3::derive_key(LOGIN_NAME_CONTEXT, state.as_bytes());
        format!("{}_{}", self.login, &b64url(&h)[..LOGIN_NAME_CHARS])
    }

    /// Is `name` an OIDC pending-login cookie name (any state)?
    pub fn is_login_name(&self, name: &str) -> bool {
        name.strip_prefix(self.login.as_str())
            .and_then(|r| r.strip_prefix('_'))
            .is_some_and(|p| {
                p.len() == LOGIN_NAME_CHARS
                    && p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
    }

    /// `Set-Cookie` for the "signed out here" marker (D36): a constant
    /// value, read for presence only.
    pub fn set_signed_out(&self) -> String {
        format!(
            "{}=1{}; Max-Age={SIGNED_OUT_MAX_AGE_S}",
            self.signed_out,
            self.attrs()
        )
    }

    /// `Set-Cookie` for a logout ticket (D39): an opaque id, 10 minutes.
    pub fn set_logout(&self, id: &str) -> String {
        format!(
            "{}={id}{}; Max-Age={LOGOUT_TICKET_TTL_S}",
            self.logout,
            self.attrs()
        )
    }

    /// `Set-Cookie` for an OIDC pending login under `name` (10 minutes).
    pub fn set_login_named(&self, name: &str, id: &str) -> String {
        format!("{name}={id}{}; Max-Age=600", self.attrs())
    }
}

/// BLAKE3 `derive_key` context of [`Cookies::login_for`].
pub const LOGIN_NAME_CONTEXT: &str = "lanternfish web-ui 2026-12-03 pending-login cookie name";

/// Base64url characters of the hash in a pending-login cookie name.
pub const LOGIN_NAME_CHARS: usize = 22;

/// Every `(name, value)` across every `Cookie` header, in order.
pub fn cookie_pairs<'a>(
    headers: impl Iterator<Item = &'a str>,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    headers.flat_map(|h| h.split(';').filter_map(|part| part.trim().split_once('=')))
}

/// The value of cookie `name` across every `Cookie` header. A name sent
/// twice gives `None` (fail closed: no guessing which one is ours).
pub fn cookie<'a>(headers: impl Iterator<Item = &'a str>, name: &str) -> Option<&'a str> {
    let mut found = None;
    for h in headers {
        for part in h.split(';') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            if k == name {
                if found.is_some() {
                    return None;
                }
                found = Some(v);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;

    fn store(limits: Limits) -> (Arc<ManualClock>, Store) {
        let c = Arc::new(ManualClock::fixed());
        (c.clone(), Store::new(c, limits))
    }

    #[test]
    fn sessions_expire_idle_and_absolute() {
        let (c, s) = store(Limits::default());
        let id = s
            .create(Secret::new("t"), Principal::user("alice"))
            .unwrap();
        assert!(s.lookup(&id).is_some());
        c.advance(Duration::from_secs(8 * 3600 - 1));
        assert!(s.lookup(&id).is_some(), "touched just before idle expiry");
        // Keep it busy past the absolute lifetime.
        let mut alive = 0;
        for _ in 0..5 {
            c.advance(Duration::from_secs(4 * 3600));
            if s.lookup(&id).is_none() {
                break;
            }
            alive += 1;
        }
        assert_eq!(alive, 4, "kept alive by use until 24 h");
        assert!(s.lookup(&id).is_none(), "24 h absolute");
        let id = s
            .create(Secret::new("t"), Principal::user("alice"))
            .unwrap();
        assert_eq!(s.who(&id), Some(PrincipalId::new("alice")));
        c.advance(Duration::from_secs(8 * 3600));
        assert_eq!(s.who(&id), None, "8 h idle");
        assert!(s.lookup(&id).is_none(), "8 h idle");
    }

    #[test]
    fn per_principal_cap_evicts_only_own_oldest() {
        let (c, s) = store(Limits::default());
        let bob = s.create(Secret::new("b"), Principal::user("bob")).unwrap();
        let mut ids = Vec::new();
        for _ in 0..16 {
            c.advance(Duration::from_secs(1));
            ids.push(
                s.create(Secret::new("a"), Principal::user("alice"))
                    .unwrap(),
            );
        }
        c.advance(Duration::from_secs(1));
        assert!(s.lookup(&ids[0]).is_some(), "refresh the first");
        c.advance(Duration::from_secs(1));
        let newest = s
            .create(Secret::new("a"), Principal::user("alice"))
            .unwrap();
        assert!(s.lookup(&ids[0]).is_some());
        assert!(s.lookup(&ids[1]).is_none(), "the least recently used goes");
        assert!(s.lookup(&newest).is_some());
        assert!(s.lookup(&bob).is_some(), "another principal is untouched");
        assert_eq!(s.session_count(), 17);
    }

    #[test]
    fn total_cap_refuses_after_sweep() {
        let (c, s) = store(Limits {
            total: 2,
            ..Limits::default()
        });
        s.create(Secret::new("a"), Principal::user("a")).unwrap();
        s.create(Secret::new("b"), Principal::user("b")).unwrap();
        assert_eq!(s.create(Secret::new("c"), Principal::user("c")), Err(Full));
        c.advance(Duration::from_secs(8 * 3600));
        assert!(s.create(Secret::new("c"), Principal::user("c")).is_ok());
    }

    #[test]
    fn new_id_every_sign_in_and_hashed_keys() {
        let (_, s) = store(Limits::default());
        let a = s.create(Secret::new("t"), Principal::user("u")).unwrap();
        let b = s.create(Secret::new("t"), Principal::user("u")).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        let keys: Vec<[u8; 32]> = lock(&s.sessions).keys().copied().collect();
        assert!(keys.contains(&key(&a)));
        assert!(!keys.iter().any(|k| b64url(k) == a));
        s.remove(&a);
        assert!(s.lookup(&a).is_none());
        assert!(s.lookup(&b).is_some());
    }

    #[test]
    fn pending_cap_ttl_and_single_use() {
        let (c, s) = store(Limits {
            pending_max: 3,
            ..Limits::default()
        });
        let mut ids = Vec::new();
        for _ in 0..3 {
            c.advance(Duration::from_secs(1));
            ids.push(s.create_pending("/".into()).0);
        }
        c.advance(Duration::from_secs(1));
        let (d, _) = s.create_pending("/search?q=x".into());
        assert_eq!(s.pending_count(), 3);
        assert!(s.pending(&ids[0]).is_none(), "oldest evicted");
        assert!(s.pending(&ids[1]).is_some());
        assert_eq!(s.pending(&d).unwrap().1, "/search?q=x");
        assert!(s.take_pending(&d).is_some());
        assert!(s.take_pending(&d).is_none(), "single use");
        c.advance(Duration::from_secs(600));
        assert!(s.pending(&ids[1]).is_none(), "10 minutes");
    }

    #[test]
    fn pending_take_if_leaves_a_mismatch_alone() {
        let (c, s) = store(Limits::default());
        let (id, _) = s.create_pending("/".into());
        let created = s.pending_created(&id).unwrap();
        assert!(matches!(s.take_pending_if(&id, |_| false), Take::Mismatch));
        assert_eq!(s.pending_created(&id), Some(created), "untouched");
        assert!(matches!(s.take_pending_if("nope", |_| true), Take::None));
        assert!(matches!(s.take_pending_if(&id, |_| true), Take::Taken(_)));
        assert!(matches!(s.take_pending_if(&id, |_| true), Take::None));
        let (id, _) = s.create_pending("/".into());
        c.advance(Duration::from_secs(600));
        assert_eq!(s.pending_created(&id), None);
        assert!(matches!(s.take_pending_if(&id, |_| true), Take::None));
        assert_eq!(s.pending_count(), 0, "the expired entry was removed");
    }

    #[test]
    fn pending_cookie_names_per_state() {
        let c = Cookies::new(true, 443);
        let a = c.login_for("state-a");
        assert_eq!(a, c.login_for("state-a"));
        assert_ne!(a, c.login_for("state-b"));
        assert!(a.starts_with("__Host-lf_login_"));
        assert_eq!(a.len(), "__Host-lf_login_".len() + LOGIN_NAME_CHARS);
        assert!(c.is_login_name(&a) && c.is_login_name(&c.login_for("")));
        for n in [
            "__Host-lf_login",
            "__Host-lf_session",
            "__Host-lf_login_x",
            &format!("{a}x"),
        ] {
            assert!(!c.is_login_name(n), "{n}");
        }
        assert_eq!(
            c.set_login_named(&a, "ID"),
            format!("{a}=ID; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=600")
        );
        let h = ["x=1; __Host-lf_login_a=2", "b=3"];
        assert_eq!(
            cookie_pairs(h.into_iter()).collect::<Vec<_>>(),
            vec![("x", "1"), ("__Host-lf_login_a", "2"), ("b", "3")]
        );
    }

    #[test]
    fn sign_outs_are_remembered_per_principal_bounded() {
        let (c, s) = store(Limits {
            signout_max: 2,
            ..Limits::default()
        });
        assert_eq!(s.signed_out_at("oidc:a"), None);
        s.record_sign_out("oidc:a");
        let a = s.signed_out_at("oidc:a").unwrap();
        c.advance(Duration::from_secs(10));
        s.record_sign_out("oidc:b");
        // Re-recording one principal moves its time, takes no new slot.
        s.record_sign_out("oidc:b");
        assert_eq!(s.signout_count(), 2);
        // Past the cap the oldest (a) is evicted.
        c.advance(Duration::from_secs(10));
        s.record_sign_out("oidc:c");
        assert_eq!(s.signout_count(), 2);
        assert_eq!(s.signed_out_at("oidc:a"), None);
        // Cleared only by proof of a sign-in no earlier than the record.
        let b = s.signed_out_at("oidc:b").unwrap();
        s.clear_sign_out("oidc:b", b - Duration::from_secs(1));
        assert_eq!(s.signed_out_at("oidc:b"), Some(b));
        s.clear_sign_out("oidc:b", b);
        assert_eq!(s.signed_out_at("oidc:b"), None);
        // Lapses with the marker's lifetime.
        assert!(a < b);
        c.advance(Duration::from_secs(SIGNED_OUT_MAX_AGE_S));
        assert_eq!(s.signed_out_at("oidc:c"), None);
        assert_eq!(s.signout_count(), 0);
        assert!(format!("{s:?}").contains("signouts: 0"));
    }

    #[test]
    fn id_token_lives_with_its_session_and_moves_to_one_ticket() {
        let (c, s) = store(Limits {
            per_principal: 1,
            ticket_max: 2,
            ..Limits::default()
        });
        let t = IdToken::new("hdr.payload.sig");
        assert_eq!(format!("{t:?}"), "IdToken(<redacted>)");
        let a = s
            .create_with(Secret::new("at"), Principal::user("a"), Some(t))
            .unwrap();
        assert!(s.has_id_token(&a));
        let live = format!("{:?}", s.lookup(&a).unwrap());
        assert!(!live.contains("hdr.payload"), "{live}");
        assert!(!format!("{s:?}").contains("hdr.payload"));
        // Eviction drops it with the session.
        let b = s
            .create_with(
                Secret::new("at"),
                Principal::user("a"),
                Some(IdToken::new("t2")),
            )
            .unwrap();
        assert!(s.lookup(&a).is_none() && !s.has_id_token(&a));
        // Sign-out hands it over once; a ticket is single use and expires.
        let id = s.end(&b).map(|t| s.put_ticket(t)).unwrap();
        assert!(s.lookup(&b).is_none());
        assert_eq!(s.take_ticket(&id).unwrap().expose(), "t2");
        assert!(s.take_ticket(&id).is_none());
        let id = s.put_ticket(IdToken::new("t3"));
        c.advance(Duration::from_secs(LOGOUT_TICKET_TTL_S));
        assert!(s.take_ticket(&id).is_none());
        // Expiry: an idle session gives nothing to a late sign-out.
        let d = s
            .create_with(
                Secret::new("at"),
                Principal::user("d"),
                Some(IdToken::new("t4")),
            )
            .unwrap();
        c.advance(Duration::from_secs(8 * 3600));
        assert!(s.end(&d).is_none());
        // The ticket cap evicts the oldest.
        let x = s.put_ticket(IdToken::new("x"));
        c.advance(Duration::from_secs(1));
        let y = s.put_ticket(IdToken::new("y"));
        c.advance(Duration::from_secs(1));
        let z = s.put_ticket(IdToken::new("z"));
        assert_eq!(s.ticket_count(), 2);
        assert!(s.take_ticket(&x).is_none());
        assert!(s.take_ticket(&y).is_some() && s.take_ticket(&z).is_some());
        let k = Cookies::new(true, 443);
        assert_eq!(
            k.set_logout("ID"),
            "__Host-lf_logout=ID; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=600"
        );
    }

    #[test]
    fn masking() {
        let t = random32();
        let a = mask(&t);
        let b = mask(&t);
        assert_ne!(a, b, "a fresh pad per response");
        assert!(unmask_matches(&a, &t) && unmask_matches(&b, &t));
        assert!(!unmask_matches(&a, &random32()));
        assert!(
            !unmask_matches(&b64url(&t), &t),
            "the bare token is refused"
        );
        assert!(!unmask_matches("", &t));
    }

    #[test]
    fn cookie_parsing_and_attributes() {
        let h = ["a=1; lf_session_80=abc", "x=y"];
        assert_eq!(cookie(h.into_iter(), "lf_session_80"), Some("abc"));
        let h = ["lf_session_80=abc", "lf_session_80=def"];
        assert_eq!(cookie(h.into_iter(), "lf_session_80"), None);
        let c = Cookies::new(true, 443);
        assert_eq!(
            c.set_session("ID"),
            "__Host-lf_session=ID; Path=/; Secure; HttpOnly; SameSite=Lax"
        );
        assert_eq!(
            c.set_login("ID"),
            "__Host-lf_login=ID; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=600"
        );
        let c = Cookies::new(false, 8765);
        assert_eq!(
            c.set_session("ID"),
            "lf_session_8765=ID; Path=/; HttpOnly; SameSite=Lax"
        );
        assert_eq!(
            c.clear(&c.login),
            "lf_login_8765=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"
        );
        assert_eq!(format!("{:?}", Secret::new("tok")), "Secret(<redacted>)");
    }
}

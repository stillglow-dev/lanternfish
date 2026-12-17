//! `lfrg open`'s own session with the server.
//!
//! `lfrg` signs in through the server's ordinary sign-in form (`GET
//! /login`, `POST /login`) with the token of its own bound token file,
//! over its pinned connection, and keeps the server's cookies in memory
//! (the jar). The browser never holds the token or those cookies.
//!
//! When a page answers with a redirect to `/login` the server's session
//! has ended (the server restarted, the token was replaced, the session
//! expired): `lfrg` signs in again, once for all requests waiting on it,
//! with the token read anew, and retries the page once. It does so only
//! while `client.toml` still names the same server, pin and token source.
//! A `POST` is never sent twice.

use std::collections::HashMap;
use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use super::serve::{Fail, Forward, Upstream};
use crate::Sys;
use crate::auth::{self, Config};
use crate::transport::{FramedError, HttpTransport, Reply, Tls, Transport, TransportError};

/// Most bytes of an answer passed to the browser.
pub const MAX_BODY: u64 = 32 << 20;
/// Most bytes of the sign-in page scanned for its form field.
const MAX_SCAN: usize = 64 << 10;
/// Most bytes of a form field value taken from a page.
const MAX_CSRF: usize = 128;
/// Cookies kept, and the size of each.
const MAX_COOKIES: usize = 8;
const MAX_COOKIE: usize = 4 << 10;
/// A token file being rewritten is read again after this long.
const REREAD: Duration = Duration::from_millis(250);
/// The sign-out at the end takes at most this long.
const END_TIME: Duration = Duration::from_secs(5);

/// The environment variables `lfrg open` reads, taken once at the start
/// (config location and token sources), as a [`Sys`] for [`auth`].
#[derive(Debug, Clone, Default)]
pub struct Env {
    vars: HashMap<String, String>,
    out: Vec<u8>,
    input: std::io::Cursor<Vec<u8>>,
}

impl Env {
    /// The variables of `sys` that locate `client.toml` and the token.
    pub fn of(sys: &dyn Sys) -> Env {
        let mut vars = HashMap::new();
        for k in [
            "XDG_CONFIG_HOME",
            "HOME",
            "LANTERNFISH_TOKEN_FILE",
            "LANTERNFISH_TOKEN",
            "LANTERNFISH_SERVER",
        ] {
            if let Some(v) = sys.var(k) {
                vars.insert(k.to_string(), v);
            }
        }
        Env {
            vars,
            ..Env::default()
        }
    }
}

impl Env {
    /// An environment of exactly `vars`.
    pub fn from_vars(vars: &[(&str, &str)]) -> Env {
        Env {
            vars: vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Env::default()
        }
    }
}

impl Sys for Env {
    fn var(&self, k: &str) -> Option<String> {
        self.vars.get(k).cloned()
    }
    fn out(&mut self) -> &mut dyn Write {
        &mut self.out
    }
    fn err(&mut self) -> &mut dyn Write {
        &mut self.out
    }
    fn out_is_tty(&self) -> bool {
        false
    }
    fn err_is_tty(&self) -> bool {
        false
    }
    fn transport(&self, _: &Tls) -> Result<Box<dyn Transport>, TransportError> {
        Err(TransportError::Refused("no transport here".into()))
    }
    fn input(&mut self) -> &mut dyn std::io::BufRead {
        &mut self.input
    }
    fn input_is_tty(&self) -> bool {
        false
    }
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
    fn open_browser(&mut self, _: &str) -> bool {
        false
    }
}

/// Why the start stopped. Each has its terminal text in `open.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// `client.toml`, the server URL or the token source (the existing
    /// texts).
    Setup(String),
    /// No pin.
    Unpinned(String),
    /// The token was refused (the status).
    Token(u16),
    /// Another certificate (the refusal text).
    Pin(String),
    /// The server signs browsers in through an identity provider.
    Oidc,
    /// The server does not serve its pages under this address (the
    /// status).
    Host(u16),
    /// The server cannot check sign-ins now.
    Unavailable,
    /// The sign-in page is not one this `lfrg` knows (the status).
    Upstream(u16),
    /// The server could not be reached (a reason).
    Unreachable(String),
}

/// The server's cookies, in memory, and the sign-in generation.
#[derive(Debug, Default)]
struct Jar {
    cookies: Vec<(String, String)>,
    generation: u64,
}

impl Jar {
    fn header(&self) -> Option<String> {
        (!self.cookies.is_empty()).then(|| {
            self.cookies
                .iter()
                .map(|(n, v)| format!("{n}={v}"))
                .collect::<Vec<_>>()
                .join("; ")
        })
    }

    /// Take the answer's `Set-Cookie` values: only `name=value` is kept;
    /// `Max-Age=0` (or less) or an expired date removes a cookie.
    fn take(&mut self, r: &Reply, now: SystemTime) {
        for (n, v) in &r.headers {
            if n != "set-cookie" || v.len() > MAX_COOKIE {
                continue;
            }
            let mut parts = v.split(';');
            let Some((name, value)) = parts.next().and_then(|p| p.split_once('=')) else {
                continue;
            };
            let (name, value) = (name.trim(), value.trim());
            if name.is_empty()
                || !name.bytes().all(|b| b.is_ascii_graphic() && b != b'=')
                || !value.bytes().all(|b| b.is_ascii_graphic() && b != b';')
            {
                continue;
            }
            let mut gone = false;
            for a in parts {
                let (k, val) = a.split_once('=').unwrap_or((a, ""));
                let k = k.trim();
                if k.eq_ignore_ascii_case("max-age") {
                    gone |= val.trim().parse::<i64>().is_ok_and(|s| s <= 0);
                } else if k.eq_ignore_ascii_case("expires") {
                    gone |= http_date(val.trim()).is_some_and(|t| t <= now);
                }
            }
            self.cookies.retain(|(n, _)| n != name);
            if !gone && self.cookies.len() < MAX_COOKIES {
                self.cookies.push((name.to_string(), value.to_string()));
            }
        }
    }
}

/// An IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`), or `None`.
fn http_date(s: &str) -> Option<SystemTime> {
    let f: Vec<&str> = s.split_whitespace().collect();
    let [_, day, mon, year, time, "GMT"] = f.as_slice() else {
        return None;
    };
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let m = months.iter().position(|x| x == mon)? as i64 + 1;
    let d: i64 = day.parse().ok()?;
    let y: i64 = year.parse().ok()?;
    let t: Vec<i64> = time
        .split(':')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    let [hh, mm, ss] = t.as_slice() else {
        return None;
    };
    // Days from the civil date (H. Hinnant's algorithm).
    let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hh * 3600 + mm * 60 + ss;
    if secs < 0 {
        return Some(SystemTime::UNIX_EPOCH);
    }
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs as u64))
}

/// Overwrite a secret's bytes before it is freed.
fn wipe(s: String) {
    let mut b = s.into_bytes();
    for x in b.iter_mut() {
        *x = 0;
    }
    std::hint::black_box(&b);
}

/// The value of the one `<input type="hidden" name="csrf" value="…">` in
/// the first 64 KiB of `body`: base64url of at most 128 bytes, exactly one.
pub fn csrf_field(body: &[u8]) -> Option<String> {
    const PAT: &[u8] = b"<input type=\"hidden\" name=\"csrf\" value=\"";
    let body = &body[..body.len().min(MAX_SCAN)];
    let mut found = None;
    let mut i = 0;
    while let Some(at) = body[i..].windows(PAT.len()).position(|w| w == PAT) {
        let start = i + at + PAT.len();
        let rest = &body[start..];
        let end = rest.iter().position(|b| *b == b'"')?;
        let v = &rest[..end];
        if found.is_some()
            || v.is_empty()
            || v.len() > MAX_CSRF
            || rest.get(end + 1) != Some(&b'>')
            || !v
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
        {
            return None;
        }
        found = Some(String::from_utf8_lossy(v).into_owned());
        i = start + end;
    }
    found
}

/// `lfrg`'s session with one server.
#[derive(Debug)]
pub struct Session {
    t: HttpTransport,
    /// The transport of the sign-out at the end (a shorter timeout).
    end_t: HttpTransport,
    server: String,
    origin: String,
    cfg: Config,
    env: Mutex<Env>,
    jar: Mutex<Jar>,
    signing_in: Mutex<()>,
    max_body: u64,
}

/// What `client.toml` says that the session depends on.
fn same_setup(a: &Config, b: &Config) -> bool {
    a.server == b.server
        && a.pin == b.pin
        && a.pin_chain == b.pin_chain
        && a.ca_file == b.ca_file
        && a.token_file == b.token_file
        && a.token_command == b.token_command
}

fn user_agent() -> String {
    format!("lfrg/{}", env!("CARGO_PKG_VERSION"))
}

fn reason(e: &FramedError) -> &'static str {
    match e {
        FramedError::Refused => "connection refused",
        FramedError::Cut => "cut off",
        FramedError::Timeout => "timed out",
        FramedError::Tls(_) | FramedError::Pin(_) => "TLS",
        FramedError::Malformed | FramedError::Request(_) | FramedError::Large => "malformed",
    }
}

impl Session {
    /// Load `client.toml` and require a pin, before any request. `timeout`
    /// bounds one exchange (150 s outside tests).
    pub fn new(env: Env, timeout: Duration) -> Result<Session, StartError> {
        let cfg = auth::load_config(&env).map_err(StartError::Setup)?;
        let server = crate::server_url(&env, None, &cfg).map_err(StartError::Setup)?;
        if cfg.pin.is_none() {
            return Err(StartError::Unpinned(server));
        }
        let ca = crate::read_ca(cfg.ca_file.as_deref()).map_err(StartError::Setup)?;
        let tls = crate::tls_for(&cfg, ca).map_err(StartError::Setup)?;
        let t = HttpTransport::with_tls_timeout(&tls, timeout)
            .map_err(|e| StartError::Setup(e.to_string()))?;
        let end_t = HttpTransport::with_tls_timeout(&tls, END_TIME.min(timeout))
            .map_err(|e| StartError::Setup(e.to_string()))?;
        let origin = crate::transport::origin_of(&server)
            .ok_or_else(|| StartError::Setup(format!("{server}: not a URL")))?;
        // The token source must give a token now (its own texts if not).
        let tok = Self::read_token(&mut env.clone(), &cfg, &server).map_err(StartError::Setup)?;
        wipe(tok);
        Ok(Session {
            t,
            end_t,
            server,
            origin,
            cfg,
            env: Mutex::new(env),
            jar: Mutex::new(Jar::default()),
            signing_in: Mutex::new(()),
            max_body: MAX_BODY,
        })
    }

    /// The server's URL.
    pub fn server(&self) -> &str {
        &self.server
    }

    /// The configured pin (`sha256/<hex>`).
    pub fn pin(&self) -> &str {
        self.cfg.pin.as_deref().unwrap_or("")
    }

    /// Cap the bytes of a passed answer (tests).
    pub fn with_max_body(mut self, n: u64) -> Session {
        self.max_body = n;
        self
    }

    fn read_token(env: &mut Env, cfg: &Config, server: &str) -> Result<String, String> {
        auth::token(env, cfg, None, server).map(|(t, _)| t)
    }

    /// The token, read now; a file being rewritten is read once more.
    fn token_now(&self, cfg: &Config) -> Result<String, ()> {
        let mut env = self.env.lock().expect("env lock").clone();
        match Self::read_token(&mut env, cfg, &self.server) {
            Ok(t) => Ok(t),
            Err(_) => {
                std::thread::sleep(REREAD);
                Self::read_token(&mut env, cfg, &self.server).map_err(|_| ())
            }
        }
    }

    fn get(&self, t: &HttpTransport, path: &str, cookie: bool) -> Result<Reply, FramedError> {
        let mut h = vec![
            ("user-agent", user_agent()),
            ("accept", "text/html".to_string()),
        ];
        if cookie {
            if let Some(c) = self.jar.lock().expect("jar lock").header() {
                h.push(("cookie", c));
            }
        }
        t.request_framed(
            "GET",
            &format!("{}{path}", self.server),
            &h,
            None,
            self.max_body,
        )
    }

    fn post_form(&self, t: &HttpTransport, path: &str, body: &[u8]) -> Result<Reply, FramedError> {
        let mut h = vec![
            ("user-agent", user_agent()),
            ("origin", self.origin.clone()),
            (
                "content-type",
                "application/x-www-form-urlencoded".to_string(),
            ),
        ];
        if let Some(c) = self.jar.lock().expect("jar lock").header() {
            h.push(("cookie", c));
        }
        t.request_framed(
            "POST",
            &format!("{}{path}", self.server),
            &h,
            Some(body),
            self.max_body,
        )
    }

    fn unreachable(e: FramedError) -> StartError {
        match e {
            FramedError::Pin(text) => StartError::Pin(text),
            other => StartError::Unreachable(reason(&other).to_string()),
        }
    }

    /// `GET /v1/whoami` with the token: the principal, if the server says.
    pub fn whoami(&self) -> Result<Option<String>, StartError> {
        let token = self
            .token_now(&self.cfg)
            .map_err(|_| StartError::Setup("the token file could not be read".to_string()))?;
        let h = [
            ("authorization", format!("Bearer {token}")),
            ("accept", "application/json".to_string()),
            ("user-agent", user_agent()),
        ];
        let r = self.t.request_framed(
            "GET",
            &format!("{}/v1/whoami", self.server),
            &h,
            None,
            self.max_body,
        );
        let [(_, auth_line), _, _] = h;
        wipe(auth_line);
        wipe(token);
        let r = r.map_err(Self::unreachable)?;
        match r.status {
            200 => {
                let v: serde_json::Value =
                    serde_json::from_slice(&r.body).unwrap_or(serde_json::Value::Null);
                let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
                Ok(s("principal")
                    .or_else(|| s("id"))
                    .or_else(|| v["principal"]["id"].as_str().map(str::to_string)))
            }
            // The server refuses its own name, not the token.
            403 if crate::whoami::forbidden_host(&r.body) => Err(StartError::Host(403)),
            401 | 403 => Err(StartError::Token(r.status)),
            404 => Ok(None),
            s => Err(StartError::Upstream(s)),
        }
    }

    /// Sign in (at the start, and again when the server's session ended).
    pub fn sign_in(&self) -> Result<(), StartError> {
        self.sign_in_with(&self.cfg)
    }

    fn sign_in_with(&self, cfg: &Config) -> Result<(), StartError> {
        self.jar.lock().expect("jar lock").cookies.clear();
        let r = self
            .get(&self.t, "/login", false)
            .map_err(Self::unreachable)?;
        match r.status {
            200 => {}
            300..=399 if !r.header("location").is_some_and(|l| l.starts_with('/')) => {
                return Err(StartError::Oidc);
            }
            400 => return Err(StartError::Host(400)),
            503 => return Err(StartError::Unavailable),
            s => return Err(StartError::Upstream(s)),
        }
        let html = r
            .header("content-type")
            .is_some_and(|c| c.trim_start().starts_with("text/html"));
        let Some(csrf) = csrf_field(&r.body).filter(|_| html) else {
            return Err(StartError::Upstream(200));
        };
        self.jar
            .lock()
            .expect("jar lock")
            .take(&r, SystemTime::now());
        let token = self.token_now(cfg).map_err(|_| StartError::Token(0))?;
        let body = auth::form(&[("csrf", &csrf), ("token", &token)]);
        wipe(token);
        let r = self.post_form(&self.t, "/login", body.as_bytes());
        wipe(body);
        let r = r.map_err(Self::unreachable)?;
        match r.status {
            300..=399 if r.headers.iter().any(|(n, _)| n == "set-cookie") => {
                let mut jar = self.jar.lock().expect("jar lock");
                jar.take(&r, SystemTime::now());
                jar.generation += 1;
                Ok(())
            }
            200 => Err(StartError::Token(200)),
            403 => Err(StartError::Host(403)),
            503 => Err(StartError::Unavailable),
            s => Err(StartError::Upstream(s)),
        }
    }

    /// The page's failure for a transport error: on another certificate,
    /// a changed `client.toml` is said instead.
    fn fail(&self, e: FramedError) -> Fail {
        match e {
            FramedError::Pin(_) => {
                if self.setup_changed() {
                    Fail::Config
                } else {
                    Fail::Pin
                }
            }
            FramedError::Large => Fail::Large,
            FramedError::Timeout => Fail::Timeout,
            FramedError::Malformed | FramedError::Request(_) => Fail::Upstream("malformed"),
            other => Fail::Unreachable(reason(&other)),
        }
    }

    fn reload(&self) -> Option<Config> {
        let env = self.env.lock().expect("env lock").clone();
        auth::load_config(&env).ok()
    }

    fn setup_changed(&self) -> bool {
        self.reload().is_none_or(|c| !same_setup(&c, &self.cfg))
    }

    /// Sign in again unless another request already did since `seen`.
    fn sign_in_again(&self, seen: u64) -> Result<(), Fail> {
        let _one = self.signing_in.lock().expect("sign-in lock");
        if self.jar.lock().expect("jar lock").generation != seen {
            return Ok(());
        }
        let Some(now) = self.reload().filter(|c| same_setup(c, &self.cfg)) else {
            return Err(Fail::Config);
        };
        match self.sign_in_with(&now) {
            Ok(()) => Ok(()),
            Err(StartError::Pin(_)) => Err(if self.setup_changed() {
                Fail::Config
            } else {
                Fail::Pin
            }),
            Err(StartError::Token(_)) => Err(Fail::Token),
            Err(StartError::Unreachable(_)) => Err(Fail::Unreachable("connection refused")),
            Err(_) => Err(Fail::Upstream("malformed")),
        }
    }

    /// Sign out of the server at the end: the page's sign-out field, then
    /// `POST /logout`; best effort, at most about 5 s.
    pub fn sign_out(&self) {
        let until = Instant::now() + END_TIME;
        let Ok(r) = self.get(&self.end_t, "/repos", true) else {
            return;
        };
        let Some(csrf) = csrf_field(&r.body) else {
            return;
        };
        if Instant::now() >= until {
            return;
        }
        let body = auth::form(&[("csrf", &csrf)]);
        let _ = self.post_form(&self.end_t, "/logout", body.as_bytes());
        self.jar.lock().expect("jar lock").cookies.clear();
    }
}

impl Upstream for Session {
    fn forward(&self, f: &Forward) -> Result<Reply, Fail> {
        let post = f.method == "POST";
        for attempt in 0..2 {
            let (seen, cookie) = {
                let jar = self.jar.lock().expect("jar lock");
                (jar.generation, jar.header())
            };
            let mut h: Vec<(&str, String)> =
                f.headers.iter().map(|(n, v)| (*n, v.clone())).collect();
            h.push(("user-agent", user_agent()));
            if let Some(c) = cookie {
                h.push(("cookie", c));
            }
            if post {
                h.push(("origin", self.origin.clone()));
            }
            let r = self
                .t
                .request_framed(
                    &f.method,
                    &format!("{}{}", self.server, f.target),
                    &h,
                    f.body.as_deref(),
                    self.max_body,
                )
                .map_err(|e| self.fail(e))?;
            self.jar
                .lock()
                .expect("jar lock")
                .take(&r, SystemTime::now());
            let signed_out = (300..400).contains(&r.status)
                && r.header("location")
                    .is_some_and(|l| l.starts_with("/login"));
            if post || !signed_out {
                return Ok(r);
            }
            if attempt == 1 {
                return Err(Fail::Token);
            }
            self.sign_in_again(seen)?;
        }
        Err(Fail::Token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_form_field_is_found_once_and_bounded() {
        let one =
            br#"<form><input type="hidden" name="csrf" value="abc_-9"><input name="token"></form>"#;
        assert_eq!(csrf_field(one).as_deref(), Some("abc_-9"));
        let two = [&one[..], &one[..]].concat();
        assert_eq!(csrf_field(&two), None);
        let long = format!(
            r#"<input type="hidden" name="csrf" value="{}">"#,
            "a".repeat(129)
        );
        assert_eq!(csrf_field(long.as_bytes()), None);
        assert_eq!(
            csrf_field(br#"<input type="hidden" name="csrf" value="a&quot;b">"#),
            None
        );
        let late = [vec![b' '; 70 << 10], one.to_vec()].concat();
        assert_eq!(csrf_field(&late), None);
    }

    #[test]
    fn the_jar_keeps_name_and_value_and_removes_expired() {
        let mut j = Jar::default();
        let r = |v: &str| Reply {
            status: 200,
            headers: vec![("set-cookie".into(), v.into())],
            body: vec![],
        };
        let now = SystemTime::now();
        j.take(
            &r("__Host-lf_login=p1; Path=/; Secure; HttpOnly; Max-Age=600"),
            now,
        );
        j.take(
            &r("__Host-lf_session=s1; Path=/; Secure; HttpOnly; SameSite=Strict"),
            now,
        );
        assert_eq!(
            j.header().as_deref(),
            Some("__Host-lf_login=p1; __Host-lf_session=s1")
        );
        j.take(
            &r("__Host-lf_login=; Path=/; Secure; HttpOnly; Max-Age=0"),
            now,
        );
        j.take(&r("x=1; Expires=Thu, 01 Jan 1970 00:00:00 GMT"), now);
        assert_eq!(j.header().as_deref(), Some("__Host-lf_session=s1"));
        for i in 0..20 {
            j.take(&r(&format!("c{i}=v")), now);
        }
        assert_eq!(j.cookies.len(), MAX_COOKIES);
        assert_eq!(
            http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777))
        );
    }
}

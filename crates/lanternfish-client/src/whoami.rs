//! `GET /v1/whoami` (R124 `team-eval.md` §3.1): the caller's own
//! principal, kind and credential expiry. Used by `lfrg setup` (the
//! check before anything is saved), `lfrg whoami`, and the search footer
//! of an enrolled (`lfe_`) token.
//!
//! **Expiry, shown as the operator CLI shows it (P3).** `expires_at` is
//! the first instant the token no longer works (unix ms). `principal
//! add|list` print the *last day* it works, `ms_date(expires_at - 1)`, in
//! UTC: `--until 2027-01-11` is `expires_at` 2027-01-12T00:00:00Z and is
//! printed `2027-01-11`. lfrg prints the same date, and in `setup` and
//! `whoami` also the instant: `2027-01-11 (the last day, UTC; access ends
//! 2027-01-12T00:00:00Z)`.
//!
//! **An identity provider's token** (OIDC) has no end of access the
//! operator set, but the access token itself expires, often in minutes:
//! the server gives that instant as `token_expires_at` (the verified `exp`
//! claim). `whoami` and `setup` print it, and with a saved `lfrg login`
//! say whether lfrg renews it (a refresh token) or the sign-in must be
//! repeated. The search footer asks the server only for an enrolled
//! token; for a saved sign-in it prints the expiry the login saved, in
//! the same words. An expiry already past is said to be past (`expired
//! …`) with what happens next. No warning: the operator cannot extend it.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Parser;
use serde_json::Value;

use crate::auth::{self, Source};
use crate::escape::Escaper;
use crate::transport::Transport;
use crate::{EXIT_ERROR, Sys, say};

/// The warning threshold, as the operator CLI's `expiring` (§3.1).
pub const EXPIRING: Duration = Duration::from_secs(3 * 86_400);

/// What `GET /v1/whoami` said.
#[derive(Debug, Default, Clone)]
pub struct Whoami {
    /// The principal id.
    pub principal: Option<String>,
    /// Its kind (`enrolled`, `user`, …).
    pub kind: Option<String>,
    /// `expires_at` as unix ms (the server's shape).
    pub expires_ms: Option<u64>,
    /// `expires_at` given as a string (kept as given).
    pub expires_text: Option<String>,
    /// `token_expires_at` as unix ms: the presented token's own expiry
    /// (an identity provider's access token).
    pub token_expires_ms: Option<u64>,
    /// The server has no `/v1/whoami` (404).
    pub unchecked: bool,
}

/// `GET {server}/v1/whoami` with `token`. A 401 or 403 is the one refusal
/// message ([`auth::refused_message`]); `403 forbidden_host` is the
/// server's `Host` allowlist (R128), not the token.
pub fn fetch(
    t: &dyn Transport,
    server: &str,
    token: &str,
    source: &Source,
) -> Result<Whoami, String> {
    fetch_status(t, server, token, source).map_err(|(_, m)| m)
}

/// [`fetch`] with the HTTP status of a refusal (401 or 403), so a caller
/// can refresh a saved sign-in on a 401 before blaming it.
fn fetch_status(
    t: &dyn Transport,
    server: &str,
    token: &str,
    source: &Source,
) -> Result<Whoami, (Option<u16>, String)> {
    let r = t
        .request(
            "GET",
            &format!("{server}/v1/whoami"),
            &[
                ("authorization", format!("Bearer {token}")),
                ("accept", "application/json".into()),
            ],
            None,
        )
        .map_err(|e| (None, unreachable(server, &e.to_string())))?;
    match r.status {
        200 => {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
            Ok(Whoami {
                principal: s("principal")
                    .or_else(|| s("id"))
                    .or_else(|| v["principal"]["id"].as_str().map(str::to_string)),
                kind: s("kind"),
                expires_ms: v["expires_at"].as_u64(),
                expires_text: v["expires_at"].as_str().map(str::to_string),
                token_expires_ms: v["token_expires_at"].as_u64(),
                unchecked: false,
            })
        }
        403 if forbidden_host(&r.body) => Err((
            Some(403),
            format!(
                "the server does not accept the name {} (HTTP 403 forbidden_host): this is not \
                 the token; ask your operator to add that name to serve.allowed_hosts",
                server.split_once("://").map_or(server, |(_, a)| a)
            ),
        )),
        401 | 403 => Err((
            Some(r.status),
            auth::refused_message(r.status, token, source),
        )),
        404 => Ok(Whoami {
            unchecked: true,
            ..Whoami::default()
        }),
        s => Err((None, format!("{server}/v1/whoami answered HTTP {s}"))),
    }
}

/// A connection failure, with what to try (P6).
pub fn unreachable(server: &str, e: &str) -> String {
    format!(
        "cannot connect to {server} ({e}): check that the server is running and that this \
         machine can reach that address (VPN, firewall, the name or address the operator \
         published); if it moved, ask your operator for a new line"
    )
}

/// A body of `{"error":{"code":"forbidden_host"}}` (R128).
pub(crate) fn forbidden_host(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body)
        .is_ok_and(|v| v["error"]["code"].as_str() == Some("forbidden_host"))
}

fn rfc3339_ms(ms: u64) -> String {
    lanternfish_core::time::rfc3339(UNIX_EPOCH + Duration::from_millis(ms))
}

/// The last day the token works, UTC, as `principal list` prints it.
pub fn last_day(ms: u64) -> String {
    rfc3339_ms(ms.saturating_sub(1))[..10].to_string()
}

/// A token's own expiry (unix ms) as `whoami`, `setup` and the search
/// footer print it: whether it is already past at `now`, and the instant
/// with, for a saved sign-in, what lfrg does next. A past expiry is said
/// to be past: with a refresh token lfrg renews it on the next request
/// (the server's 401), without one the sign-in must be repeated. A
/// static token's instant is printed alone, as before.
fn token_expiry(ms: u64, source: &Source, now: SystemTime) -> (bool, String) {
    let at = rfc3339_ms(ms);
    let past = UNIX_EPOCH + Duration::from_millis(ms) <= now;
    let text = match source {
        Source::Saved(s) if past && s.refresh_token.is_some() => {
            format!("expired {at} (renewed on the next request)")
        }
        Source::Saved(_) if past => format!("expired {at} (run `lfrg login` again)"),
        Source::Saved(s) if s.refresh_token.is_some() => format!("{at} (renewed automatically)"),
        Source::Saved(_) => format!("{at} (then run `lfrg login` again)"),
        Source::Static => at,
    };
    (past && matches!(source, Source::Saved(_)), text)
}

/// The footer's part for a saved sign-in: ` · expires …` (or ` · expired
/// …` once past at `now`) from the expiry the login saved (no request);
/// empty when it saved none.
fn saved_footer(source: &Source, now: SystemTime) -> String {
    match source {
        Source::Saved(s) => s.expires_at.map_or_else(String::new, |secs| {
            match token_expiry(secs.saturating_mul(1000), source, now) {
                (true, text) => format!(" · {text}"),
                (false, text) => format!(" · expires {text}"),
            }
        }),
        Source::Static => String::new(),
    }
}

impl Whoami {
    /// The expiry for `setup` and `whoami`: the date and the instant, or
    /// `never`; `None` when the server gave none it could say.
    pub fn expiry_long(&self) -> String {
        match (&self.expires_ms, &self.expires_text) {
            (Some(ms), _) => format!(
                "{} (the last day, UTC; access ends {})",
                last_day(*ms),
                rfc3339_ms(*ms)
            ),
            (None, Some(t)) => t.clone(),
            (None, None) => "never".into(),
        }
    }

    /// `whoami`'s `expires:` value with the token's `source`: the
    /// principal's expiry when the server gives one ([`Self::expiry_long`],
    /// unchanged), else the token's own instant and, for a saved sign-in,
    /// whether lfrg renews it; `never` only when neither expires.
    pub(crate) fn expiry_for(&self, source: &Source, now: SystemTime) -> String {
        let principal_ends = self.expires_ms.is_some() || self.expires_text.is_some();
        let Some(ms) = self.token_expires_ms.filter(|_| !principal_ends) else {
            return self.expiry_long();
        };
        token_expiry(ms, source, now).1
    }

    /// Whether the server gave any expiry: the principal's or the token's.
    pub(crate) fn expires(&self) -> bool {
        self.expires_ms.is_some() || self.expires_text.is_some() || self.token_expires_ms.is_some()
    }

    /// The footer's part: ` · as P, expires DATE` (unescaped: the footer
    /// is escaped as a whole).
    fn footer(&self) -> Option<String> {
        let p = self.principal.as_deref()?;
        let mut s = format!(" · as {p}");
        if let Some(ms) = self.expires_ms {
            s.push_str(&format!(", expires {}", last_day(ms)));
        } else if let Some(t) = &self.expires_text {
            s.push_str(&format!(", expires {t}"));
        }
        Some(s)
    }

    /// The warning when access ends within [`EXPIRING`] of `now`.
    fn warning(&self, now: SystemTime, esc: &Escaper) -> Option<String> {
        let ms = self.expires_ms?;
        let end = UNIX_EPOCH + Duration::from_millis(ms);
        let left = end.duration_since(now).ok()?;
        if left > EXPIRING {
            return None;
        }
        let hours = left.as_secs() / 3600;
        let when = if hours >= 48 {
            format!("in {} days", hours / 24)
        } else {
            format!("in {hours} hours")
        };
        Some(format!(
            "warning: your access as {} ends {} ({when}); ask your operator to extend it (principal extend) before then",
            esc.text(self.principal.as_deref().unwrap_or("(unnamed)")),
            rfc3339_ms(ms)
        ))
    }
}

/// For the search footer (§3.1): with an enrolled (`lfe_`) token, ask
/// `whoami` and return the footer's suffix, printing the expiry warning
/// (a line before the footer, which stays the last `lfrg:` line). Any
/// failure is silent and changes nothing: the answer is the search's.
/// With a saved sign-in (`lfrg login`), the access token's expiry the
/// login saved, worded as `whoami` words it, without a request; any other
/// token: nothing (lfrg holds no expiry for it, and a request per search
/// only for that is not worth it). The suffix is not escaped; the caller
/// escapes the whole footer.
pub(crate) fn footer_suffix(
    sys: &mut dyn Sys,
    t: &dyn Transport,
    server: &str,
    token: &str,
    source: &Source,
    esc: &Escaper,
) -> String {
    if !auth::is_enrolled(token) {
        return saved_footer(source, SystemTime::now());
    }
    let Ok(w) = fetch(t, server, token, source) else {
        return String::new();
    };
    if w.unchecked {
        return String::new();
    }
    if let Some(warn) = w.warning(SystemTime::now(), esc) {
        say(sys, &warn);
    }
    w.footer().unwrap_or_default()
}

/// `lfrg whoami`: who the server says this token is.
#[derive(Debug, Parser)]
#[command(name = "lfrg whoami")]
pub struct WhoamiCli {
    /// The server's URL (else the config's `server`, else
    /// LANTERNFISH_SERVER).
    #[arg(long = "server", value_name = "URL")]
    pub server: Option<String>,
    /// Read the token from this file (mode 0600).
    #[arg(long = "token-file", value_name = "PATH")]
    pub token_file: Option<String>,
    /// Trust only the certificates in this PEM file.
    #[arg(long = "ca-file", value_name = "PATH")]
    pub ca_file: Option<String>,
}

/// `lfrg whoami …`: prints `server:`, `principal:` and `expires:` on
/// stdout; exit 0, or 2 with the reason on stderr.
pub fn run(argv: Vec<String>, sys: &mut dyn Sys, esc: &Escaper) -> i32 {
    let mut a = argv;
    a.remove(1);
    a[0] = "lfrg whoami".into();
    let cli = match WhoamiCli::try_parse_from(&a) {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { EXIT_ERROR } else { 0 };
            let text = e.render().to_string();
            if code == 0 {
                let _ = write!(sys.out(), "{text}");
            } else {
                let _ = write!(sys.err(), "{text}");
            }
            return code;
        }
    };
    let res = (|| -> Result<(String, Whoami, Source), String> {
        let cfg = auth::load_config(sys)?;
        let server = crate::server_url(sys, cli.server.as_deref(), &cfg)?;
        let ca = crate::read_ca(cli.ca_file.as_deref().or(cfg.ca_file.as_deref()))?;
        let (token, source) = auth::token(sys, &cfg, cli.token_file.as_deref(), &server)?;
        let tls = crate::tls_for(&cfg, ca)?;
        let t = sys.transport(&tls).map_err(|e| e.to_string())?;
        let (w, source) = match fetch_status(t.as_ref(), &server, &token, &source) {
            Ok(w) => (w, source),
            // Like a search: a saved sign-in is refreshed once on a 401
            // before it is blamed (R124 L-2).
            Err((Some(401), m)) => match &source {
                Source::Saved(s) => match auth::refresh_saved(sys, t.as_ref(), &server, s) {
                    Some((n, warn)) => {
                        if let Some(w) = warn {
                            let tty = sys.err_is_tty();
                            say(sys, &Escaper::for_stderr(tty).text(&w));
                        }
                        let src = Source::Saved(n.clone());
                        (fetch(t.as_ref(), &server, &n.access_token, &src)?, src)
                    }
                    None => return Err(m),
                },
                _ => return Err(m),
            },
            Err((_, m)) => return Err(m),
        };
        if w.unchecked {
            return Err(format!(
                "{server} has no /v1/whoami (a server older than this client expects): it cannot say who this token is"
            ));
        }
        Ok((server, w, source))
    })();
    match res {
        Ok((server, w, source)) => {
            let out_esc = Escaper::for_stderr(sys.out_is_tty());
            let mut p = out_esc.text(w.principal.as_deref().unwrap_or("(unnamed)"));
            if let Some(k) = &w.kind {
                p.push_str(&format!(" ({})", out_esc.text(k)));
            }
            let lines = [
                format!("server: {}", out_esc.text(&server)),
                format!("principal: {p}"),
                format!(
                    "expires: {}",
                    out_esc.text(&w.expiry_for(&source, SystemTime::now()))
                ),
            ];
            let out = sys.out();
            for l in lines {
                let _ = writeln!(out, "{l}");
            }
            if let Some(warn) = w.warning(SystemTime::now(), esc) {
                say(sys, &warn);
            }
            0
        }
        Err(e) => {
            say(sys, &esc.text(&e));
            EXIT_ERROR
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_day_is_the_operator_clis_date() {
        // `--until 2027-01-11`: expires_at 2027-01-12T00:00:00Z.
        assert_eq!(last_day(1_799_712_000_000), "2027-01-11");
        assert_eq!(last_day(1_799_712_000_001), "2027-01-12");
        assert_eq!(last_day(0), "1970-01-01");
    }

    #[test]
    fn a_past_token_expiry_says_expired() {
        let saved = |rt: Option<&str>| {
            Source::Saved(auth::Saved {
                access_token: "AT".into(),
                refresh_token: rt.map(str::to_string),
                expires_at: Some(1_000_000),
                token_endpoint: "https://idp.example.test/token".into(),
                client_id: "c".into(),
            })
        };
        let ms = 1_000_000_000;
        let at = "1970-01-12T13:46:40Z";
        let before = UNIX_EPOCH + Duration::from_millis(ms - 1);
        let on = UNIX_EPOCH + Duration::from_millis(ms);
        let renews = saved(Some("RT"));
        let once = saved(None);
        assert_eq!(
            token_expiry(ms, &renews, before),
            (false, format!("{at} (renewed automatically)"))
        );
        assert_eq!(
            token_expiry(ms, &once, before),
            (false, format!("{at} (then run `lfrg login` again)"))
        );
        // `exp` is the first instant the token no longer works.
        assert_eq!(
            token_expiry(ms, &renews, on),
            (true, format!("expired {at} (renewed on the next request)"))
        );
        assert_eq!(
            token_expiry(ms, &once, on),
            (true, format!("expired {at} (run `lfrg login` again)"))
        );
        assert_eq!(token_expiry(ms, &Source::Static, on), (false, at.into()));
        assert_eq!(
            saved_footer(&renews, on),
            format!(" · expired {at} (renewed on the next request)")
        );
        assert_eq!(
            saved_footer(&renews, before),
            format!(" · expires {at} (renewed automatically)")
        );
    }

    #[test]
    fn warning_only_within_three_days() {
        let esc = Escaper::for_stderr(false);
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = |secs: u64| Whoami {
            principal: Some("eval:j".into()),
            expires_ms: Some((1_000_000 + secs) * 1000),
            ..Whoami::default()
        };
        assert!(at(3 * 86_400 + 1).warning(now, &esc).is_none());
        assert!(
            at(3 * 86_400)
                .warning(now, &esc)
                .unwrap()
                .contains("in 3 days")
        );
        assert!(
            at(5 * 3600)
                .warning(now, &esc)
                .unwrap()
                .contains("in 5 hours")
        );
        assert!(Whoami::default().warning(now, &esc).is_none());
    }
}

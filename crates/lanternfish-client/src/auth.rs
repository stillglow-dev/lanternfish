//! Tokens and `lfrg login` (design §3).
//!
//! Sources, in order: `--token-file` / `LANTERNFISH_TOKEN_FILE` (a 0600
//! file owned by the user), `LANTERNFISH_TOKEN`, the config's
//! `token_file` (written by `lfrg setup`, the same 0600 rule) or
//! `token_command` (run without a shell), then a token `lfrg login` saved.
//! The server mints no tokens: `lfrg login` asks the server's identity
//! provider, found through RFC 9728 metadata named in the server's 401
//! (or `--issuer`), with the device grant (RFC 8628) or authorization code
//! with PKCE on a loopback redirect (RFC 7636, RFC 8252). A token never
//! appears in any output.

use std::collections::BTreeMap;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::Sys;
use crate::transport::{Reply, Transport, host_of, is_loopback_host, origin_of, url_allowed};

/// The client's config file (`client.toml`): what an operator hands out.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The server's URL.
    pub server: Option<String>,
    /// The public client id registered at the identity provider.
    pub client_id: Option<String>,
    /// Scopes for `lfrg login`.
    pub scope: Option<String>,
    /// The issuer, when the server publishes no RFC 9728 metadata.
    pub issuer: Option<String>,
    /// A file (mode 0600) whose first line is a token: what the quick
    /// start writes. After `LANTERNFISH_TOKEN_FILE` and
    /// `LANTERNFISH_TOKEN`, before `token_command`. `lfrg setup` writes
    /// one too, bound to its server and pin (design `lfrg-mcp.md`).
    pub token_file: Option<String>,
    /// A command (argv, no shell) whose stdout is a token.
    pub token_command: Option<Vec<String>>,
    /// A PEM file of the only CAs to trust.
    pub ca_file: Option<String>,
    /// `sha256/<hex>` of the server's certificate (`lfrg setup`): the
    /// server's origin accepts exactly that certificate (design
    /// `lfrg-mcp.md` §3).
    pub pin: Option<String>,
    /// The pinned certificate's chain was verified at setup and is
    /// verified on every connection too.
    pub pin_chain: Option<bool>,
    /// `lfrg mcp` asks the server for the text of an answer alone, as its
    /// flag `--text-only` does.
    pub text_only: Option<bool>,
}

impl Config {
    /// The pin for the configured server, if any. Bound to the config's
    /// own `server`, whatever `--server` says.
    pub fn pin(&self) -> Result<Option<crate::pin::Pin>, String> {
        let Some(fp) = &self.pin else {
            return Ok(None);
        };
        let server = self
            .server
            .as_deref()
            .ok_or("client.toml has a pin but no server")?;
        crate::pin::Pin::for_server(
            server.trim_end_matches('/'),
            fp,
            self.pin_chain == Some(true),
        )
        .map(Some)
        .map_err(|e| format!("client.toml: {e}"))
    }
}

/// The client's config directory: `$XDG_CONFIG_HOME/lanternfish`, else
/// `$HOME/.config/lanternfish`.
pub fn config_dir(sys: &dyn Sys) -> Option<PathBuf> {
    if let Some(x) = sys.var("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(x).join("lanternfish"));
    }
    sys.var("HOME")
        .filter(|s| !s.is_empty())
        .map(|h| PathBuf::from(h).join(".config").join("lanternfish"))
}

/// Load `client.toml` (absent: the default config).
pub fn load_config(sys: &dyn Sys) -> Result<Config, String> {
    let Some(dir) = config_dir(sys) else {
        return Ok(Config::default());
    };
    let p = dir.join("client.toml");
    // It can name a command (token_command): the user's own file, and no
    // one else may write it. Checked on the open handle. (A symbolic link
    // is followed: dotfile managers link config files.)
    let mut f = match std::fs::File::open(&p) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(format!("{}: {e}", p.display())),
    };
    let md = f.metadata().map_err(|e| format!("{}: {e}", p.display()))?;
    not_writable_by_others(&p, &md)?;
    let mut s = String::new();
    f.read_to_string(&mut s)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    toml::from_str(&s).map_err(|e| format!("{}: {e}", p.display()))
}

/// `md` (of `p`) is the user's and neither group nor others may write it.
pub(crate) fn not_writable_by_others(p: &Path, md: &std::fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if md.uid() != euid() {
        return Err(format!("{}: not owned by you", p.display()));
    }
    if md.mode() & 0o022 != 0 {
        return Err(format!(
            "{}: mode {:o} is writable by others; chmod go-w it",
            p.display(),
            md.mode() & 0o777
        ));
    }
    Ok(())
}

/// The current user's id.
fn euid() -> u32 {
    // SAFETY: geteuid(2) takes no arguments, cannot fail and touches no
    // memory of ours.
    #[allow(unsafe_code)]
    unsafe {
        libc::geteuid()
    }
}

/// Open a secret file once, without following a symbolic link, and check
/// the open handle (review LOW 3: no gap between check and read): a
/// regular file, mode 0600 or stricter, owned by the user (the daemon's
/// rule for secret files).
pub fn open_secret_file(p: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                format!("{}: a symbolic link; name the file itself", p.display())
            } else {
                format!("{}: {e}", p.display())
            }
        })?;
    let md = f.metadata().map_err(|e| format!("{}: {e}", p.display()))?;
    check_secret_md(p, &md)?;
    Ok(f)
}

fn check_secret_md(p: &Path, md: &std::fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if !md.is_file() {
        return Err(format!("{}: not a regular file", p.display()));
    }
    if md.mode() & 0o077 != 0 {
        return Err(format!(
            "{}: mode {:o} lets others read it; chmod 600 it",
            p.display(),
            md.mode() & 0o777
        ));
    }
    if md.uid() != euid() {
        return Err(format!("{}: not owned by you", p.display()));
    }
    Ok(())
}

/// Most bytes of a token file.
const MAX_TOKEN_BYTES: u64 = 64 << 10;

/// The line `lfrg setup` writes under the token: the server and pin the
/// token was issued for (design `lfrg-mcp.md` §4, review M1).
pub const BINDING_PREFIX: &str = "# lfrg setup: ";

/// The binding line for `server` and `pin`.
pub fn binding_line(server: &str, pin: &str) -> String {
    format!("{BINDING_PREFIX}server={server} pin={pin}")
}

/// Where a token file says its token belongs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Binding {
    server: String,
    pin: Option<String>,
}

/// A token file's token (its first line) and its binding, if any.
fn read_token_file(p: &Path) -> Result<(String, Option<Binding>), String> {
    let f = open_secret_file(p)?;
    let mut s = String::new();
    f.take(MAX_TOKEN_BYTES)
        .read_to_string(&mut s)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    let t = s.lines().next().unwrap_or("").trim().to_string();
    if t.is_empty() {
        return Err(format!("{}: empty token file", p.display()));
    }
    let mut binding = None;
    for l in s.lines().skip(1) {
        if let Some(rest) = l.strip_prefix(BINDING_PREFIX) {
            let mut b = Binding {
                server: String::new(),
                pin: None,
            };
            for kv in rest.split_whitespace() {
                if let Some(v) = kv.strip_prefix("server=") {
                    b.server = v.to_string();
                } else if let Some(v) = kv.strip_prefix("pin=") {
                    b.pin = Some(v.to_ascii_lowercase());
                }
            }
            binding = Some(b);
        }
    }
    Ok((t, binding))
}

/// A bound token goes only to the server, with the pin, it was set up for
/// (review M1: after `setup --replace`, or a half-written setup, the file
/// may hold another server's token). An unbound file is the user's own.
fn check_binding(p: &Path, b: Option<Binding>, server: &str, cfg: &Config) -> Result<(), String> {
    let Some(b) = b else {
        return Ok(());
    };
    let want_pin = cfg.pin.as_deref().map(str::to_ascii_lowercase);
    if b.server.trim_end_matches('/') != server.trim_end_matches('/') || b.pin != want_pin {
        return Err(format!(
            "{}: this token was set up for {} (with its own certificate pin), not for {server} as client.toml names it; run `lfrg setup` again with the line for this server {QUICKSTART_FILES}",
            p.display(),
            b.server
        ));
    }
    Ok(())
}

/// The refusal for a token source a pinned config does not take (R2-L1,
/// design decision: fail closed).
fn pinned_refusal(what: &str) -> String {
    format!(
        "client.toml pins this server's certificate (lfrg setup), so lfrg sends it only the token lfrg setup saved for it; {what}: unset it, or run `lfrg setup` again with your operator's line {QUICKSTART_FILES}"
    )
}

/// How a lanternfish quick start's user gets lfrg's files back.
const QUICKSTART_FILES: &str =
    "(for a lanternfish quick start: `lanternfish-quickstart start` rewrites lfrg's files)";

/// The token in file `p` (named by `source`). A bound file must be bound
/// to `server` and the config's pin; with a pinned config an unbound file
/// is refused (R2-L1).
fn file_token(p: &Path, source: &str, server: &str, cfg: &Config) -> Result<String, String> {
    let (t, b) = read_token_file(p)?;
    if b.is_none() && cfg.pin.is_some() {
        return Err(pinned_refusal(&format!(
            "{source} names {}, a token file lfrg setup did not write",
            p.display()
        )));
    }
    check_binding(p, b, server, cfg)?;
    Ok(t)
}

/// The token in a file `lfrg setup` wrote for `server` and the config's
/// pin; an unbound file is refused (`--repin`, R2-L3).
pub(crate) fn setup_token(p: &Path, server: &str, cfg: &Config) -> Result<String, String> {
    let (t, b) = read_token_file(p)?;
    if b.is_none() {
        return Err(format!(
            "{}: a token file lfrg setup did not write; --repin rebinds only the token lfrg setup saved (run `lfrg setup` with your operator's line)",
            p.display()
        ));
    }
    check_binding(p, b, server, cfg)?;
    Ok(t)
}

/// One saved login.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Saved {
    /// The bearer token.
    pub access_token: String,
    /// A refresh token, if the identity provider gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Unix seconds when the access token expires, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    /// Where to refresh it.
    pub token_endpoint: String,
    /// The client id it was issued to.
    pub client_id: String,
}

/// `token.json`: saved logins keyed by server URL.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    version: u32,
    servers: BTreeMap<String, Saved>,
}

fn store_path(sys: &dyn Sys) -> Option<PathBuf> {
    config_dir(sys).map(|d| d.join("token.json"))
}

fn load_store(sys: &dyn Sys) -> Result<Store, String> {
    let Some(p) = store_path(sys) else {
        return Ok(Store::default());
    };
    let f = match open_secret_file(&p) {
        Ok(f) => f,
        Err(_) if std::fs::symlink_metadata(&p).is_err() => return Ok(Store::default()),
        Err(e) => return Err(e),
    };
    let mut s = String::new();
    f.take(16 << 20)
        .read_to_string(&mut s)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    serde_json::from_str(&s).map_err(|e| {
        format!(
            "{}: {e}; remove it and run `lfrg login` again (other servers' logins in it are lost)",
            p.display()
        )
    })
}

/// Save `saved` for `server` (0600, through a temporary file and a rename).
pub fn save(sys: &dyn Sys, server: &str, saved: Saved) -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let p = store_path(sys).ok_or("no config directory (set HOME or XDG_CONFIG_HOME)")?;
    let dir = p.parent().expect("token.json has a parent");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    // An existing directory keeps its mode: it must be the user's and
    // closed to others' writes, or token.json could be swapped.
    let md = std::fs::metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    not_writable_by_others(dir, &md)?;
    // Audit L5: an unreadable store is an error, never replaced by one
    // holding only this server (the others' logins would be lost).
    let mut store = load_store(sys)?;
    store.version = 1;
    store.servers.insert(server.to_string(), saved);
    let body = serde_json::to_vec_pretty(&store).expect("a store serializes");
    let tmp = dir.join(format!(".token.json.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(&body)
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(p)
}

/// Where a token came from (refresh applies to [`Source::Saved`] only).
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// A token file, the environment or a command.
    Static,
    /// `lfrg login`.
    Saved(Saved),
}

/// An enrolled principal's token (R124 `team-eval.md`: `lfe_` and 43
/// base64url characters).
pub fn is_enrolled(token: &str) -> bool {
    token.strip_prefix("lfe_").is_some_and(|b| {
        b.len() == 43
            && b.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    })
}

/// The one message for a refused token (R124 A6), in search, `lfrg mcp`,
/// `lfrg setup` and `lfrg whoami`, by where the token came from: an
/// enrolled token was revoked or expired, and only the operator can issue
/// a new line (`lfrg login` cannot help); a saved sign-in could not be
/// refreshed; any other token is named by its sources. Never the token.
pub fn refused_message(status: u16, token: &str, source: &Source) -> String {
    if status == 403 {
        // A 403 is a policy answer, not proof the token is revoked or
        // expired (R146, R124 L-2): do not say so.
        return "the server refused the request (403): it does not allow this token here; ask \
                your operator (this is a server policy, not necessarily a revoked or expired \
                token)"
            .to_string();
    }
    let head = format!("the server refused the token ({status})");
    if is_enrolled(token) {
        format!(
            "{head}: your access was revoked or has expired; ask your operator for a new line \
             (principal rotate prints one), then run `lfrg setup -` and paste it"
        )
    } else if matches!(source, Source::Saved(_)) {
        format!("{head} and the saved sign-in could not be refreshed: run `lfrg login` again")
    } else {
        format!(
            "{head}: it is wrong, revoked or expired; check the token lfrg used (--token-file, \
             LANTERNFISH_TOKEN_FILE, LANTERNFISH_TOKEN or client.toml), or, on a server with \
             sign-in, run `lfrg login`"
        )
    }
}

/// Find a token for `server`.
pub fn token(
    sys: &mut dyn Sys,
    cfg: &Config,
    token_file: Option<&str>,
    server: &str,
) -> Result<(String, Source), String> {
    let pinned = cfg.pin.is_some();
    if let Some(f) = token_file {
        return Ok((
            file_token(Path::new(f), "--token-file", server, cfg)?,
            Source::Static,
        ));
    }
    if let Some(f) = sys.var("LANTERNFISH_TOKEN_FILE").filter(|s| !s.is_empty()) {
        return Ok((
            file_token(Path::new(&f), "LANTERNFISH_TOKEN_FILE", server, cfg)?,
            Source::Static,
        ));
    }
    if let Some(t) = sys
        .var("LANTERNFISH_TOKEN")
        .filter(|s| !s.trim().is_empty())
    {
        if pinned {
            return Err(pinned_refusal("LANTERNFISH_TOKEN is set"));
        }
        return Ok((t.trim().to_string(), Source::Static));
    }
    let token_file = cfg.token_file.as_deref().filter(|f| !f.is_empty());
    if token_file.is_some() && cfg.token_command.is_some() {
        return Err("client.toml sets both token_file and token_command; keep one".into());
    }
    if let Some(f) = token_file {
        return Ok((
            file_token(Path::new(f), "client.toml's token_file", server, cfg)?,
            Source::Static,
        ));
    }
    if pinned {
        let what = if cfg.token_command.is_some() {
            "client.toml sets token_command"
        } else {
            "client.toml names no token_file"
        };
        return Err(pinned_refusal(what));
    }
    if let Some(cmd) = &cfg.token_command {
        let (prog, args) = cmd.split_first().ok_or("token_command is empty")?;
        let out = std::process::Command::new(prog)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit())
            .output()
            .map_err(|e| format!("token_command: {e}"))?;
        if !out.status.success() {
            return Err(format!("token_command exited with {}", out.status));
        }
        let t = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if t.is_empty() {
            return Err("token_command printed no token".into());
        }
        return Ok((t, Source::Static));
    }
    let store = load_store(sys)?;
    if let Some(s) = store.servers.get(server) {
        return Ok((s.access_token.clone(), Source::Saved(s.clone())));
    }
    Err("no token: run `lfrg login`, or set LANTERNFISH_TOKEN_FILE or LANTERNFISH_TOKEN".into())
}

// ------------------------------------------------------------- encoding

/// Percent-encode for a form or query value (RFC 3986 unreserved kept).
pub fn pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn pct_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(h, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// `application/x-www-form-urlencoded`.
pub fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", pct(k), pct(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// base64url without padding (RFC 7636 §A).
pub fn b64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        let k = chunk.len() + 1;
        for i in 0..k {
            out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// The S256 challenge of `verifier`.
pub fn s256(verifier: &str) -> String {
    b64url(&Sha256::digest(verifier.as_bytes()))
}

fn random_token(n: usize) -> String {
    use rand::RngCore;
    let mut b = vec![0u8; n];
    rand::rng().fill_bytes(&mut b);
    b64url(&b)
}

// ------------------------------------------------------------ discovery

/// A JSON parse error as an error text may carry it: serde's category,
/// line and column, never its message (R118; the scm crate's
/// `hosts::json_error` from R116, which this crate cannot link). The
/// body is the identity provider's or the token endpoint's, untrusted.
fn json_error(e: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let category = match e.classify() {
        Category::Io => "io",
        Category::Syntax => "syntax",
        Category::Data => "data",
        Category::Eof => "eof",
    };
    format!("{category} at line {} column {}", e.line(), e.column())
}

/// Parse an identity-provider body; an error names `what` and the
/// [`json_error`] only.
fn parse_body(what: &str, body: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(body).map_err(|e| format!("{what}: bad JSON ({})", json_error(&e)))
}

fn get_json(t: &dyn Transport, url: &str) -> Result<Value, String> {
    if !url_allowed(url) {
        return Err(format!(
            "refusing {url}: only https (or http to loopback) is used"
        ));
    }
    let r = t
        .request("GET", url, &[("accept", "application/json".into())], None)
        .map_err(|e| format!("{url}: {e}"))?;
    if r.status != 200 {
        return Err(format!("{url}: HTTP {}", r.status));
    }
    parse_body(url, &r.body)
}

fn post_form(t: &dyn Transport, url: &str, body: &str) -> Result<Reply, String> {
    if !url_allowed(url) {
        return Err(format!(
            "refusing {url}: only https (or http to loopback) is used"
        ));
    }
    t.request(
        "POST",
        url,
        &[
            ("content-type", "application/x-www-form-urlencoded".into()),
            ("accept", "application/json".into()),
        ],
        Some(body.as_bytes()),
    )
    .map_err(|e| format!("{url}: {e}"))
}

/// The `resource_metadata` URL named in a 401's `WWW-Authenticate`.
pub fn resource_metadata_url(r: &Reply) -> Option<String> {
    let h = r.header("www-authenticate")?;
    let i = h.find("resource_metadata=\"")? + "resource_metadata=\"".len();
    let end = h[i..].find('"')?;
    Some(h[i..i + end].to_string())
}

/// The identity provider's endpoints.
#[derive(Debug, Clone)]
pub struct Idp {
    /// RFC 8628 device authorization endpoint.
    pub device: Option<String>,
    /// Authorization endpoint (PKCE).
    pub authorize: Option<String>,
    /// Token endpoint.
    pub token: String,
    /// The issuer, as its openid-configuration names it.
    pub issuer: String,
    /// The server whose RFC 9728 document named the issuer; `None` when
    /// it came from `--issuer` or `client.toml`.
    pub named_by: Option<String>,
}

/// Find the issuer: from `--issuer`/config, else through the server's 401
/// and its RFC 9728 document, which must name this server as its resource.
/// What `lfrg login` says about a server whose 401 names no OIDC
/// metadata, as the quick start's does (R125).
pub const STATIC_SERVER: &str = "this server uses static tokens (its 401 names no OIDC metadata), so there is nothing to sign in to: put its token in a 0600 file and set token_file in client.toml, or LANTERNFISH_TOKEN_FILE; a quick start's `up` already did this. If it should be an OIDC server, ask your operator for the issuer (--issuer, or issuer in client.toml)";

/// The server's answer to an unauthenticated search: the 401 whose
/// `WWW-Authenticate` is the start of discovery.
fn unauthenticated(t: &dyn Transport, server: &str) -> Result<Reply, String> {
    let url = format!("{}/v1/tools/search_code", server.trim_end_matches('/'));
    let r = t
        .request(
            "POST",
            &url,
            &[("content-type", "application/json".into())],
            Some(b"{}"),
        )
        .map_err(|e| format!("{server}: {e}"))?;
    if r.status != 401 {
        return Err(format!(
            "{server}: expected 401 without a token, got HTTP {}",
            r.status
        ));
    }
    Ok(r)
}

/// Whether `server` answers 401 without naming RFC 9728 metadata: a
/// static-token server. One request; any other outcome (an error, another
/// status, metadata named) is `false`.
pub fn is_static_server(t: &dyn Transport, server: &str) -> bool {
    unauthenticated(t, server).is_ok_and(|r| resource_metadata_url(&r).is_none())
}

pub fn discover(t: &dyn Transport, server: &str, issuer: Option<&str>) -> Result<Idp, String> {
    let named_by = issuer.is_none().then(|| server.to_string());
    let issuer = match issuer {
        Some(i) => i.trim_end_matches('/').to_string(),
        None => {
            let r = unauthenticated(t, server)?;
            let meta_url = resource_metadata_url(&r).ok_or(STATIC_SERVER)?;
            // Audit L4: the metadata is the server's own, on its origin;
            // a server cannot aim the client's GET at another host.
            if origin_of(&meta_url).is_none() || origin_of(&meta_url) != origin_of(server) {
                return Err(format!(
                    "the server's metadata URL {meta_url} is not on the server's origin"
                ));
            }
            let meta = get_json(t, &meta_url)?;
            // RFC 9728 §3.3: the metadata must be for this server. The
            // resource may name a path (an MCP endpoint), so the origins
            // are compared.
            let res = meta
                .get("resource")
                .and_then(Value::as_str)
                .ok_or("the server's metadata names no resource")?;
            if origin_of(res).is_none() || origin_of(res) != origin_of(server) {
                return Err(format!("the server's metadata is for {res}, not {server}"));
            }
            let named = meta
                .get("authorization_servers")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .ok_or("the server's metadata names no authorization server")?
                .trim_end_matches('/')
                .to_string();
            // Audit L4: an issuer the server names on plain http or on a
            // loopback address would aim the login's requests (and the
            // browser) at a local service. Only the loopback server's own
            // origin is trusted so; `--issuer` chooses any other.
            let local = !named.starts_with("https://")
                || host_of(&named).is_none_or(|h| is_loopback_host(&h));
            let own = origin_of(&named).is_some()
                && origin_of(&named) == origin_of(server)
                && host_of(server).is_some_and(|h| is_loopback_host(&h));
            if local && !own {
                return Err(format!(
                    "the server names issuer {named}, on plain http or a loopback address; lfrg trusts that only on a loopback server's own origin (pass --issuer to choose an issuer yourself)"
                ));
            }
            named
        }
    };
    let oc = get_json(t, &format!("{issuer}/.well-known/openid-configuration"))?;
    let s = |k: &str| oc.get(k).and_then(Value::as_str).map(str::to_string);
    // OIDC Discovery §4.3 / RFC 8414 §3.3: the document must be the
    // issuer's own.
    let named = s("issuer").unwrap_or_default();
    if named.trim_end_matches('/') != issuer {
        return Err(format!(
            "{issuer}'s openid-configuration names issuer {named:?}, not {issuer}"
        ));
    }
    // Review M3: every endpoint the client sends a code, a verifier or a
    // client id to must be on the issuer's origin, so a server cannot pair
    // a real sign-in page with its own token endpoint (a mix-up). An
    // identity provider that splits hosts is not supported in v1.
    let home = origin_of(&issuer).ok_or_else(|| format!("issuer {issuer}: not an http(s) URL"))?;
    let on_home = |k: &str| -> Result<Option<String>, String> {
        match s(k) {
            Some(u) if origin_of(&u).as_deref() != Some(home.as_str()) => Err(format!(
                "the issuer's {k} {u} is not on the issuer's origin {home}; lfrg refuses split hosts"
            )),
            v => Ok(v),
        }
    };
    Ok(Idp {
        device: on_home("device_authorization_endpoint")?,
        authorize: on_home("authorization_endpoint")?,
        token: on_home("token_endpoint")?.ok_or("the issuer names no token_endpoint")?,
        issuer,
        named_by,
    })
}

fn saved_from(v: &Value, idp_token: &str, client_id: &str, now: u64) -> Result<Saved, String> {
    let access = v
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or("the identity provider returned no access_token")?;
    Ok(Saved {
        access_token: access.to_string(),
        refresh_token: v
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_string),
        expires_at: v.get("expires_in").and_then(Value::as_u64).map(|e| now + e),
        token_endpoint: idp_token.to_string(),
        client_id: client_id.to_string(),
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One refresh of a saved login after a 401 (design §3.3): the new
/// login, saved. A failure to save comes back as a warning: the token is
/// still used for this run, and the rotated refresh token is lost with it
/// (audit L5).
pub fn refresh_saved(
    sys: &dyn Sys,
    t: &dyn Transport,
    server: &str,
    s: &Saved,
) -> Option<(Saved, Option<String>)> {
    s.refresh_token.as_ref()?;
    let n = refresh(t, s).ok()?;
    let warn = save(sys, server, n.clone())
        .err()
        .map(|e| format!("could not save the refreshed token ({e}); run `lfrg login` again"));
    Some((n, warn))
}

/// Use a refresh token once.
pub fn refresh(t: &dyn Transport, s: &Saved) -> Result<Saved, String> {
    let rt = s.refresh_token.as_deref().ok_or("no refresh token")?;
    let r = post_form(
        t,
        &s.token_endpoint,
        &form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", rt),
            ("client_id", &s.client_id),
        ]),
    )?;
    if r.status != 200 {
        return Err(format!("refresh refused (HTTP {})", r.status));
    }
    let v: Value = parse_body("refresh", &r.body)?;
    let mut n = saved_from(&v, &s.token_endpoint, &s.client_id, now_secs())?;
    if n.refresh_token.is_none() {
        n.refresh_token = s.refresh_token.clone();
    }
    Ok(n)
}

/// The settings of one login.
#[derive(Debug, Clone)]
pub struct LoginOpts {
    /// The server.
    pub server: String,
    /// `--issuer` or the config's.
    pub issuer: Option<String>,
    /// The public client id.
    pub client_id: String,
    /// Scopes.
    pub scope: String,
    /// Force a grant: `Some(true)` device, `Some(false)` browser.
    pub device: Option<bool>,
}

/// Run `lfrg login`; returns the saved token file's path.
pub fn login(
    sys: &mut dyn Sys,
    t: &dyn Transport,
    o: &LoginOpts,
    esc: &crate::escape::Escaper,
) -> Result<PathBuf, String> {
    let idp = discover(t, &o.server, o.issuer.as_deref())?;
    let whence = match &idp.named_by {
        Some(server) => format!("named by {}", origin_of(server).unwrap_or_default()),
        None => "from your configuration".to_string(),
    };
    crate::say(
        sys,
        &esc.text(&format!(
            "signing in at {} ({whence})",
            origin_of(&idp.issuer).unwrap_or_default()
        )),
    );
    let use_device = match o.device {
        Some(d) => d,
        None => idp.device.is_some(),
    };
    let saved = if use_device {
        device_grant(sys, t, &idp, o, esc)?
    } else {
        pkce(sys, t, &idp, o, esc)?
    };
    save(sys, &o.server, saved)
}

fn device_grant(
    sys: &mut dyn Sys,
    t: &dyn Transport,
    idp: &Idp,
    o: &LoginOpts,
    esc: &crate::escape::Escaper,
) -> Result<Saved, String> {
    let dev = idp
        .device
        .as_deref()
        .ok_or("the identity provider offers no device grant; use --browser")?;
    let r = post_form(
        t,
        dev,
        &form(&[("client_id", &o.client_id), ("scope", &o.scope)]),
    )?;
    if r.status != 200 {
        // Only the status and the OAuth `error` code (RFC 8628 §3.2,
        // RFC 6749 §5.2), as the token poll reports it; never the body
        // (R118).
        let code = serde_json::from_slice::<Value>(&r.body)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string));
        return Err(match code {
            Some(c) => format!(
                "device authorization refused (HTTP {}): {}",
                r.status,
                esc.text(&c)
            ),
            None => format!("device authorization refused (HTTP {})", r.status),
        });
    }
    let v: Value = parse_body("device", &r.body)?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let device_code = s("device_code").ok_or("no device_code")?;
    let user_code = s("user_code").ok_or("no user_code")?;
    let uri = s("verification_uri")
        .or_else(|| s("verification_url"))
        .ok_or("no verification_uri")?;
    let expires = v.get("expires_in").and_then(Value::as_u64).unwrap_or(600);
    let mut interval = v
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .max(1);
    let _ = writeln!(
        sys.err(),
        "lfrg: to sign in, open {} and enter the code {}",
        esc.text(&uri),
        esc.text(&user_code)
    );
    let mut waited = 0;
    while waited < expires {
        sys.sleep(Duration::from_secs(interval));
        waited += interval;
        let r = post_form(
            t,
            &idp.token,
            &form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", &device_code),
                ("client_id", &o.client_id),
            ]),
        )?;
        let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        if r.status == 200 {
            return saved_from(&v, &idp.token, &o.client_id, now_secs());
        }
        match v.get("error").and_then(Value::as_str) {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += 5,
            Some("access_denied") => return Err("sign-in was denied".into()),
            Some("expired_token") => return Err("the code expired; run lfrg login again".into()),
            Some(e) => return Err(format!("sign-in failed: {}", esc.text(e))),
            None => return Err(format!("sign-in failed (HTTP {})", r.status)),
        }
    }
    Err("the code expired; run lfrg login again".into())
}

/// How long the loopback listener waits for the browser.
const PKCE_WAIT: Duration = Duration::from_secs(300);

fn pkce(
    sys: &mut dyn Sys,
    t: &dyn Transport,
    idp: &Idp,
    o: &LoginOpts,
    esc: &crate::escape::Escaper,
) -> Result<Saved, String> {
    let auth = idp
        .authorize
        .as_deref()
        .ok_or("the identity provider names no authorization_endpoint")?;
    if !url_allowed(auth) {
        return Err(format!("refusing {auth}: not https"));
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let verifier = random_token(32);
    let state = random_token(16);
    let sep = if auth.contains('?') { '&' } else { '?' };
    let url = format!(
        "{auth}{sep}{}",
        form(&[
            ("response_type", "code"),
            ("client_id", &o.client_id),
            ("redirect_uri", &redirect),
            ("scope", &o.scope),
            ("state", &state),
            ("code_challenge", &s256(&verifier)),
            ("code_challenge_method", "S256"),
        ])
    );
    let _ = writeln!(
        sys.err(),
        "lfrg: opening your browser to sign in; if it does not open, visit:\n  {}",
        esc.text(&url)
    );
    let _ = sys.open_browser(&url);
    let (code, got_state) = accept_callback(&listener)?;
    if got_state != state {
        return Err("the sign-in callback's state does not match; try again".into());
    }
    let r = post_form(
        t,
        &idp.token,
        &form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect),
            ("client_id", &o.client_id),
            ("code_verifier", &verifier),
        ]),
    )?;
    if r.status != 200 {
        return Err(format!("the code exchange was refused (HTTP {})", r.status));
    }
    let v: Value = parse_body("token", &r.body)?;
    saved_from(&v, &idp.token, &o.client_id, now_secs())
}

/// Wait for the sign-in callback, `GET /callback?code&state`, on the
/// loopback listener. Each connection is read on its own thread, so a
/// browser's speculative preconnect (which sends nothing) or a stray
/// request (answered 404) does not end the wait (review LOW 10); the
/// first callback does, and `state` is checked by the caller.
fn accept_callback(l: &std::net::TcpListener) -> Result<(String, String), String> {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;
    l.set_nonblocking(true).map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel::<(String, std::net::TcpStream)>();
    let start = std::time::Instant::now();
    let (target, mut stream) = loop {
        if start.elapsed() > PKCE_WAIT {
            return Err("timed out waiting for the browser".into());
        }
        match l.accept() {
            Ok((s, _)) => {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    if s.set_nonblocking(false).is_err()
                        || s.set_read_timeout(Some(Duration::from_secs(30))).is_err()
                    {
                        return;
                    }
                    let mut line = String::new();
                    if BufReader::new(&s).take(8192).read_line(&mut line).is_ok() {
                        let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                        let _ = tx.send((target, s));
                    }
                });
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.to_string()),
        }
        if let Ok((target, mut s)) = rx.recv_timeout(Duration::from_millis(50)) {
            if target.starts_with("/callback?") {
                break (target, s);
            }
            let _ = write!(
                s,
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
    };
    let query = &target["/callback?".len()..];
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for kv in query.split('&') {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        let v = pct_decode(v).ok_or("bad callback encoding")?;
        match k {
            "code" => code = Some(v),
            "state" => state = Some(v),
            "error" => error = Some(v),
            _ => {}
        }
    }
    let body = "Signed in. You can close this window.";
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    if let Some(e) = error {
        return Err(format!(
            "sign-in failed: {}",
            e.chars().take(80).collect::<String>()
        ));
    }
    Ok((
        code.ok_or("the callback has no code")?,
        state.ok_or("the callback has no state")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R118 (R116 review LOW): an identity-provider or token-endpoint
    /// body that fails to parse reaches no error text, not even through
    /// serde's message; only serde's category, line and column.
    const R118_MARKER: &str = "R118-MARKER-token-body";

    #[derive(Debug)]
    struct One(u16, Vec<u8>);

    impl Transport for One {
        fn request(
            &self,
            _method: &str,
            _url: &str,
            _headers: &[(&str, String)],
            _body: Option<&[u8]>,
        ) -> Result<Reply, crate::transport::TransportError> {
            Ok(Reply {
                status: self.0,
                headers: vec![],
                body: self.1.clone(),
            })
        }
    }

    fn assert_no_echo(what: &str, e: &str) {
        assert!(!e.contains(R118_MARKER), "{what}: {e}");
        for serde_text in ["expected", "trailing characters", "invalid", "EOF while"] {
            assert!(!e.contains(serde_text), "{what}: {e}");
        }
        assert!(
            e.contains("bad JSON (") && e.contains(" at line 1 column "),
            "{what}: {e}"
        );
    }

    #[test]
    fn unparseable_token_and_idp_bodies_are_not_echoed() {
        let bodies = [
            format!("<html>{R118_MARKER}</html>"),
            format!("nul {R118_MARKER}"),
            format!("{{\"access_token\": \"{R118_MARKER}"),
            format!("{{\"access_token\": \"x\"}} {R118_MARKER}"),
            format!("{{\"a\": \"\\q{R118_MARKER}\"}}"),
        ];
        let saved = Saved {
            access_token: "AT".into(),
            refresh_token: Some("RT".into()),
            expires_at: None,
            token_endpoint: "https://idp.example.test/token".into(),
            client_id: "c".into(),
        };
        for b in &bodies {
            let t = One(200, b.clone().into_bytes());
            let e = refresh(&t, &saved).unwrap_err();
            assert_no_echo(&format!("refresh {b:?}"), &e);
            let e = get_json(
                &t,
                "https://idp.example.test/.well-known/openid-configuration",
            )
            .unwrap_err();
            assert_no_echo(&format!("discovery {b:?}"), &e);
        }
    }

    #[test]
    fn rfc7636_appendix_b_vector() {
        // RFC 7636 Appendix B.
        assert_eq!(
            s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(b64url(b"f"), "Zg");
        assert_eq!(b64url(b"fo"), "Zm8");
        assert_eq!(b64url(b"foo"), "Zm9v");
    }

    #[test]
    fn form_encoding_round_trips() {
        assert_eq!(pct("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
        assert_eq!(pct_decode("a%20b%26c+d").unwrap(), "a b&c d");
        assert_eq!(
            form(&[("grant_type", "refresh_token"), ("x", "1 2")]),
            "grant_type=refresh_token&x=1%202"
        );
    }

    #[test]
    fn the_401_names_the_metadata() {
        let r = Reply {
            status: 401,
            headers: vec![(
                "www-authenticate".into(),
                "Bearer resource_metadata=\"https://s.example.test/.well-known/oauth-protected-resource\"".into(),
            )],
            body: vec![],
        };
        assert_eq!(
            resource_metadata_url(&r).unwrap(),
            "https://s.example.test/.well-known/oauth-protected-resource"
        );
    }
}

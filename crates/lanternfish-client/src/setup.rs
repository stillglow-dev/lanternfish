//! `lfrg setup` (design `docs/design/lfrg-mcp.md` §2–§4; R124 §2.2).
//!
//! One line from the operator (`lfe1:host:port:sha256/<pin>:lfe_<token>`)
//! becomes a pinned server, a 0600 token file and `client.toml`. The pin
//! is checked before the token is sent anywhere; nothing is written until
//! every check has passed; the token never appears in any output.

use std::io::{BufRead, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

use clap::Parser;

use crate::auth::{self, Config, Source};
use crate::escape::Escaper;
use crate::pin::{self, Pin};
use crate::transport::Tls;
use crate::whoami::{self, Whoami};
use crate::{EXIT_ERROR, Sys, say};

/// A parsed member bundle. `Debug` never shows the token.
#[derive(Clone, PartialEq, Eq)]
pub struct Bundle {
    /// The host as in a URL (lowercase; IPv6 bracketed, canonical).
    pub host: String,
    /// The port.
    pub port: u16,
    /// SHA-256 of the server's leaf certificate.
    pub pin: [u8; 32],
    /// The bearer token (`lfe_…`).
    pub token: String,
}

impl std::fmt::Debug for Bundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bundle")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("pin", &pin::fingerprint(&self.pin))
            .field("token", &"<redacted>")
            .finish()
    }
}

impl Bundle {
    /// `https://host:port`.
    pub fn server(&self) -> String {
        format!("https://{}:{}", self.host, self.port)
    }
}

fn dns_host(h: &str) -> Option<String> {
    if h.is_empty() || h.len() > 253 {
        return None;
    }
    let labels: Vec<&str> = h.split('.').collect();
    for l in &labels {
        if l.is_empty()
            || l.len() > 63
            || l.starts_with('-')
            || l.ends_with('-')
            || !l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return None;
        }
    }
    // An all-digit last label is an IPv4 attempt, not a name.
    if labels.last()?.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(h.to_ascii_lowercase())
}

/// Why a line that does not start with `lfe1:` is refused (R124 A10):
/// specific, and never quoting the line.
fn not_a_bundle(s: &str) -> String {
    const WHOLE: &str = "paste the whole line your operator sent, exactly as printed";
    if s.starts_with("lfe_") {
        format!(
            "this is only the token (lfe_…), not the line: lfrg setup needs the whole line, which starts with lfrg setup 'lfe1: or lfe1:; {WHOLE}"
        )
    } else if s.starts_with("lfrg setup ") {
        format!("the line starts with lfrg setup but without its quotes ('…'); {WHOLE}")
    } else if s.contains("lfe1:") {
        format!("there is text before lfe1: or lfrg setup (a shell prompt?); {WHOLE}")
    } else {
        format!("the line does not start with lfe1: or lfrg setup '; {WHOLE}")
    }
}

/// Parse a bundle. A refusal names the field and never echoes the input.
pub fn parse_bundle(s: &str) -> Result<Bundle, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err(
            "nothing was pasted: paste the whole line your operator sent, then press Enter".into(),
        );
    }
    // The exact line `principal add` prints, pasted whole into
    // `lfrg setup -` (R124 slice 3 review M-1). No other wrapper.
    let s = match s.strip_prefix("lfrg setup '") {
        Some(inner) => inner
            .strip_suffix('\'')
            .ok_or("the line does not end with ' (copy the whole line your operator sent)")?,
        None => s,
    };
    let rest = s.strip_prefix("lfe1:").ok_or_else(|| not_a_bundle(s))?;
    let (host, rest) = if let Some(v6) = rest.strip_prefix('[') {
        let end = v6
            .find(']')
            .ok_or("the bundle's host: an IPv6 address needs its closing ]")?;
        let ip: Ipv6Addr = v6[..end]
            .parse()
            .map_err(|_| "the bundle's host is not a valid IPv6 address")?;
        let rest = v6[end + 1..]
            .strip_prefix(':')
            .ok_or("the bundle has no port after the host")?;
        (format!("[{ip}]"), rest)
    } else {
        let (h, rest) = rest
            .split_once(':')
            .ok_or("the bundle has no port after the host")?;
        let host = if h.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
            h.parse::<Ipv4Addr>()
                .map_err(|_| "the bundle's host is not a valid IPv4 address")?
                .to_string()
        } else {
            dns_host(h).ok_or("the bundle's host is not a valid DNS name or IP address")?
        };
        (host, rest)
    };
    let (p, rest) = rest
        .split_once(':')
        .ok_or("the bundle has no pin after the port")?;
    let port = (!p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()) && !p.starts_with('0'))
        .then(|| p.parse::<u16>().ok())
        .flatten()
        .ok_or("the bundle's port is not a number from 1 to 65535")?;
    let (fp, token) = rest
        .split_once(':')
        .ok_or("the bundle has no token after the pin")?;
    let pin = pin::parse_fingerprint(fp)
        .ok_or("the bundle's pin is not sha256/ followed by 64 hex digits")?;
    let body = token.strip_prefix("lfe_").unwrap_or("");
    if !token.starts_with("lfe_")
        || body.len() != 43
        || !body
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err(
            "the bundle's token is not lfe_ followed by 43 characters (was the line cut or wrapped?)"
                .into(),
        );
    }
    Ok(Bundle {
        host,
        port,
        pin,
        token: token.to_string(),
    })
}

/// A TOML basic string.
fn toml_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => o.push_str(&format!("\\u{:04X}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn render_config(c: &Config) -> String {
    let mut o =
        String::from("# Written by `lfrg setup` (docs/design/lfrg-mcp.md). One server per file.\n");
    let mut kv = |k: &str, v: &Option<String>| {
        if let Some(v) = v {
            o.push_str(&format!("{k} = {}\n", toml_str(v)));
        }
    };
    kv("server", &c.server);
    kv("token_file", &c.token_file);
    kv("pin", &c.pin);
    kv("ca_file", &c.ca_file);
    kv("client_id", &c.client_id);
    kv("scope", &c.scope);
    kv("issuer", &c.issuer);
    if let Some(b) = c.pin_chain {
        o.push_str(&format!("pin_chain = {b}\n"));
    }
    if let Some(b) = c.text_only {
        o.push_str(&format!("text_only = {b}\n"));
    }
    if let Some(cmd) = &c.token_command {
        let items: Vec<String> = cmd.iter().map(|a| toml_str(a)).collect();
        o.push_str(&format!("token_command = [{}]\n", items.join(", ")));
    }
    o
}

/// The config directory, created 0700; an existing one must be the
/// user's and closed to others' writes.
fn config_dir_checked(sys: &dyn Sys) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = auth::config_dir(sys).ok_or("no config directory (set HOME or XDG_CONFIG_HOME)")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let md = std::fs::metadata(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    auth::not_writable_by_others(&dir, &md)?;
    sweep_temp_files(&dir);
    Ok(dir)
}

/// Remove `.token.<pid>` and `.client.toml.<pid>` files a killed setup
/// left behind (review L5). Only those exact names, regular files.
fn sweep_temp_files(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let n = name.to_string_lossy();
        let stale = [".token.", ".client.toml."].iter().any(|p| {
            n.strip_prefix(p)
                .is_some_and(|r| !r.is_empty() && r.bytes().all(|c| c.is_ascii_digit()))
        });
        if stale && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The token file's body: the token, then the server and pin it belongs
/// to (review M1).
fn token_body(token: &str, server: &str, p: &Pin) -> String {
    format!(
        "{token}\n{}\n",
        auth::binding_line(server, &p.fingerprint())
    )
}

/// Write `body` to `dir/name`, mode 0600, through a temporary file made
/// with O_EXCL and a rename.
fn write_private(dir: &Path, name: &str, body: &[u8]) -> Result<PathBuf, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let p = dir.join(name);
    let tmp = dir.join(format!(".{name}.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    if let Err(e) = f.write_all(body).and_then(|_| f.sync_all()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", tmp.display()));
    }
    std::fs::rename(&tmp, &p).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", p.display())
    })?;
    Ok(p)
}

/// `lfrg setup -` (R124 A10): a prompt on stderr when standard input is
/// a terminal; leading blank lines are skipped and the first line with
/// text is the bundle. At most 8 KiB is read.
fn read_bundle_line(sys: &mut dyn Sys) -> Result<String, String> {
    if sys.input_is_tty() {
        let _ = writeln!(
            sys.err(),
            "Paste the line your operator sent (it starts with lfrg setup 'lfe1: or lfe1:), then press Enter:"
        );
        let _ = sys.err().flush();
    }
    let mut input = sys.input().take(8 << 10);
    loop {
        let mut line = String::new();
        let n = input
            .read_line(&mut line)
            .map_err(|e| format!("standard input: {e}"))?;
        if n == 0 || !line.trim().is_empty() {
            return Ok(line);
        }
    }
}

/// The checks and the connection, shared by setup and `--repin`: probe
/// without a token, classify, then `whoami` through the pinned transport.
fn connect(
    sys: &mut dyn Sys,
    server: &str,
    fp: &[u8; 32],
    ca: Option<&[u8]>,
    token: &str,
) -> Result<(Pin, Whoami), String> {
    let (host, port) = pin::https_origin(server).ok_or("a pinned server must be https://")?;
    let presented = pin::probe(&host, port)
        .map_err(|e| format!("{}; nothing was saved", whoami::unreachable(server, &e)))?;
    let probe_pin = Pin {
        host: host.clone(),
        port,
        sha256: *fp,
        chain: false,
    };
    let chain = pin::classify(&presented, probe_pin.bare_host(), fp, ca).map_err(|e| {
        // P6: what to do next. A different certificate is the operator's
        // renewal or someone else answering at this address.
        let next = if pin::sha256(&presented.leaf) != *fp {
            "if your operator renewed the server's certificate, ask them for a new line \
             (or for the new pin, then run lfrg setup --repin sha256/…); otherwise do not \
             continue: something else may be answering at this address"
        } else {
            "ask your operator to check the server's certificate"
        };
        format!("{e}; nothing was saved. Next: {next}")
    })?;
    let p = Pin { chain, ..probe_pin };
    let t = sys
        .transport(&Tls {
            ca_pem: ca.map(<[u8]>::to_vec),
            pin: Some(p.clone()),
        })
        .map_err(|e| e.to_string())?;
    let w = whoami::fetch(t.as_ref(), server, token, &Source::Static)
        .map_err(|e| format!("{e}; nothing was saved"))?;
    Ok((p, w))
}

fn report(sys: &mut dyn Sys, server: &str, p: &Pin, w: &Whoami, saved: &str) {
    let esc = Escaper::for_stderr(sys.out_is_tty());
    let mut lines = vec![format!("lfrg: server {server}")];
    lines.push(if p.chain {
        format!(
            "lfrg: certificate pinned: {} (its chain is verified too)",
            p.fingerprint()
        )
    } else {
        format!(
            "lfrg: certificate pinned: {} (self-signed; lfrg trusts exactly this certificate, for this server only)",
            p.fingerprint()
        )
    });
    if w.unchecked {
        lines.push("lfrg: this server has no /v1/whoami, so the token was not checked yet".into());
    } else {
        let mut l = format!(
            "lfrg: signed in as {}",
            esc.text(w.principal.as_deref().unwrap_or("(unnamed)"))
        );
        if let Some(k) = &w.kind {
            l.push_str(&format!(" ({})", esc.text(k)));
        }
        if w.expires() {
            // A pinned config takes its token only from a file: no
            // sign-in renews it.
            let e = w.expiry_for(&Source::Static, std::time::SystemTime::now());
            l.push_str(&format!(", expires {}", esc.text(&e)));
        } else {
            l.push_str(", no expiry");
        }
        lines.push(l);
    }
    lines.push(format!("lfrg: {saved}"));
    lines.push(String::new());
    lines.push("Connect your agent (no token goes into its config):".into());
    lines.push("  claude mcp add lanternfish -- lfrg mcp".into());
    lines.push(String::new());
    if p.chain {
        lines.push(format!(
            "In a browser, open {server}/ ; its certificate comes from a CA, so there should be no warning."
        ));
    } else {
        lines.push(format!(
            "In a browser, open {server}/ . The certificate warning should show this SHA-256 fingerprint; continue only if it matches:"
        ));
        lines.push(format!("  {}", pin::colon_hex(&p.sha256)));
        lines.push("Never set NODE_TLS_REJECT_UNAUTHORIZED=0, and never point NODE_EXTRA_CA_CERTS or SSL_CERT_FILE at this certificate.".into());
    }
    lines.push(
        "To sign in there, paste the same line your operator sent (or only its lfe_… token); the page uses only the token."
            .into(),
    );
    let out = sys.out();
    for l in lines {
        let _ = writeln!(out, "{l}");
    }
}

/// R2-L1: an environment variable ranks above the token setup saved; with
/// a pinned server lfrg refuses it, so say so now.
fn warn_token_variables(sys: &mut dyn Sys) {
    for (var, what) in [
        (
            "LANTERNFISH_TOKEN",
            "lfrg refuses it for this pinned server",
        ),
        (
            "LANTERNFISH_TOKEN_FILE",
            "lfrg uses it for this server only if it is the token lfrg setup saved",
        ),
    ] {
        if sys.var(var).is_some_and(|v| !v.trim().is_empty()) {
            say(
                sys,
                &format!(
                    "warning: {var} is set in your environment and ranks above the token just saved; {what}; unset it (and remove it from your shell profile)."
                ),
            );
        }
    }
}

fn absolute(p: &str) -> Result<String, String> {
    std::fs::canonicalize(p)
        .map(|p| p.display().to_string())
        .map_err(|e| format!("{p}: {e}"))
}

fn fresh(sys: &mut dyn Sys, cli: &crate::cli::SetupCli, cfg: &Config) -> Result<(), String> {
    let text = match cli.bundle.as_deref() {
        Some("-") => read_bundle_line(sys)?,
        Some(b) => b.to_string(),
        None => return Err("usage: lfrg setup 'lfe1:…' (or `lfrg setup -` to read it from standard input, or `lfrg setup --repin sha256/…`)".into()),
    };
    let b = parse_bundle(&text)?;
    let server = b.server();
    if let Some(old) = cfg.server.as_deref().map(|s| s.trim_end_matches('/')) {
        if old != server && !cli.replace {
            return Err(format!(
                "client.toml already names the server {old}; pass --replace to point lfrg (and lfrg mcp) at {server} instead"
            ));
        }
    }
    let ca_file = cli.ca_file.as_deref().map(absolute).transpose()?;
    let ca = crate::read_ca(ca_file.as_deref())?;
    let (p, w) = connect(sys, &server, &b.pin, ca.as_deref(), &b.token)?;
    let dir = config_dir_checked(sys)?;
    // The token is written first; it names its server and pin, so if the
    // config write below fails, the old client.toml cannot use it (M1).
    let token_path = write_private(&dir, "token", token_body(&b.token, &server, &p).as_bytes())?;
    let new = Config {
        server: Some(server.clone()),
        token_file: Some(token_path.display().to_string()),
        pin: Some(p.fingerprint()),
        pin_chain: Some(p.chain),
        ca_file,
        // The user's choice for their agent, not a setting of the server.
        text_only: cfg.text_only,
        ..Config::default()
    };
    let cfg_path = write_private(&dir, "client.toml", render_config(&new).as_bytes())?;
    warn_token_variables(sys);
    report(
        sys,
        &server,
        &p,
        &w,
        &format!(
            "saved {} and the token in {} (mode 0600)",
            cfg_path.display(),
            token_path.display()
        ),
    );
    Ok(())
}

fn repin(
    sys: &mut dyn Sys,
    cli: &crate::cli::SetupCli,
    cfg: &Config,
    fp: &str,
) -> Result<(), String> {
    let fp = pin::parse_fingerprint(fp.trim())
        .ok_or("--repin takes sha256/ followed by 64 hex digits")?;
    let server = cfg
        .server
        .as_deref()
        .map(|s| s.trim_end_matches('/').to_string())
        .ok_or("--repin needs a client.toml naming the server; run `lfrg setup 'lfe1:…'` first")?;
    let ca_file = match cli.ca_file.as_deref() {
        Some(f) => Some(absolute(f)?),
        None => cfg.ca_file.clone(),
    };
    let ca = crate::read_ca(ca_file.as_deref())?;
    let (token, _) = auth::token(sys, cfg, None, &server)?;
    let (p, w) = connect(sys, &server, &fp, ca.as_deref(), &token)?;
    let dir = config_dir_checked(sys)?;
    // The setup token file names the pin: rebind it to the new one.
    if let Some(tf) = cfg.token_file.as_deref().map(Path::new) {
        // Only a token already bound to this server and the old pin (or
        // the user's own, unbound) is rebound: a file holding another
        // server's token is refused, not re-pointed here (review M1).
        let own = auth::setup_token(tf, &server, cfg)?;
        let (Some(tdir), Some(name)) = (tf.parent(), tf.file_name().and_then(|n| n.to_str()))
        else {
            return Err(format!("{}: not a file path", tf.display()));
        };
        write_private(tdir, name, token_body(&own, &server, &p).as_bytes())?;
    }
    let new = Config {
        pin: Some(p.fingerprint()),
        pin_chain: Some(p.chain),
        ca_file,
        ..cfg.clone()
    };
    let cfg_path = write_private(&dir, "client.toml", render_config(&new).as_bytes())?;
    report(
        sys,
        &server,
        &p,
        &w,
        &format!("saved the new pin in {} (mode 0600)", cfg_path.display()),
    );
    Ok(())
}

/// `lfrg setup …`.
pub fn run(argv: Vec<String>, sys: &mut dyn Sys, esc: &Escaper) -> i32 {
    let mut a = argv;
    a.remove(1);
    a[0] = "lfrg setup".into();
    let cli = match crate::cli::SetupCli::try_parse_from(&a) {
        Ok(c) => c,
        Err(e) if !e.use_stderr() => {
            let _ = write!(sys.out(), "{}", e.render());
            return 0;
        }
        Err(_) => {
            // clap's message would quote the arguments, and one of them
            // may be the bundle: say only the usage.
            say(
                sys,
                "usage: lfrg setup 'lfe1:…' | lfrg setup - | lfrg setup --repin sha256/… [--ca-file PATH] [--replace]",
            );
            return EXIT_ERROR;
        }
    };
    let res = auth::load_config(sys).and_then(|cfg| match cli.repin.clone() {
        Some(fp) => repin(sys, &cli, &cfg, &fp),
        None => fresh(sys, &cli, &cfg),
    });
    match res {
        Ok(()) => 0,
        Err(e) => {
            say(sys, &esc.text(&e));
            EXIT_ERROR
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOK: &str = "lfe_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    fn pin_hex() -> String {
        "ab".repeat(32)
    }

    #[test]
    fn bundle_parses_hosts_ports_pins() {
        let b = parse_bundle(&format!(
            "  lfe1:Search.Corp.example:8443:sha256/{}:{TOK}\n",
            "AB".repeat(32)
        ))
        .unwrap();
        assert_eq!(b.host, "search.corp.example");
        assert_eq!(b.port, 8443);
        assert_eq!(b.pin, [0xab; 32]);
        assert_eq!(b.token, TOK);
        assert_eq!(b.server(), "https://search.corp.example:8443");
        let b = parse_bundle(&format!("lfe1:10.0.0.5:443:sha256/{}:{TOK}", pin_hex())).unwrap();
        assert_eq!(b.server(), "https://10.0.0.5:443");
        let b = parse_bundle(&format!("lfe1:[0:0::1]:9:sha256/{}:{TOK}", pin_hex())).unwrap();
        assert_eq!(b.server(), "https://[::1]:9");
        assert!(!format!("{b:?}").contains(TOK));
    }

    /// R124 slice 3 review M-1: `principal add` prints
    /// `lfrg setup 'lfe1:…'`, and the member pastes that whole line into
    /// `lfrg setup -`. Exactly that wrapper is accepted; anything else
    /// around the bundle is still refused.
    #[test]
    fn bundle_accepts_the_printed_setup_line() {
        let p = pin_hex();
        let bare = format!("lfe1:search.corp.example:8443:sha256/{p}:{TOK}");
        let b = parse_bundle(&format!("lfrg setup '{bare}'\n")).unwrap();
        assert_eq!(b, parse_bundle(&bare).unwrap());
        let b = parse_bundle(&format!("  lfrg setup '{bare}'  \r\n")).unwrap();
        assert_eq!(b.token, TOK);
        for bad in [
            format!("lfrg setup {bare}"),
            format!("lfrg setup '{bare}"),
            format!("lfrg setup {bare}'"),
            format!("lfrg setup \"{bare}\""),
            format!("lfrg  setup '{bare}'"),
            format!("x lfrg setup '{bare}'"),
            format!("lfrg setup '{bare}' x"),
            format!("lfrg setup '{bare}''"),
            format!("lfrg setup ''{bare}'"),
            format!("lfrg setup - '{bare}'"),
            format!("'{bare}'"),
        ] {
            let e = parse_bundle(&bad).expect_err(&bad);
            assert!(!e.contains("AAAAAAAAAA"), "{e}");
            assert!(!e.contains(&p[..16]), "{e}");
        }
    }

    #[test]
    fn bundle_refusals_name_the_field_and_never_echo() {
        let p = pin_hex();
        let cases = [
            (format!("lfe2:h.example:1:sha256/{p}:{TOK}"), "lfe1"),
            (format!("lfe1:h_x.example:1:sha256/{p}:{TOK}"), "host"),
            (format!("lfe1:-h.example:1:sha256/{p}:{TOK}"), "host"),
            (format!("lfe1:h.example.:1:sha256/{p}:{TOK}"), "host"),
            (format!("lfe1:1.2.3.999:1:sha256/{p}:{TOK}"), "host"),
            (format!("lfe1:u@h:1:sha256/{p}:{TOK}"), "host"),
            (format!("lfe1:[::1:1:sha256/{p}:{TOK}"), "IPv6"),
            (format!("lfe1:[zz]:1:sha256/{p}:{TOK}"), "IPv6"),
            (format!("lfe1::1:sha256/{p}:{TOK}"), "host"),
            (format!("lfe1:h:0:sha256/{p}:{TOK}"), "port"),
            (format!("lfe1:h:08443:sha256/{p}:{TOK}"), "port"),
            (format!("lfe1:h:65536:sha256/{p}:{TOK}"), "port"),
            (format!("lfe1:h:+1:sha256/{p}:{TOK}"), "port"),
            (format!("lfe1:h:1:sha1/{p}:{TOK}"), "pin"),
            (format!("lfe1:h:1:sha256/{}:{TOK}", &p[..62]), "pin"),
            (format!("lfe1:h:1:sha256/{p}:{}", &TOK[..46]), "token"),
            (format!("lfe1:h:1:sha256/{p}:{TOK}x"), "token"),
            (format!("lfe1:h:1:sha256/{p}:{TOK}:x"), "token"),
            (format!("lfe1:h:1:sha256/{p}:lfx_{}", &TOK[4..]), "token"),
            (
                format!("lfe1:h:1:sha256/{p}:{}", TOK.replace('A', "+")),
                "token",
            ),
            (format!("lfe1:h:1:sha256/{p}"), "token"),
        ];
        for (input, field) in cases {
            let e = parse_bundle(&input).expect_err(&input);
            assert!(e.contains(field), "{input}: {e}");
            assert!(!e.contains("AAAAAAAAAA"), "{e}");
            assert!(!e.contains(&p[..16]), "{e}");
        }
    }

    #[test]
    fn config_renders_as_toml_that_reads_back() {
        let c = Config {
            server: Some("https://h:1".into()),
            token_file: Some("/tmp/a \"b\"\\c\n".into()),
            pin: Some(format!("sha256/{}", pin_hex())),
            pin_chain: Some(false),
            token_command: Some(vec!["x".into(), "y z".into()]),
            ..Config::default()
        };
        let back: Config = toml::from_str(&render_config(&c)).unwrap();
        assert_eq!(back.token_file, c.token_file);
        assert_eq!(back.pin, c.pin);
        assert_eq!(back.pin_chain, Some(false));
        assert_eq!(back.token_command, c.token_command);
    }
}

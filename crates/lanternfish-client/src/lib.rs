//! `lfrg`, an rg-compatible client for a lanternfish server
//! (design `docs/design/rg-client.md`; decision D95 when it lands).
//!
//! It maps rg's flags onto `POST /v1/tools/search_code`, follows the
//! server's cursors to the end, prints rg's output shapes with every
//! server string escaped for the terminal, and turns the envelope's
//! completeness into an exit code: 0 match, 1 no match, 2 error, 3
//! incomplete. It adds no knowledge of its own (no listing, no cache), so
//! a hidden repository or ref answers exactly as an absent one.

pub mod auth;
pub mod cli;
pub mod escape;
pub mod filter;
pub mod jsonw;
pub mod mcp;
pub mod open;
mod output;
pub mod pin;
mod search;
pub mod setup;
pub mod transport;
pub mod whoami;

pub use search::{ABSENCE_SHORTFALL, INFORMATIONAL, KEPT_LAST, MAX_REPO_LEN, repo_id_ok};

use std::io::Write;
use std::time::Duration;

use clap::Parser;

/// What the client needs from its environment (real or in-memory).
pub trait Sys {
    /// An environment variable.
    fn var(&self, k: &str) -> Option<String>;
    /// Standard output.
    fn out(&mut self) -> &mut dyn Write;
    /// Standard error.
    fn err(&mut self) -> &mut dyn Write;
    /// Is stdout a terminal?
    fn out_is_tty(&self) -> bool;
    /// Is stderr a terminal?
    fn err_is_tty(&self) -> bool;
    /// A transport verifying servers as `tls` says.
    fn transport(
        &self,
        tls: &transport::Tls,
    ) -> Result<Box<dyn transport::Transport>, transport::TransportError>;
    /// Standard input (`lfrg mcp`, `lfrg setup -`).
    fn input(&mut self) -> &mut dyn std::io::BufRead;
    /// Is standard input a terminal? (`lfrg setup -` prompts there.)
    fn input_is_tty(&self) -> bool;
    /// Wait.
    fn sleep(&mut self, d: Duration);
    /// Open `url` in a browser; false if that failed.
    fn open_browser(&mut self, url: &str) -> bool;
}

/// Exit: a match, and the answer is complete.
pub const EXIT_MATCH: i32 = 0;
/// Exit: no match, and the answer is complete.
pub const EXIT_NO_MATCH: i32 = 1;
/// Exit: an error.
pub const EXIT_ERROR: i32 = 2;
/// Exit: the answer is incomplete.
pub const EXIT_INCOMPLETE: i32 = 3;

/// Write `lfrg: MSG` (already escaped) to stderr.
pub(crate) fn say(sys: &mut dyn Sys, msg: &str) {
    let _ = writeln!(sys.err(), "lfrg: {msg}");
}

pub(crate) fn read_ca(path: Option<&str>) -> Result<Option<Vec<u8>>, String> {
    match path {
        Some(p) => std::fs::read(p).map(Some).map_err(|e| format!("{p}: {e}")),
        None => Ok(None),
    }
}

/// The TLS policy of a config: its CA file (already read) and its pin.
pub(crate) fn tls_for(cfg: &auth::Config, ca: Option<Vec<u8>>) -> Result<transport::Tls, String> {
    Ok(transport::Tls {
        ca_pem: ca,
        pin: cfg.pin()?,
    })
}

/// The server URL: the flag, else the config, else `LANTERNFISH_SERVER`.
pub(crate) fn server_url(
    sys: &dyn Sys,
    flag: Option<&str>,
    cfg: &auth::Config,
) -> Result<String, String> {
    let s = flag
        .map(str::to_string)
        .or_else(|| cfg.server.clone())
        .or_else(|| sys.var("LANTERNFISH_SERVER").filter(|s| !s.is_empty()))
        .ok_or("no server: pass --server URL, set server in client.toml, or LANTERNFISH_SERVER")?;
    let s = s.trim_end_matches('/').to_string();
    if !transport::url_allowed(&s) {
        return Err(format!(
            "refusing server {s}: only https (or http to a loopback address such as 127.0.0.1 or [::1]; use 127.0.0.1, not localhost) carries a token"
        ));
    }
    Ok(s)
}

/// Run `lfrg` with `argv` (the program name first); returns the exit code.
pub fn run(argv: Vec<String>, sys: &mut dyn Sys) -> i32 {
    let esc_err = escape::Escaper::for_stderr(sys.err_is_tty());
    match argv.get(1).map(String::as_str) {
        Some("login") => return run_login(argv, sys, &esc_err),
        Some("setup") => return setup::run(argv, sys, &esc_err),
        Some("mcp") => return mcp::run(argv, sys, &esc_err),
        Some("whoami") => return whoami::run(argv, sys, &esc_err),
        Some("open") => return open::run(argv, sys, &esc_err),
        _ => {}
    }
    let cli = match cli::Cli::try_parse_from(&argv) {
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
    if cli.type_list {
        for (name, globs) in filter::TYPES {
            let _ = writeln!(sys.out(), "{name}: {}", globs.join(", "));
        }
        return 0;
    }
    if let Some(why) = cli.refused() {
        say(sys, &format!("refused: {why}"));
        return EXIT_ERROR;
    }
    let cfg = match auth::load_config(sys) {
        Ok(c) => c,
        Err(e) => {
            say(sys, &esc_err.text(&e));
            return EXIT_ERROR;
        }
    };
    let plan = match search::Plan::new(&cli, sys.out_is_tty()) {
        Ok(p) => p,
        Err(e) => {
            say(sys, &esc_err.text(&e));
            return EXIT_ERROR;
        }
    };
    let server = match server_url(sys, cli.server.as_deref(), &cfg) {
        Ok(s) => s,
        Err(e) => {
            say(sys, &esc_err.text(&e));
            return EXIT_ERROR;
        }
    };
    let ca = match read_ca(cli.ca_file.as_deref().or(cfg.ca_file.as_deref())) {
        Ok(c) => c,
        Err(e) => {
            say(sys, &esc_err.text(&e));
            return EXIT_ERROR;
        }
    };
    let (token, source) = match auth::token(sys, &cfg, cli.token_file.as_deref(), &server) {
        Ok(t) => t,
        Err(e) => {
            say(sys, &esc_err.text(&e));
            return EXIT_ERROR;
        }
    };
    let tls = match tls_for(&cfg, ca) {
        Ok(t) => t,
        Err(e) => {
            say(sys, &esc_err.text(&e));
            return EXIT_ERROR;
        }
    };
    let t = match sys.transport(&tls) {
        Ok(t) => t,
        Err(e) => {
            say(sys, &esc_err.text(&e.to_string()));
            return EXIT_ERROR;
        }
    };
    search::execute(sys, t.as_ref(), &server, token, source, &plan)
}

fn run_login(argv: Vec<String>, sys: &mut dyn Sys, esc: &escape::Escaper) -> i32 {
    let mut a = argv.clone();
    a.remove(1);
    a[0] = "lfrg login".into();
    let cli = match cli::LoginCli::try_parse_from(&a) {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { EXIT_ERROR } else { 0 };
            let _ = write!(sys.err(), "{}", e.render());
            return code;
        }
    };
    let res = (|| -> Result<std::path::PathBuf, String> {
        let cfg = auth::load_config(sys)?;
        let server = server_url(sys, cli.server.as_deref(), &cfg)?;
        if cfg.pin.is_some() {
            // Both writers of a pin save the token with it: `lfrg setup`
            // (a team server's enrolled token) and a quick start's `up`.
            return Err("client.toml pins the server's certificate, so there is nothing to sign in to: the token is already saved (by `lfrg setup`, or by a lanternfish quick start's `up`); try `lfrg whoami`. If it fails: on a team server, run `lfrg setup` again with the line your operator sent; on a quick start, `lanternfish-quickstart start` rewrites lfrg's files".into());
        }
        let ca = read_ca(cli.ca_file.as_deref().or(cfg.ca_file.as_deref()))?;
        let t = sys
            .transport(&transport::Tls::ca(ca.as_deref()))
            .map_err(|e| e.to_string())?;
        let issuer = cli.issuer.clone().or_else(|| cfg.issuer.clone());
        let Some(client_id) = cli.client_id.clone().or_else(|| cfg.client_id.clone()) else {
            // Without a client id the usual cause, on the quick start, is
            // that there is no identity provider at all: say that first.
            if issuer.is_none() && auth::is_static_server(t.as_ref(), &server) {
                return Err(auth::STATIC_SERVER.to_string());
            }
            return Err("no client id: pass --client-id, or set client_id in client.toml (your operator has it)".into());
        };
        let o = auth::LoginOpts {
            server,
            issuer,
            client_id,
            scope: cli
                .scope
                .clone()
                .or_else(|| cfg.scope.clone())
                .unwrap_or_else(|| "openid".into()),
            device: if cli.device {
                Some(true)
            } else if cli.browser {
                Some(false)
            } else {
                None
            },
        };
        auth::login(sys, t.as_ref(), &o, esc)
    })();
    match res {
        Ok(p) => {
            say(
                sys,
                &format!(
                    "signed in; token saved in {}",
                    esc.text(&p.display().to_string())
                ),
            );
            0
        }
        Err(e) => {
            say(sys, &esc.text(&e));
            EXIT_ERROR
        }
    }
}

/// The real system: process environment, stdio, `ureq`.
#[derive(Debug)]
pub struct RealSys {
    out: std::io::BufWriter<std::io::Stdout>,
    err: std::io::Stderr,
    input: std::io::StdinLock<'static>,
    tty: bool,
    err_tty: bool,
    in_tty: bool,
}

impl RealSys {
    /// Stdout and stderr of this process.
    pub fn new() -> Self {
        use std::io::IsTerminal;
        RealSys {
            tty: std::io::stdout().is_terminal(),
            err_tty: std::io::stderr().is_terminal(),
            in_tty: std::io::stdin().is_terminal(),
            out: std::io::BufWriter::new(std::io::stdout()),
            err: std::io::stderr(),
            input: std::io::stdin().lock(),
        }
    }
}

impl Default for RealSys {
    fn default() -> Self {
        Self::new()
    }
}

impl Sys for RealSys {
    fn var(&self, k: &str) -> Option<String> {
        std::env::var(k).ok()
    }
    fn out(&mut self) -> &mut dyn Write {
        &mut self.out
    }
    fn err(&mut self) -> &mut dyn Write {
        let _ = self.out.flush();
        &mut self.err
    }
    fn out_is_tty(&self) -> bool {
        self.tty
    }
    fn err_is_tty(&self) -> bool {
        self.err_tty
    }
    fn transport(
        &self,
        tls: &transport::Tls,
    ) -> Result<Box<dyn transport::Transport>, transport::TransportError> {
        Ok(Box::new(transport::HttpTransport::with_tls(tls)?))
    }
    fn input(&mut self) -> &mut dyn std::io::BufRead {
        &mut self.input
    }
    fn input_is_tty(&self) -> bool {
        self.in_tty
    }
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
    fn open_browser(&mut self, url: &str) -> bool {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        std::process::Command::new(opener)
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

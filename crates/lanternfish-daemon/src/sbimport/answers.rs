//! The answers file (design `sb-import.md` §9): operator-written facts the
//! input cannot carry (GitHub organisation ids, a Gerrit account name, the
//! credential kind) and the per-connection consent to a wider listing
//! (OD6). TOML, one table per source type and connection name, fixed keys.
//!
//! The file is read by hand from a `toml::Table`: no serde derive and no
//! `toml` error text reaches a message (toml's `Display` quotes the source
//! line, which could be a secret pasted by mistake). Every message is
//! fixed text, a line number, or a name that passed its validator.
//!
//! [`template`] writes `answers.template.toml` from the `Plan`'s missing
//! answers: table headers live, every key commented out, every comment
//! fixed text. Filled in and uncommented, it is an answers file.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use lanternfish_scm::hosts::github::wire::valid_org_login;
use toml::{Table, Value};

use super::emit::esc;
use super::walk::{safe_key, valid_conn_name};
use super::{Answers, ErrorKind, ImportError, Plan, SOURCE_TYPES, answer_ok, app_id_ok};

/// Answers file size **[T]** (§3.1).
pub const MAX_ANSWERS: usize = 256 << 10;

/// Keys a table of each source type may hold.
fn allowed(source_type: &str) -> &'static [&'static str] {
    match source_type {
        "github" => &[
            "accept_wider_listing",
            "orgs",
            "user_owners",
            "cred_kind",
            "app_id",
        ],
        "gerrit" => &["accept_wider_listing", "username"],
        "gitea" => &["accept_wider_listing", "kind"],
        _ => &["accept_wider_listing"],
    }
}

/// A key named like a secret (case-insensitive substring).
fn secret_named(k: &str) -> bool {
    let k = k.to_ascii_lowercase().replace('-', "_");
    [
        "token",
        "secret",
        "password",
        "passwd",
        "private_key",
        "privatekey",
        "api_key",
        "apikey",
        "credential",
    ]
    .iter()
    .any(|s| k.contains(s))
}

fn fail(msg: String) -> ImportError {
    ImportError::new(ErrorKind::Answers, format!("answers file: {msg}"))
}

/// Refuse a secret-named key before anything else: a top-level key, or an
/// answer key inside a `[<type>.<connection>]` table. Connection names
/// and organisation logins are names, not answer keys, and are not
/// checked here (a connection may be called `gh-token`).
fn no_secret_keys(t: &Table, secrets_dir: &Path) -> Result<(), ImportError> {
    let refuse = || {
        fail(format!(
            "a key named like a secret (token, secret, password, private key) is refused: the \
             answers file holds no secrets; put them in {}",
            secrets_dir.display()
        ))
    };
    for (k, v) in t {
        if secret_named(k) {
            return Err(refuse());
        }
        let Value::Table(conns) = v else { continue };
        for body in conns.values() {
            let Value::Table(body) = body else { continue };
            if body.keys().any(|k| secret_named(k)) {
                return Err(refuse());
            }
        }
    }
    Ok(())
}

/// The 1-based line of a byte offset.
fn line_of(text: &str, at: usize) -> usize {
    text.as_bytes()[..at.min(text.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

/// Parse an answers file. `secrets_dir` is only named in a message.
pub fn parse(bytes: &[u8], secrets_dir: &Path) -> Result<Answers, ImportError> {
    if bytes.len() > MAX_ANSWERS {
        return Err(fail(format!("larger than {} bytes; refused", MAX_ANSWERS)));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| fail("not UTF-8".into()))?;
    // A leading UTF-8 byte-order mark (an editor's encoding marker) is
    // accepted and dropped; nowhere else is U+FEFF accepted.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let table: Table = text.parse().map_err(|e: toml::de::Error| {
        let line = e.span().map_or(1, |s| line_of(text, s.start));
        fail(format!("line {line}: not valid TOML"))
    })?;
    no_secret_keys(&table, secrets_dir)?;
    let mut out = Answers::default();
    for (ti, (stype, conns)) in table.iter().enumerate() {
        let Some(stype) = SOURCE_TYPES.iter().find(|s| **s == stype.as_str()).copied() else {
            let shown = if safe_key(stype) {
                stype.clone()
            } else {
                format!("<key #{}>", ti + 1)
            };
            return Err(fail(format!(
                "top-level key {shown} is not a connection type (github, gitlab, gitea, gerrit, \
                 bitbucket, azuredevops, git)"
            )));
        };
        let Value::Table(conns) = conns else {
            return Err(fail(format!(
                "{stype} must be a table of connections ([{stype}.<connection name>])"
            )));
        };
        for (ci, (name, body)) in conns.iter().enumerate() {
            if !valid_conn_name(name) {
                return Err(fail(format!(
                    "connection #{} under [{stype}] is not named with 1-128 characters of A-Z, \
                     a-z, 0-9, _ and -",
                    ci + 1
                )));
            }
            let at = format!("[{stype}.{name}]");
            let Value::Table(body) = body else {
                return Err(fail(format!("{at} must be a table")));
            };
            let keys = allowed(stype);
            for k in body.keys() {
                if !keys.contains(&k.as_str()) {
                    let shown = if safe_key(k) {
                        k.clone()
                    } else {
                        "a key".to_string()
                    };
                    return Err(fail(format!(
                        "{at}: {shown} is not an answer for this connection type (allowed: {})",
                        keys.join(", ")
                    )));
                }
            }
            let c = out.conn(stype, name);
            for (k, v) in body {
                match (k.as_str(), v) {
                    ("accept_wider_listing", Value::Boolean(b)) => c.accept_wider_listing = *b,
                    ("orgs", Value::Table(t)) => {
                        let mut ids = BTreeSet::new();
                        for (login, id) in t {
                            if !valid_org_login(login) {
                                return Err(fail(format!(
                                    "{at}: an organisation login in orgs is not a valid GitHub \
                                     login"
                                )));
                            }
                            let Value::Integer(id) = id else {
                                return Err(fail(format!(
                                    "{at}: orgs.{login} must be the organisation's numeric id"
                                )));
                            };
                            if *id <= 0 || !ids.insert(*id) {
                                return Err(fail(format!(
                                    "{at}: orgs.{login} must be a positive id, unique in the \
                                     connection"
                                )));
                            }
                            if c.orgs.keys().any(|x| x.eq_ignore_ascii_case(login)) {
                                return Err(fail(format!(
                                    "{at}: orgs names {login} twice (logins are compared without \
                                     letter case)"
                                )));
                            }
                            c.orgs.insert(login.clone(), *id);
                        }
                    }
                    ("user_owners", Value::Array(a)) => {
                        for u in a {
                            match u {
                                Value::String(s) if valid_org_login(s) => {
                                    c.user_owners.push(s.clone())
                                }
                                _ => {
                                    return Err(fail(format!(
                                        "{at}: user_owners must be a list of GitHub logins"
                                    )));
                                }
                            }
                        }
                    }
                    ("cred_kind", Value::String(s))
                        if matches!(s.as_str(), "pat" | "fine_grained_pat" | "github_app") =>
                    {
                        c.cred_kind = Some(s.clone())
                    }
                    ("cred_kind", _) => {
                        return Err(fail(format!(
                            "{at}: cred_kind must be \"pat\", \"fine_grained_pat\" or \
                             \"github_app\""
                        )));
                    }
                    ("kind", Value::String(s)) if matches!(s.as_str(), "gitea" | "forgejo") => {
                        c.kind = Some(s.clone())
                    }
                    ("kind", _) => {
                        return Err(fail(format!("{at}: kind must be \"gitea\" or \"forgejo\"")));
                    }
                    ("app_id", Value::String(s)) if app_id_ok(s) => c.app_id = Some(s.clone()),
                    ("username", Value::String(s)) if answer_ok(s) => {
                        c.username = Some(s.clone());
                    }
                    ("app_id", _) => {
                        return Err(fail(format!(
                            "{at}: app_id must be a string of 1-256 ASCII letters, digits, _ - . or :"
                        )));
                    }
                    ("username", _) => {
                        return Err(fail(format!(
                            "{at}: username must be a string of 1-256 printable ASCII characters \
                             without spaces (no control, format, bidirectional or invisible \
                             character)"
                        )));
                    }
                    _ => {
                        return Err(fail(format!("{at}: {k} has the wrong type")));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Where each missing answer goes, as a commented line (fixed text).
fn template_line(key: &str) -> String {
    match key.split_once('.') {
        // `orgs.<login>`: the login passed `valid_org_login`; checked again
        // as an output string (§10.4) before it is written.
        Some(("orgs", login)) if super::out::check_str(super::out::Field::Login, login).is_ok() => {
            format!("# orgs.{} = 0", esc(login))
        }
        _ => match key {
            "accept_wider_listing" => "# accept_wider_listing = true".into(),
            "username" => "# username = \"\"".into(),
            "app_id" => "# app_id = \"\"".into(),
            "cred_kind" => "# cred_kind = \"pat\"".into(),
            "kind" => "# kind = \"gitea\"".into(),
            _ => "# (an answer this build cannot describe; please report this)".into(),
        },
    }
}

/// `answers.template.toml`, when an answer is missing.
pub fn template(plan: &Plan) -> Option<String> {
    if plan.needs.is_empty() {
        return None;
    }
    let mut s = String::new();
    s.push_str(
        "# Answers for lanternfish-daemon import-sourcebot (TOML).\n\
         #\n\
         # Every connection held below needs the answers listed under its table.\n\
         # Fill in each value, remove the leading '#', and run the import again with\n\
         # --answers <this file>. Placeholders (0, \"\") are refused until replaced.\n\
         # This file holds no secrets: credentials go in the secret files the report names.\n",
    );
    let mut conns: Vec<(&str, &str)> = plan
        .needs
        .iter()
        .map(|n| (n.source_type, n.conn.as_str()))
        .collect();
    conns.dedup();
    let mut seen = BTreeSet::new();
    for (stype, conn) in conns {
        if !seen.insert((stype, conn)) {
            continue;
        }
        // Connection names passed `valid_conn_name` (a TOML bare key).
        let _ = write!(s, "\n[{stype}.{conn}]\n");
        for n in plan
            .needs
            .iter()
            .filter(|n| n.source_type == stype && n.conn == conn)
        {
            let _ = writeln!(s, "# {}", n.why);
            let _ = writeln!(s, "{}", template_line(&n.key));
        }
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Answers, ImportError> {
        parse(s.as_bytes(), Path::new("/etc/lanternfish/secrets"))
    }

    #[test]
    fn reads_every_key() {
        let a = p(r#"
[github.gh]
orgs = { acme = 12, Acme-Labs = 13 }
user_owners = ["alice"]
cred_kind = "github_app"
app_id = "Iv23liEXAMPLE"
accept_wider_listing = true

[gerrit.review]
username = "lf-sync"

[gitea.tea]
kind = "forgejo"
"#)
        .unwrap();
        let g = a.get("github", "gh").unwrap();
        assert_eq!(g.orgs.len(), 2);
        assert!(g.accept_wider_listing);
        assert_eq!(g.app_id.as_deref(), Some("Iv23liEXAMPLE"));
        assert_eq!(
            a.get("gerrit", "review").unwrap().username.as_deref(),
            Some("lf-sync")
        );
        assert_eq!(
            a.get("gitea", "tea").unwrap().kind.as_deref(),
            Some("forgejo")
        );
    }

    #[test]
    fn refusals_carry_no_value() {
        let canary = "SBCANARY-answer";
        for bad in [
            format!("[github.gh]\ntoken = \"{canary}\"\n"),
            format!("[github.gh]\nPrivate-Key = \"{canary}\"\n"),
            format!("[github.gh]\norgs = {{ acme = \"{canary}\" }}\n"),
            format!("[github.gh]\nnope = \"{canary}\"\n"),
            format!("[github.gh]\nusername = \"{canary}\"\n"),
            format!("[gerrit.g]\nusername = \"a {canary}\"\n"),
            format!("[gerrit.g]\nusername = \"a\u{202e}{canary}\"\n"),
            format!("[github.gh]\napp_id = \"{canary}\" x\n"),
            // Keys are echoed only when they pass `safe_key`.
            format!("[\"{canary} x\"]\n"),
            format!("[github.\"{canary} x\"]\n"),
            format!("[github.gh]\norgs = {{ acme = 0 }}\n# {canary}\n"),
            format!("[github.gh]\norgs = {{ acme = 1, other = 1 }}\n# {canary}\n"),
            format!("[github.gh]\norgs = {{ acme = 1, ACME = 2 }}\n# {canary}\n"),
            format!("[gitea.t]\nkind = \"{canary}\"\n"),
            format!("[github.gh]\ncred_kind = \"{canary}\"\n"),
        ] {
            let e = p(&bad).expect_err(&bad);
            assert_eq!(e.kind(), ErrorKind::Answers, "{bad}");
            for t in [e.to_string(), format!("{e:?}")] {
                assert!(!t.contains("SBCANARY"), "{t}");
            }
        }
        let e = p("[github.gh]\ntoken = 1\n").unwrap_err();
        assert!(e.to_string().contains("holds no secrets"), "{e}");
        let e = p("x = 1\n[github\n").unwrap_err();
        assert_eq!(e.to_string(), "answers file: line 2: not valid TOML");
        let big = vec![b'#'; MAX_ANSWERS + 1];
        assert!(parse(&big, Path::new("/s")).is_err());
    }
}

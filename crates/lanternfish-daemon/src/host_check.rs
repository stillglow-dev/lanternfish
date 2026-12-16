//! The host check of enrollment (R124 slice 2, `docs/design/team-eval.md`
//! §1.1 step 6, §1.2 `lookup`, §1.3): what the host says an account is,
//! asked through the host's configured sync identity and the adapter's own
//! client (no redirects, bare origin, bounded body, credentials redacted).
//!
//! Host answers are **untrusted** (§1.3, T9). Before anything is shown or
//! used:
//! - the answered id must be canonical for the host kind
//!   ([`crate::config::canonical_account_id`]), and for a lookup by id it
//!   must be the id asked;
//! - for a lookup by login, the answered login must equal the asked login
//!   under the host's case rule ([`lanternfish_scm::lookup::same_login`]);
//! - logins, display names and nicknames are cut to 64 characters and
//!   escaped ([`shown`]) when printed: ASCII quotes and backslashes, every
//!   character outside ASCII that is not a letter or a digit (Unicode
//!   quotation marks included), and the modifier letters that look like
//!   quotes; the login is printed on its own labelled line ([`describe`]),
//!   so host text cannot imitate or move it. They are never stored and never
//!   logged: only the stable id the operator confirms is stored, and only a
//!   call count is logged.
//!
//! - an account the host says is an organisation, a team or a bot is
//!   refused: only a person's own account is linked (operator UX N3).
//!
//! Hosts with a check: GitLab, Gitea, Forgejo, GitHub (by id and by login)
//! and Bitbucket Cloud (by uuid, and the workspace member listing). Other
//! kinds have none: `add` refuses and names `--no-host-check`, never a
//! silent fallback.

use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::error::HostError;
use lanternfish_scm::http::Transport;
use lanternfish_scm::lookup::{
    AccountAnswer, AccountKind, AccountQuery, MEMBER_ROWS_MAX, MemberListing, cut, same_login,
    valid_login,
};
use lanternfish_scm::model::IdentityId;
use serde_json::Value;

use crate::config::{Config, HostConfig, LogLevel, canonical_account_id};
use crate::engine::block_on;
use crate::sync::IDENTITY;

/// Builds the REST transport of a host. Production passes
/// [`crate::sync::rest_transport`]; tests pass recorded fixtures.
pub type TransportFor<'a> = &'a dyn Fn(&HostConfig) -> Result<Arc<dyn Transport>>;

/// An account the host described, after §1.3's checks. The id is
/// canonical; `login` and `display` are untrusted text, raw (print them
/// through [`shown`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub login: Option<String>,
    pub display: Option<String>,
    /// What the host says the account is.
    pub kind: AccountKind,
}

/// Characters that Rust calls letters yet that look like quotation marks
/// or apostrophes: the spacing modifier letters (U+02B0-02FF: `ʺ`, `ˮ`,
/// `ʻ`, `ʼ`, …), the modifier tone letters (U+A700-A71F) and the Latin
/// saltillo and modifier quotes (U+A788-A78C). Review round 1 M1.
fn quote_like(c: char) -> bool {
    matches!(c as u32, 0x02b0..=0x02ff | 0xa700..=0xa71f | 0xa788..=0xa78c)
}

/// Untrusted host text as printed: cut to 64 characters, `\` and `"`
/// escaped, every character outside ASCII that is not a letter or a digit
/// escaped as `\u{…}` (so Unicode quotation marks such as `“`, `＂` or `″`
/// cannot pass for quotes: slice-2 review L1), and so is every modifier
/// letter that looks like a quote ([`quote_like`]: `ʺ`, `ˮ`, `ꞌ`, …,
/// review round 1 M1), then the rest (controls, line breaks included)
/// escaped by `printable`. Names in other scripts stay readable. The
/// escaping is the second guard: [`describe`] also prints the login on its
/// own labelled line, so whatever a display name imitates, it cannot move
/// or add that line.
pub fn shown(s: &str) -> String {
    let mut out = String::new();
    for c in cut(s).chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            // The cut's own ellipsis.
            '…' => out.push(c),
            c if !c.is_ascii() && (!c.is_alphanumeric() || quote_like(c)) => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32))
            }
            c => out.push(c),
        }
    }
    crate::quickstart::printable(&out)
}

/// What the host says an account is, every host string through [`shown`],
/// the login on its own labelled line before the display name (review
/// round 1 M1):
///
/// ```text
/// account 17, a user account
///   login:        "jdoe"
///   display name: Jane Doe
/// ```
pub fn describe(a: &Account) -> String {
    let mut s = format!("account {}", shown(&a.id));
    match a.kind {
        AccountKind::User => s.push_str(", a user account"),
        AccountKind::Unknown => s.push_str(", account type not given by the host"),
        // Refused before anything is shown ([`check_id`]).
        AccountKind::Organization | AccountKind::Bot => {
            s.push_str(&format!(", a {} account", a.kind.as_str()))
        }
    }
    match &a.login {
        Some(l) => s.push_str(&format!("\n  login:        \"{}\"", shown(l))),
        None => s.push_str("\n  login:        (none given)"),
    }
    match a.display.as_deref().filter(|d| !d.is_empty()) {
        Some(d) => s.push_str(&format!("\n  display name: {}", shown(d))),
        None => s.push_str("\n  display name: (none given)"),
    }
    s
}

/// An unknown host, naming the hosts the config has (operator UX P5).
pub fn unknown_host(cfg: &Config, name: &str) -> anyhow::Error {
    let known: Vec<&str> = cfg.hosts.iter().map(|h| h.id.as_str()).collect();
    anyhow::anyhow!(
        "unknown host {:?}; this config's hosts: {}",
        crate::quickstart::printable(name),
        if known.is_empty() {
            "none".to_string()
        } else {
            known.join(", ")
        }
    )
}

/// The host of `name`, its kind, and whether it has a check at all.
fn host_of<'c>(cfg: &'c Config, name: &str) -> Result<(&'c HostConfig, HostKind)> {
    let h = cfg.host(name).ok_or_else(|| unknown_host(cfg, name))?;
    let kind = h
        .host_kind()
        .with_context(|| format!("host {name}: kind {:?}", h.kind))?;
    ensure!(
        matches!(
            kind,
            HostKind::GitLab
                | HostKind::Gitea
                | HostKind::Forgejo
                | HostKind::GitHub
                | HostKind::Bbc
        ),
        "host {name} ({}): this build has no host check for its kind; link by id with \
         --link {name}=<id> and --no-host-check (loud: stderr, audit row, `unchecked` in list)",
        h.kind
    );
    ensure!(
        h.sync_identity.is_some(),
        "host {name}: no sync_identity in this config, so the host cannot be asked; link by id \
         with --no-host-check (loud: stderr, audit row, `unchecked` in list)"
    );
    Ok((h, kind))
}

/// The cause class of a `Transient` error (operator UX P10): DNS, TLS,
/// connect, timeout or a 5xx. Read from the transport's own error text
/// (`<endpoint>: <cause>`, or `<endpoint>: status <n>`), never from a host
/// body; only the class is shown.
fn transient_class(detail: &str) -> &'static str {
    let cause = detail
        .split_once(": ")
        .map_or(detail, |(_, c)| c)
        .to_ascii_lowercase();
    if let Some(code) = cause.strip_prefix("status ") {
        // The classifier's transient statuses: 0 (the transport got no HTTP
        // answer at all), 408 and 5xx (review round 1 L5).
        return match code {
            "0" => "connect: no connection to the host could be made, or it was reset",
            "408" => "the host timed out (no answer in time)",
            c if c.starts_with('5') => "the host answered a server error (HTTP 5xx)",
            _ => "the host could not be reached",
        };
    }
    if cause.contains("host not found")
        || cause.contains("dns")
        || cause.contains("resolve")
        || cause.contains("name or service not known")
    {
        "DNS: the host's name does not resolve from here"
    } else if cause.contains("rustls")
        || cause.contains("tls")
        || cause.contains("certificate")
        || cause.contains("handshake")
    {
        "TLS: the handshake or the host's certificate was refused (a private CA needs the host's ca_file)"
    } else if cause.contains("timeout") || cause.contains("timed out") {
        "the host timed out (no answer in time)"
    } else if cause.contains("connection") || cause.starts_with("io:") {
        "connect: no connection to the host could be made, or it was reset"
    } else {
        "the host could not be reached"
    }
}

/// A host error as the CLI shows it: the class only, never the adapter's
/// detail (which names the endpoint, and so the login asked) or any text
/// the host sent.
fn failed(host: &str, e: &HostError) -> anyhow::Error {
    let class = match e {
        HostError::Transient { detail } => transient_class(detail),
        HostError::Throttled { .. } => "the host is rate limiting the sync identity",
        HostError::CredentialFailure { .. } => {
            "the host refused the sync identity (HTTP 401 or 403: a token that is wrong, \
             expired or lacks a scope or the rights to read accounts)"
        }
        HostError::ResourceGone { .. } => "the host answered not found",
        _ => "the host's answer was refused (redirect, malformed or unexpected)",
    };
    anyhow::anyhow!("host {host}: the host check failed: {class}; nothing was written")
}

fn ask(
    cfg: &Config,
    host: &str,
    q: &AccountQuery,
    tf: TransportFor,
) -> Result<Option<AccountAnswer>> {
    let (h, kind) = host_of(cfg, host)?;
    let transport = tf(h)?;
    let iid = IdentityId(IDENTITY.into());
    let r = match kind {
        HostKind::GitLab => {
            let (g, _) = crate::gitlab::build(h, transport)?;
            block_on(g.lookup_account(&iid, q))
        }
        HostKind::Gitea | HostKind::Forgejo => {
            let g = crate::sync::gitea_host(cfg, h, transport)?;
            block_on(g.lookup_account(&iid, q))
        }
        HostKind::GitHub => {
            let g = crate::github::build(cfg, h, transport, None)?;
            block_on(g.host.lookup_account(&g.host.sync_identity().id, q))
        }
        HostKind::Bbc => {
            let g = crate::sync::bbc_host(h, transport)?;
            let perms = g
                .identity_for(lanternfish_scm::hosts::bbcloud::BbcRole::Perms)
                .with_context(|| format!("host {host}: no perms identity"))?;
            block_on(g.lookup_account(&perms.id, q))
        }
        _ => unreachable!("host_of refused the kind"),
    };
    // The host only: never the id, login or answer (§1.3).
    crate::log::event(
        LogLevel::Info,
        "cli",
        "host_lookup",
        &[("host", Value::from(host))],
    );
    r.map_err(|e| failed(host, &e))
}

/// §1.3 on one answer: a canonical id (the asked one, for a lookup by id)
/// and, for a lookup by login, the asked login under the host's case rule.
fn checked(host: &str, kind: HostKind, q: &AccountQuery, a: AccountAnswer) -> Result<Account> {
    ensure!(
        canonical_account_id(kind, &a.id),
        "host {host}: the host answered an id that is not canonical for its kind ({}); refused",
        shown(&a.id)
    );
    match q {
        AccountQuery::Id(id) => ensure!(
            a.id == *id,
            "host {host}: asked for account {}, the host answered account {}; refused",
            shown(id),
            shown(&a.id)
        ),
        AccountQuery::Login(l) => ensure!(
            a.login.as_deref().is_some_and(|x| same_login(l, x)),
            "host {host}: asked for login \"{}\", the host answered login \"{}\"; refused",
            shown(l),
            shown(a.login.as_deref().unwrap_or(""))
        ),
    }
    Ok(Account {
        id: a.id,
        login: a.login,
        display: a.display,
        kind: a.kind,
    })
}

/// What the host says account `id` is (§1.1 step 6). An organisation, a
/// team or a bot account is refused: only a person's own account is
/// linked (operator UX N3).
pub fn check_id(cfg: &Config, host: &str, id: &str, tf: TransportFor) -> Result<Account> {
    let (_, kind) = host_of(cfg, host)?;
    ensure!(
        canonical_account_id(kind, id),
        "host {host}: {} is not a canonical account id for its kind",
        shown(id)
    );
    let q = AccountQuery::Id(id.to_string());
    let a = match ask(cfg, host, &q, tf)? {
        Some(a) => checked(host, kind, &q, a)?,
        None => bail!("host {host}: the host has no account {}", shown(id)),
    };
    match a.kind {
        AccountKind::Organization => bail!(
            "host {host}: account {} is an organisation (or a team or workspace), not a person's \
             account; refused: link each member's own account; nothing was written",
            shown(&a.id)
        ),
        AccountKind::Bot => bail!(
            "host {host}: account {} is a bot account, not a person's; refused; nothing was \
             written",
            shown(&a.id)
        ),
        AccountKind::User | AccountKind::Unknown => Ok(a),
    }
}

/// The stable id of `login` (§1.1 step 3): exactly `lookup` plus the
/// checks. Not on Bitbucket Cloud, whose logins are not stable: list the
/// workspace's members instead.
pub fn resolve_login(cfg: &Config, host: &str, login: &str, tf: TransportFor) -> Result<Account> {
    let (_, kind) = host_of(cfg, host)?;
    if kind == HostKind::Bbc {
        bail!(
            "host {host}: Bitbucket Cloud has no login lookup; list the members with \
             `principal lookup {host} --workspace <W> --filter <text>` and link by uuid with \
             --link {host}=<uuid>"
        );
    }
    ensure!(
        valid_login(login),
        "login \"{}\" is not a login this build will ask a host for ([A-Za-z0-9._-], at most 255)",
        shown(login)
    );
    let q = AccountQuery::Login(login.to_string());
    match ask(cfg, host, &q, tf)? {
        Some(a) => checked(host, kind, &q, a),
        None => bail!(
            "host {host}: the host has no account with login \"{}\"",
            shown(login)
        ),
    }
}

/// What a member listing logs (§1.2): the host and the call count, never
/// the workspace's members, the filter or any name.
pub fn members_log_fields(host: &str, calls: u64) -> Vec<(&'static str, Value)> {
    vec![("host", Value::from(host)), ("calls", Value::from(calls))]
}

/// A Bitbucket Cloud member listing as shown (§1.2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Members {
    /// The rows shown (at most [`MEMBER_ROWS_MAX`]), checked.
    pub rows: Vec<Account>,
    /// Rows matched beyond those shown.
    pub over_rows: usize,
    /// The host had more pages than were read.
    pub more_pages: bool,
    pub size: Option<u64>,
    /// Rows the host answered (before the filter).
    pub read: usize,
    pub calls: u64,
}

/// The members of a configured workspace of Bitbucket Cloud host `host`,
/// filtered by a case-insensitive substring of display name or nickname
/// (§1.2). Rows whose uuid is not canonical are refused (the whole
/// listing: a hostile answer is never shown in part as if whole).
pub fn bbc_members(
    cfg: &Config,
    host: &str,
    workspace: &str,
    filter: Option<&str>,
    tf: TransportFor,
) -> Result<Members> {
    let (h, kind) = host_of(cfg, host)?;
    ensure!(
        kind == HostKind::Bbc,
        "--workspace lists Bitbucket Cloud members; host {host} is {}",
        h.kind
    );
    let configured = h
        .bbc
        .as_ref()
        .map(|b| b.workspaces.iter().any(|w| w == workspace))
        .unwrap_or(false);
    ensure!(
        configured,
        "workspace \"{}\" is not one of host {host}'s configured workspaces",
        shown(workspace)
    );
    let g = crate::sync::bbc_host(h, tf(h)?)?;
    let perms = g
        .identity_for(lanternfish_scm::hosts::bbcloud::BbcRole::Perms)
        .with_context(|| format!("host {host}: no perms identity"))?;
    let r = block_on(g.list_members(&perms.id, workspace));
    let calls = match &r {
        Ok(l) => l.calls,
        Err(_) => g.calls_sent_total(),
    };
    crate::log::event(
        LogLevel::Info,
        "cli",
        "host_lookup",
        &members_log_fields(host, calls),
    );
    let MemberListing {
        rows,
        more,
        size,
        calls,
    } = r.map_err(|e| failed(host, &e))?;
    let needle = filter.map(str::to_lowercase);
    let mut out = Members {
        more_pages: more,
        size,
        read: rows.len(),
        calls,
        ..Members::default()
    };
    for a in rows {
        ensure!(
            canonical_account_id(HostKind::Bbc, &a.id),
            "host {host}: the member listing holds an id that is not a canonical uuid ({}); \
             refused",
            shown(&a.id)
        );
        let hit = needle.as_deref().is_none_or(|n| {
            [a.display.as_deref(), a.login.as_deref()]
                .into_iter()
                .flatten()
                .any(|t| t.to_lowercase().contains(n))
        });
        if !hit {
            continue;
        }
        if out.rows.len() < MEMBER_ROWS_MAX {
            out.rows.push(Account {
                id: a.id,
                login: a.login,
                display: a.display,
                kind: a.kind,
            });
        } else {
            out.over_rows += 1;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_scm::lookup::AccountKind;

    fn answer(id: &str, login: &str) -> AccountAnswer {
        AccountAnswer {
            id: id.into(),
            login: Some(login.into()),
            display: None,
            kind: AccountKind::User,
        }
    }

    /// Slice-2 review L4: `checked`'s asked-id branch. The adapters refuse
    /// another id on the wire already, so only a direct test reaches it.
    #[test]
    fn checked_refuses_an_answer_for_another_id() {
        let q = AccountQuery::Id("17".into());
        let e = checked("gitlab", HostKind::GitLab, &q, answer("18", "jdoe")).unwrap_err();
        assert!(
            e.to_string()
                .contains("asked for account 17, the host answered account 18; refused"),
            "{e}"
        );
        let a = checked("gitlab", HostKind::GitLab, &q, answer("17", "jdoe")).unwrap();
        assert_eq!(a.id, "17");
        // A canonical id is checked first, whatever was asked.
        let e = checked("gitlab", HostKind::GitLab, &q, answer("017", "jdoe")).unwrap_err();
        assert!(e.to_string().contains("not canonical"), "{e}");
    }
}

//! `lanternfish-daemon principal …` and `rotate-enrollment-key` (R124,
//! `docs/design/team-eval.md` §1.1–§1.4).
//!
//! Only someone who can run this CLI as the daemon's user can enroll: it
//! needs write access to `data_dir` and read access to the config and the
//! enrollment key. No request on the query listener, the UI or MCP can
//! create, change or name a link.
//!
//! - Every write runs under the shared data-dir lock (the `remove-idp-link`
//!   pattern) on a store that is present and current; a pending restore's
//!   reset runs first, as at any writable open.
//! - Every write is one `BEGIN IMMEDIATE` transaction in the store
//!   ([`lanternfish_scm::store::Store::enroll_add`] and siblings), which
//!   checks the key id first.
//! - stdout carries the one line of `add` and `rotate` and nothing else;
//!   notes and warnings go to stderr. No token, MAC or key is logged.
//! - That line is the member bundle of §2.2 (slice 3),
//!   `lfrg setup 'lfe1:<host>:<port>:sha256/<pin>:lfe_<token>'`, when the
//!   config serves in-process TLS (`serve.transport = "tls"`) with an
//!   `https://` `serve.ui.public_url`: the host and port come from that
//!   URL, the pin is the SHA-256 of `serve.tls.cert_file`'s leaf. It is
//!   built before the store is written, so a certificate that cannot be
//!   read enrolls nobody. Without in-process TLS there is no pin to give:
//!   the line is the raw `lfe_` token, with a note on stderr.
//!
//! Links are by stable id (`--link host=id`) or by login (`--login
//! host=login`, `--gitlab-login login`), which resolves to the id through
//! the host and stores only the id (slice 2). Every link is confirmed with
//! the host before the write (§1.1 step 6, [`crate::host_check`]): the
//! host's answer is printed on stderr and asked `[y/N]`; `--yes` skips the
//! question, not the fetch, and needs `--expect-id` with a login (R-M2).
//! `--no-host-check` links by id without asking the host, loudly (stderr,
//! audit, `list`); it is never a fallback when the check fails.

use std::io::Write;

use anyhow::{Context, Result, bail, ensure};
use lanternfish_scm::model::{HostId, UnixMillis};
use lanternfish_scm::store::{
    EnrollAdd, EnrollKey, EnrollRefusal, EnrolledRow, EnrolledState, Store, StoreError, SuspendedBy,
};
use serde_json::Value;

use crate::config::{AuthMode, Config, LinkTarget, LogLevel, ms_date, trial_end_ms};
use crate::restore::{LockMode, lock_data_dir};

/// Days left at which a principal or the trial shows `expiring` (**[T]**).
pub const EXPIRING_DAYS: i64 = 3;

const DAY_MS: i64 = 86_400_000;

/// A fresh member token: `lfe_` and 32 random bytes, base64url (43
/// characters). Printed once; never stored.
pub fn new_token() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| anyhow::anyhow!("the system random source failed"))?;
    Ok(format!("lfe_{}", crate::oidc::b64::encode(&b)))
}

/// A fresh enrollment key: 32 random bytes.
pub fn new_key_bytes() -> Result<[u8; 32]> {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| anyhow::anyhow!("the system random source failed"))?;
    Ok(b)
}

/// The config's enrollment settings, or a refusal naming what is missing.
fn enrollment(cfg: &Config) -> Result<(EnrollKey, i64)> {
    ensure!(
        cfg.auth.mode == AuthMode::Static,
        "enrolled principals need auth.mode = \"static\""
    );
    let key = cfg
        .enrollment_key()?
        .context("auth.enrollment_key is not set in this config")?;
    let trial = cfg
        .trial_ends_ms()
        .context("auth.trial_ends is required with auth.enrollment_key")?;
    Ok((key, trial))
}

/// Open the store for a CLI write: present and current. A pending
/// restore's reset runs first, as at any writable open. The shared
/// data-dir lock, held by the caller, keeps `restore` from replacing the
/// store between the check and the write.
fn open_store(cfg: &Config) -> Result<Store> {
    let path = cfg.store_path();
    ensure!(
        path.exists(),
        "no store at {}: start the daemon once first",
        path.display()
    );
    Store::open_read_only(&path).with_context(|| format!("store {}", path.display()))?;
    Store::open(&path).with_context(|| format!("store {}", path.display()))
}

/// The store checks a write would make, made read-only before the host is
/// asked (operator UX A9, slice-2 N2): the store is present and current,
/// its enrollment key id is this key's (or not set yet), and `id` was
/// never enrolled. The write transaction checks all of it again.
fn preflight(cfg: &Config, key: &EnrollKey, id: &str) -> Result<()> {
    let path = cfg.store_path();
    ensure!(
        path.exists(),
        "no store at {}: start the daemon once first",
        path.display()
    );
    let st = Store::open_read_only(&path).with_context(|| format!("store {}", path.display()))?;
    if st.enrollment_key_id()?.is_some_and(|k| k != key.key_id()) {
        return Err(refusal(StoreError::Enroll(EnrollRefusal::KeyMismatch)));
    }
    if st.enrolled_id_reserved(id)? {
        return Err(refusal(StoreError::Enroll(EnrollRefusal::NameReused(
            id.to_string(),
        ))));
    }
    Ok(())
}

fn refusal(e: StoreError) -> anyhow::Error {
    match e {
        StoreError::Enroll(r) => anyhow::anyhow!("{r}"),
        other => anyhow::Error::new(other),
    }
}

/// `<name>` to its principal id, refusing names outside the rule.
pub fn principal_id(name: &str) -> Result<String> {
    let id = format!("{}{name}", lanternfish_scm::store::ENROLLED_PREFIX);
    ensure!(
        lanternfish_scm::store::valid_enrolled_id(&id),
        "name {:?} must match [a-z0-9][a-z0-9._-]{{0,62}}",
        crate::quickstart::printable(name)
    );
    Ok(id)
}

/// `host=id`, through the config's own link validator.
pub fn parse_link(cfg: &Config, id: &str, s: &str) -> Result<(HostId, String)> {
    let (h, a) = s
        .split_once('=')
        .context("--link is <host>=<stable account id>")?;
    if cfg.host(h).is_none() {
        return Err(crate::host_check::unknown_host(cfg, h));
    }
    cfg.check_link(id, h, &LinkTarget::Id { id: a.to_string() })?;
    let host = HostId::new(h.to_string()).map_err(|e| anyhow::anyhow!("host {h:?}: {e}"))?;
    Ok((host, a.to_string()))
}

/// Expiry warnings on stderr (§3.1): the trial and each principal with
/// three days or less left.
pub fn warn_expiring(
    cfg: &Config,
    rows: &[(EnrolledRow, Vec<(String, String)>)],
    err: &mut dyn Write,
    now: i64,
) {
    if let Some(t) = cfg.trial_ends_ms()
        && t - now <= EXPIRING_DAYS * DAY_MS
    {
        let _ = writeln!(
            err,
            "warning: the trial ends {} (auth.trial_ends): set a new trial_ends and run \
             `principal extend --all --until <date>`",
            ms_date(t - 1)
        );
    }
    for (r, _) in rows {
        if state_of(r, now) == "expiring" {
            let _ = writeln!(
                err,
                "warning: {} expires {}",
                r.principal_id,
                ms_date(r.expires_at - 1)
            );
        }
    }
}

/// The `list` state of a row at `now`.
pub fn state_of(r: &EnrolledRow, now: i64) -> &'static str {
    match r.state {
        EnrolledState::Revoked => "revoked",
        EnrolledState::Suspended => "suspended",
        EnrolledState::Active if r.expires_at <= now => "expired",
        EnrolledState::Active if r.expires_at - now <= EXPIRING_DAYS * DAY_MS => "expiring",
        EnrolledState::Active => "active",
    }
}

/// `principal add`'s arguments.
#[derive(Debug, Clone, Default)]
pub struct AddArgs {
    pub name: String,
    /// `<host>=<stable account id>`.
    pub links: Vec<String>,
    /// `<host>=<login>`, resolved to the stable id through the host.
    pub logins: Vec<String>,
    /// A login on the config's only GitLab host.
    pub gitlab_login: Option<String>,
    pub until: Option<String>,
    pub display: Option<String>,
    pub service: bool,
    pub no_host_check: bool,
    /// Skip the `[y/N]` question (the fetch and the printed line stay).
    pub yes: bool,
    /// With a login and `--yes`: the id the login must resolve to.
    pub expect_id: Option<String>,
}

fn expiry(cfg_trial: i64, until: Option<&str>) -> Result<i64> {
    let u = match until {
        Some(u) => trial_end_ms(u).context("--until must be a date YYYY-MM-DD")?,
        None => cfg_trial,
    };
    Ok(u.min(cfg_trial))
}

/// The backup date a restore suspension names; "an unknown date" when
/// the restore marker could not be read (R2-L2).
fn backup_date(ms: i64) -> String {
    if ms > 0 {
        ms_date(ms)
    } else {
        "an unknown date".into()
    }
}

/// Where a member bundle points: `(host, port, pin)` from the config's
/// in-process TLS and its `https://` `serve.ui.public_url`; `None` when
/// the config has neither (no pin to give). A certificate that cannot be
/// read is an error, before anything is written.
pub fn bundle_target(cfg: &Config) -> Result<Option<(String, u16, String)>> {
    if cfg.serve.transport != crate::config::Transport::Tls {
        return Ok(None);
    }
    let (Some(tls), Some(url)) = (
        cfg.serve.tls.as_ref(),
        cfg.serve.ui.as_ref().and_then(|u| u.public_url.as_deref()),
    ) else {
        return Ok(None);
    };
    let u = lanternfish_server::web::url::PublicUrl::parse(url)
        .map_err(|e| anyhow::anyhow!("serve.ui.public_url: {e}"))?;
    if !u.secure() {
        return Ok(None);
    }
    let a = u.authority();
    let host = match a.rsplit_once(':') {
        Some((h, p))
            if !h.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && !a.ends_with(']') =>
        {
            h
        }
        _ => a,
    };
    let pin = crate::selfcert::leaf_pin(&tls.cert_file)
        .context("the member bundle needs the pin of serve.tls.cert_file")?;
    Ok(Some((host.to_ascii_lowercase(), u.port(), pin)))
}

/// The one stdout line of `add` and `rotate`: the member bundle, or the
/// raw token (with the reason on stderr).
fn token_line(
    target: &Option<(String, u16, String)>,
    token: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    match target {
        Some((host, port, pin)) => {
            writeln!(out, "lfrg setup 'lfe1:{host}:{port}:{pin}:{token}'")?;
            writeln!(
                err,
                "Send the line above to the member over a channel you trust: it holds their token \
                 and is shown only once (lost: `principal rotate`). They run `lfrg setup -` and paste \
                 the whole line, `lfrg setup '…'` included (it stays out of shell history), then \
                 `claude mcp add lanternfish -- lfrg mcp`."
            )?;
        }
        None => {
            writeln!(out, "{token}")?;
            writeln!(
                err,
                "note: no member bundle (it needs serve.transport = \"tls\" with serve.tls and an \
                 https:// serve.ui.public_url): give the member the server's URL and this token"
            )?;
        }
    }
    Ok(())
}

/// `principal add` with the host's REST transport and the question on
/// stdin: stdout gets the bundle (or token) line only.
pub fn add(cfg: &Config, a: &AddArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    add_with(
        cfg,
        a,
        &crate::sync::rest_transport,
        &mut ask_stdin,
        out,
        err,
    )
}

/// `--login host=login` and `--gitlab-login login` as `(host, login)`.
fn login_args(cfg: &Config, a: &AddArgs) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for l in &a.logins {
        let (h, login) = l.split_once('=').context("--login is <host>=<login>")?;
        out.push((h.to_string(), login.to_string()));
    }
    if let Some(login) = &a.gitlab_login {
        let gl: Vec<&str> = cfg
            .hosts
            .iter()
            .filter(|h| h.host_kind() == Some(lanternfish_scm::caps::HostKind::GitLab))
            .map(|h| h.id.as_str())
            .collect();
        ensure!(
            gl.len() == 1,
            "--gitlab-login needs exactly one GitLab host in the config ({} found); use \
             --login <host>=<login>",
            gl.len()
        );
        out.push((gl[0].to_string(), login.clone()));
    }
    Ok(out)
}

/// `principal add`: every link confirmed with the host (or `--no-host-check`,
/// loud), then one write. `tf` builds a host's transport; `confirm` asks a
/// `[y/N]` question on stderr. Nothing is written, and no id is reserved,
/// unless every link is confirmed.
pub fn add_with(
    cfg: &Config,
    a: &AddArgs,
    tf: crate::host_check::TransportFor,
    confirm: &mut dyn FnMut(&str) -> bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let (key, trial) = enrollment(cfg)?;
    let id = principal_id(&a.name)?;
    let logins = login_args(cfg, a)?;
    ensure!(
        !a.links.is_empty() || !logins.is_empty(),
        "give at least one --link <host>=<id>, --login <host>=<login> or --gitlab-login <login>"
    );
    ensure!(
        !(a.no_host_check && !logins.is_empty()),
        "--login and --gitlab-login ask the host, so they cannot be combined with \
         --no-host-check; link by id with --link <host>=<id> instead"
    );
    ensure!(
        a.expect_id.is_none() || !logins.is_empty(),
        "--expect-id checks the id a --login or --gitlab-login resolves to; there is none"
    );
    if a.yes && !logins.is_empty() {
        ensure!(
            a.expect_id.is_some(),
            "--yes with --login or --gitlab-login needs --expect-id <id>: a mistyped login that \
             resolves to a real colleague would otherwise link without anyone reading the answer"
        );
        ensure!(
            logins.len() == 1,
            "--expect-id names one id, so --yes takes one --login or --gitlab-login; run `add` \
             without --yes to confirm several"
        );
    }
    let mut links = a
        .links
        .iter()
        .map(|l| parse_link(cfg, &id, l))
        .collect::<Result<Vec<_>>>()?;
    // Everything local first (operator UX A9, slice-2 N2): the expiry, the
    // display name, the bundle's certificate, the store, its key id and
    // the name, before the host or the operator is asked anything.
    let now = UnixMillis::now();
    let expires_at = expiry(trial, a.until.as_deref())?;
    ensure!(
        expires_at > now.0,
        "the expiry ({}) is already past",
        ms_date(expires_at - 1)
    );
    let display = crate::quickstart::printable(a.display.as_deref().unwrap_or(&a.name));
    let target = bundle_target(cfg)?;
    preflight(cfg, &key, &id)?;
    // The login each link came from, re-checked on the by-id fetch.
    let mut from_login: Vec<Option<String>> = vec![None; links.len()];
    let mut checked = Vec::new();
    if !a.no_host_check {
        for (h, login) in &logins {
            let acc = crate::host_check::resolve_login(cfg, h, login, tf)?;
            if let Some(want) = &a.expect_id {
                ensure!(
                    acc.id == *want,
                    "host {h}: login \"{}\" resolves to account {}, not the --expect-id {}; \
                     nothing was written",
                    crate::host_check::shown(login),
                    crate::host_check::shown(&acc.id),
                    crate::quickstart::printable(want)
                );
            }
            // The same checks as a link by id (exactly lookup plus --link).
            links.push(parse_link(cfg, &id, &format!("{h}={}", acc.id))?);
            from_login.push(Some(login.clone()));
        }
        for ((h, acc), login) in links.iter().zip(&from_login) {
            let found = crate::host_check::check_id(cfg, h.as_str(), acc, tf)?;
            // Slice-2 review L7: the confirmation fetch must describe the
            // login that resolved to this id, or the host changed its
            // answer between the two calls.
            if let Some(l) = login {
                ensure!(
                    found
                        .login
                        .as_deref()
                        .is_some_and(|x| lanternfish_scm::lookup::same_login(l, x)),
                    "host {h}: login \"{}\" resolved to account {}, but the host then described \
                     that account with login \"{}\"; refused; nothing was written",
                    crate::host_check::shown(l),
                    crate::host_check::shown(acc),
                    crate::host_check::shown(found.login.as_deref().unwrap_or(""))
                );
            }
            checked.push((h.clone(), found));
        }
        for (h, found) in &checked {
            let q = format!(
                "host {h}: {}\nLink {id} to it? [y/N] ",
                crate::host_check::describe(found)
            );
            if a.yes {
                writeln!(err, "{}(--yes)", q)?;
            } else if !confirm(&q) {
                bail!("not confirmed: nothing was written");
            }
        }
    }
    let token = new_token()?;
    let _lock = lock_data_dir(&cfg.data_dir, LockMode::Shared)?;
    let mut st = open_store(cfg)?;
    let req = EnrollAdd {
        principal_id: id.clone(),
        display,
        kind: if a.service { "service" } else { "user" }.into(),
        token_mac: key.token_mac(&token),
        expires_at,
        unchecked: a.no_host_check,
        links: links.clone(),
    };
    if a.no_host_check {
        for (h, acc) in &links {
            writeln!(
                err,
                "warning: --no-host-check: host {h}: account {acc} is linked to {id} unchecked"
            )?;
        }
    }
    let done = st.enroll_add(&req, &key, now).map_err(refusal)?;
    for (p, h) in &done.taken_over {
        writeln!(
            err,
            "note: the stale link of {p} on host {h} was taken over"
        )?;
    }
    crate::log::event(
        LogLevel::Info,
        "cli",
        "principal_enrolled",
        &[
            ("principal", Value::from(id.as_str())),
            (
                "hosts",
                Value::from(links.iter().map(|(h, _)| h.to_string()).collect::<Vec<_>>()),
            ),
            ("unchecked", Value::from(a.no_host_check)),
        ],
    );
    token_line(&target, &token, out, err)?;
    let user_min = cfg.perms.user_sync_interval_s.div_ceil(60);
    // A Bitbucket Cloud host with no perms identity never runs a permission
    // round (the sync's `no_perms_identity` warning) and the tick never
    // probes on it: no wait applies there, and none is promised.
    let (idle, live): (Vec<_>, Vec<_>) = links
        .iter()
        .cloned()
        .partition(|(h, _)| bbc_without_perms(cfg, h));
    let live_when = if live.is_empty() {
        None
    } else {
        Some(match round_wait_s(cfg, &live) {
            Some(wait_s) => format!(
                "{id} sees results after its first user round on each linked host (about {} min).",
                wait_s.div_ceil(60)
            ),
            None => format!(
                "{id} is probed at the sync loop's next tick on each linked host, within seconds \
                 (later while a permission round runs; at the next user round, about {user_min} \
                 min, if the probe fails)."
            ),
        })
    };
    let idle_when = (!idle.is_empty()).then(|| {
        let hosts: Vec<String> = idle.iter().map(|(h, _)| h.to_string()).collect();
        format!(
            "{id} is not probed on host {}: it has no perms identity, so no permission round \
             runs there and its answers stay incomplete until one is configured.",
            hosts.join(", ")
        )
    });
    let when = [live_when, idle_when]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    writeln!(
        err,
        "{when} Until then its answers are incomplete: perm_stale, \"{}\" (lfrg --why shows \
         it). Expires {}.",
        crate::visibility::NOT_PROBED,
        ms_date(expires_at - 1)
    )?;
    warn_expiring(cfg, &st.enrolled()?, err, now.0);
    Ok(())
}

/// A Bitbucket Cloud host whose config has no perms identity (`sync_identity`):
/// its sync runs no permission round and the tick probes nothing.
fn bbc_without_perms(cfg: &Config, h: &HostId) -> bool {
    use lanternfish_scm::caps::HostKind;
    cfg.host(h.as_str())
        .is_some_and(|c| c.host_kind() == Some(HostKind::Bbc) && c.sync_identity.is_none())
}

/// How long until every one of `links` is first probed, when some link
/// waits for a round: the host's next round that evaluates the account
/// (the user round, but on Azure DevOps, which has no user-centric source,
/// the repo sweep), the longest of the linked hosts. `None` when every link
/// is probed at the sync loop's next tick: a GitLab account (the link is
/// written with the enrolment, and the tick probes an account with no user
/// snapshot yet with a Sudo listing), or a Bitbucket Cloud account with no
/// delegated token (the tick writes its token-less snapshot).
fn round_wait_s(cfg: &Config, links: &[(HostId, String)]) -> Option<u64> {
    use lanternfish_scm::caps::HostKind;
    links
        .iter()
        .filter_map(|(h, acct)| {
            let host = cfg.host(h.as_str());
            match host.and_then(|c| c.host_kind()) {
                Some(HostKind::GitLab) => None,
                // No delegated token for the account: the tick writes its
                // token-less snapshot (the same one the user round writes).
                Some(HostKind::Bbc)
                    if !host
                        .and_then(|c| c.bbc.as_ref())
                        .is_some_and(|b| b.user_tokens.iter().any(|u| &u.account == acct)) =>
                {
                    None
                }
                Some(HostKind::AdoServices | HostKind::AdoServer) => {
                    Some(cfg.perms.repo_sweep_interval_s)
                }
                _ => Some(cfg.perms.user_sync_interval_s),
            }
        })
        .max()
}

/// `principal lookup <host> <login>`: the id, login and display name the
/// host gives for `login`, tab-separated under a header line on stdout,
/// and how to link it on stderr. Writes nothing. It needs only the host's
/// sync identity, so it runs in any auth mode (operator UX N5): its answer
/// also serves a config `[[principal]] links` entry.
pub fn lookup_login(
    cfg: &Config,
    host: &str,
    login: &str,
    tf: crate::host_check::TransportFor,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let acc = crate::host_check::resolve_login(cfg, host, login, tf)?;
    let s = crate::host_check::shown;
    writeln!(out, "id\tlogin\tdisplay name")?;
    writeln!(
        out,
        "{}\t{}\t{}",
        s(&acc.id),
        acc.login.as_deref().map(s).unwrap_or_default(),
        acc.display.as_deref().map(s).unwrap_or_default()
    )?;
    writeln!(
        err,
        "link it: principal add <name> --link {host}={} (the host is asked again and you confirm)",
        s(&acc.id)
    )?;
    Ok(())
}

/// `principal lookup <bbc host> --workspace W [--filter t]`: the
/// workspace's members (uuid, nickname, display name), one per line on
/// stdout; what was not shown is said on stderr. Writes nothing.
pub fn lookup_members(
    cfg: &Config,
    host: &str,
    workspace: &str,
    filter: Option<&str>,
    tf: crate::host_check::TransportFor,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let m = crate::host_check::bbc_members(cfg, host, workspace, filter, tf)?;
    let s = crate::host_check::shown;
    if !m.rows.is_empty() {
        writeln!(out, "uuid\tnickname\tdisplay name")?;
    }
    for a in &m.rows {
        writeln!(
            out,
            "{}\t{}\t{}",
            s(&a.id),
            a.login.as_deref().map(s).unwrap_or_default(),
            a.display.as_deref().map(s).unwrap_or_default()
        )?;
    }
    if m.rows.is_empty() {
        writeln!(err, "no member matched")?;
    }
    if m.over_rows > 0 {
        writeln!(
            err,
            "{} more matching member(s) not shown (at most {} rows); narrow with --filter",
            m.over_rows,
            lanternfish_scm::lookup::MEMBER_ROWS_MAX
        )?;
    }
    if let Some(n) = m.size.filter(|n| !m.more_pages && *n > m.read as u64) {
        writeln!(
            err,
            "note: the host says the workspace has {n} members; {} were read (the listing changed \
             while it was read, or the host's count is off): a member not shown can still be \
             linked by uuid with --link {host}=<uuid>",
            m.read
        )?;
    }
    if m.more_pages {
        writeln!(
            err,
            "the listing stopped after {} pages{}: members past them were not read, so the \
             filter did not see them either; link such a member by uuid with --link {host}=<uuid>",
            lanternfish_scm::lookup::MEMBER_PAGES_MAX,
            m.size
                .map(|n| format!(" (the workspace has {n} members)"))
                .unwrap_or_default()
        )?;
    }
    Ok(())
}

/// `principal list` (and `--audit`).
pub fn list(cfg: &Config, audit: bool, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let path = cfg.store_path();
    let st = Store::open_read_only(&path).with_context(|| format!("store {}", path.display()))?;
    let now = UnixMillis::now().0;
    let rows = st.enrolled()?;
    let p = crate::quickstart::printable;
    for (r, links) in &rows {
        let mut state = state_of(r, now).to_string();
        if r.suspended_by == Some(SuspendedBy::Restore) {
            state = format!(
                "suspended (restore of a backup from {})",
                backup_date(r.backup_at.unwrap_or(0))
            );
        } else if r.suspended_by == Some(SuspendedBy::KeyRotation) {
            state = "suspended (key rotation)".into();
        }
        let links: Vec<String> = links
            .iter()
            .map(|(h, a)| format!("{}={}", p(h), p(a)))
            .collect();
        writeln!(
            out,
            "{}\t{}\t{}\tcreated {}\texpires {}\t{}{}\t{}",
            p(&r.principal_id),
            p(&r.display),
            p(&r.kind),
            ms_date(r.created_at),
            ms_date(r.expires_at - 1),
            state,
            if r.unchecked { "\tunchecked" } else { "" },
            links.join(",")
        )?;
    }
    if audit {
        for a in st.enrolled_audit()? {
            writeln!(
                out,
                "audit\t{}\t{}\t{}\t{}\t{}\tuid {}{}",
                a.at,
                p(&a.action),
                p(&a.principal_id),
                a.host_id.as_deref().map(p).unwrap_or_default(),
                a.account_id.as_deref().map(p).unwrap_or_default(),
                a.actor_uid,
                a.note.map(|n| format!("\t{}", p(&n))).unwrap_or_default()
            )?;
        }
    }
    warn_expiring(cfg, &rows, err, now);
    Ok(())
}

/// `principal rotate`: a new token, same id and links. A principal
/// suspended by a restore needs `confirm` (asked on stderr; `--yes` does
/// not answer it).
pub fn rotate(
    cfg: &Config,
    name: &str,
    until: Option<&str>,
    confirm: &mut dyn FnMut(&str) -> bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let (key, trial) = enrollment(cfg)?;
    let id = principal_id(name)?;
    let now = UnixMillis::now();
    let expires_at = expiry(trial, until)?;
    ensure!(expires_at > now.0, "the expiry is already past");
    let target = bundle_target(cfg)?;
    let token = new_token()?;
    let _lock = lock_data_dir(&cfg.data_dir, LockMode::Shared)?;
    let mut st = open_store(cfg)?;
    let mac = key.token_mac(&token);
    let done = match st.enroll_rotate(&id, &key, mac, expires_at, false, now) {
        Err(StoreError::Enroll(EnrollRefusal::NeedsRestoreConfirm { backup_at, .. })) => {
            let q = format!(
                "{id} was suspended by a restore of a backup from {}. A revocation made after \
                 that date cannot be known. Reactivate {id} with a new token? [y/N] ",
                backup_date(backup_at)
            );
            if !confirm(&q) {
                bail!("not confirmed: {id} stays suspended");
            }
            st.enroll_rotate(&id, &key, mac, expires_at, true, now)
                .map_err(refusal)?
        }
        r => r.map_err(refusal)?,
    };
    for (h, a) in &done.dropped {
        writeln!(
            err,
            "note: the link on host {h} (account {a}) was dropped: the account is linked to \
             someone else now"
        )?;
    }
    crate::log::event(
        LogLevel::Info,
        "cli",
        "principal_rotated",
        &[("principal", Value::from(id.as_str()))],
    );
    token_line(&target, &token, out, err)?;
    warn_expiring(cfg, &st.enrolled()?, err, now.0);
    Ok(())
}

/// `principal extend`: one principal (`Some`) or every active one. A date
/// earlier than a principal's current expiry shortens its access, and is
/// refused unless `shorten` (operator UX A5): it is the response to a
/// suspected leak, so it must be possible, but never by a typo.
pub fn extend(
    cfg: &Config,
    name: Option<&str>,
    until: &str,
    shorten: bool,
    err: &mut dyn Write,
) -> Result<()> {
    let (key, trial) = enrollment(cfg)?;
    let id = name.map(principal_id).transpose()?;
    let until = trial_end_ms(until).context("--until must be a date YYYY-MM-DD")?;
    let now = UnixMillis::now();
    let _lock = lock_data_dir(&cfg.data_dir, LockMode::Shared)?;
    let mut st = open_store(cfg)?;
    let rows = st.enrolled()?;
    let before: std::collections::BTreeMap<String, i64> = rows
        .iter()
        .map(|(r, _)| (r.principal_id.clone(), r.expires_at))
        .collect();
    let created: std::collections::BTreeMap<String, i64> = rows
        .iter()
        .map(|(r, _)| (r.principal_id.clone(), r.created_at))
        .collect();
    let done = st
        .enroll_extend(id.as_deref(), until, trial, shorten, &key, now)
        .map_err(|e| match e {
            // Review round 1 L4: name what made the new expiry earlier,
            // the date typed and, when a cap applied, the capped date.
            StoreError::Enroll(EnrollRefusal::Shortens { id, from, to }) if to >= until => {
                anyhow::anyhow!(
                    "{id} expires {}; --until {} would shorten its access, so nothing was \
                     changed. To shorten it (for example after a suspected leak), pass \
                     --shorten; `revoke` ends the token at once, and `rotate` replaces it",
                    ms_date(from - 1),
                    ms_date(until - 1)
                )
            }
            StoreError::Enroll(EnrollRefusal::Shortens { id, from, to }) => {
                let cause = if to >= trial {
                    format!("auth.trial_ends ({})", ms_date(trial - 1))
                } else {
                    format!(
                        "the 90-day token life (issued {})",
                        created.get(&id).map_or_else(|| "?".into(), |c| ms_date(*c))
                    )
                };
                anyhow::anyhow!(
                    "{id} expires {}; --until {} is capped at {} by {cause}, earlier than its \
                     current expiry, so extending would shorten its access; nothing was \
                     changed. Pass --shorten to accept {} anyway; to give it longer, move \
                     auth.trial_ends later (the trial) or `rotate` it (a new 90-day token)",
                    ms_date(from - 1),
                    ms_date(until - 1),
                    ms_date(to - 1),
                    ms_date(to - 1)
                )
            }
            e => refusal(e),
        })?;
    for (p, e) in &done {
        let was = before.get(p).copied().unwrap_or(*e);
        if *e < was {
            writeln!(
                err,
                "{p}: shortened from {} to {}{}",
                ms_date(was - 1),
                ms_date(e - 1),
                if *e <= now.0 {
                    ": its access has ended"
                } else {
                    ""
                }
            )?;
        } else {
            writeln!(err, "{p}: expires {}", ms_date(e - 1))?;
        }
        if *e < until {
            writeln!(
                err,
                "note: {p} is capped at {} (90 days from its token's issue, or trial_ends); \
                 past that, rotate it",
                ms_date(e - 1)
            )?;
        }
        crate::log::event(
            LogLevel::Info,
            "cli",
            "principal_extended",
            &[
                ("principal", Value::from(p.as_str())),
                ("shortened", Value::from(*e < was)),
            ],
        );
    }
    warn_expiring(cfg, &st.enrolled()?, err, now.0);
    Ok(())
}

/// `principal revoke`: terminal and idempotent; echoes the name.
pub fn revoke(cfg: &Config, name: &str, err: &mut dyn Write) -> Result<()> {
    let (key, _) = enrollment(cfg)?;
    let id = principal_id(name)?;
    let now = UnixMillis::now();
    let _lock = lock_data_dir(&cfg.data_dir, LockMode::Shared)?;
    let mut st = open_store(cfg)?;
    let changed = st.enroll_revoke(&id, &key, now).map_err(refusal)?;
    if changed {
        writeln!(err, "revoked {id}: its token fails from the next request")?;
        crate::log::event(
            LogLevel::Info,
            "cli",
            "principal_revoked",
            &[("principal", Value::from(id.as_str()))],
        );
    } else {
        writeln!(err, "{id} was revoked already")?;
    }
    Ok(())
}

/// `rotate-enrollment-key`: every role stopped (the exclusive data-dir
/// lock). Writes a new key file in place of the configured one, then in
/// one transaction stores its id and suspends every active principal.
pub fn rotate_enrollment_key(cfg: &Config, err: &mut dyn Write) -> Result<()> {
    enrollment(cfg)?;
    let Some(lanternfish_scm::cred::SecretRef::File(path)) = &cfg.auth.enrollment_key else {
        bail!("auth.enrollment_key must be file:<path>");
    };
    let _lock = lock_data_dir(&cfg.data_dir, LockMode::Exclusive)?;
    let mut st = open_store(cfg)?;
    let bytes = new_key_bytes()?;
    write_key_file(path, &bytes)?;
    let key = EnrollKey::from_bytes(&bytes).context("key length")?;
    let n = st.enroll_rotate_key(&key, UnixMillis::now())?;
    writeln!(
        err,
        "new enrollment key written to {}; {n} principal(s) suspended: bring each back with \
         `principal rotate <name>`",
        path.display()
    )?;
    crate::log::event(
        LogLevel::Warn,
        "cli",
        "enrolled_suspended",
        &[
            ("cause", Value::from("key_rotation")),
            ("count", Value::from(n)),
        ],
    );
    Ok(())
}

/// Write `bytes` to `path` as a new `0600` file, atomically (a temporary
/// file in the same directory, synced, then renamed).
pub fn write_key_file(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().context("key path has no directory")?;
    let tmp = dir.join(format!(
        ".{}.new-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("enroll.key"),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    std::fs::File::open(dir).and_then(|d| d.sync_all()).ok();
    Ok(())
}

/// Read a `[y/N]` answer from stdin, the question on stderr.
pub fn ask_stdin(q: &str) -> bool {
    ask_from(q, &mut std::io::stdin().lock(), &mut std::io::stderr())
}

/// Ask `q` on `err` and read the answer from `input`.
pub fn ask_from(q: &str, input: &mut dyn std::io::BufRead, err: &mut dyn Write) -> bool {
    let _ = write!(err, "{q}");
    let _ = err.flush();
    let mut s = String::new();
    let ok = input.read_line(&mut s).is_ok();
    // No newline came back (end of input, or a bare answer): end the
    // question's line, so what follows starts on its own (operator UX P2).
    if !s.ends_with('\n') {
        let _ = writeln!(err);
    }
    ok && matches!(s.trim(), "y" | "Y" | "yes")
}

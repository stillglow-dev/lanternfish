//! `lanternfish-daemon run | check-config | estimate | healthcheck | backup |
//! restore | reset-clock-mark | unquarantine | principal |
//! rotate-enrollment-key | token-hash | openapi | quickstart |
//! import-sourcebot`, and the hidden `__nav-worker` (the nav
//! parse worker).

use std::io::{Read, Write};
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use lanternfish_daemon::config::Config;
use lanternfish_daemon::run;

#[derive(Debug, Parser)]
#[command(
    name = "lanternfish-daemon",
    about = "lanternfish daemon (docs/design/e2e.md)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Run the configured roles until SIGINT/SIGTERM.
    Run {
        #[arg(long)]
        config: PathBuf,
    },
    /// Validate a config without starting anything.
    CheckConfig {
        #[arg(long)]
        config: PathBuf,
    },
    /// Estimate disk, first-sync time, sweep length and REST calls an hour
    /// for a Bitbucket Cloud host, from the config and a saved repository
    /// listing (docs/design/estimator.md). Offline: contacts no host,
    /// writes nothing, reads no secret. Every figure is an estimate with a
    /// range; none is for publication.
    Estimate {
        #[arg(long)]
        config: PathBuf,
        /// The `/2.0/repositories/{workspace}` listing JSON: one page or an
        /// array of pages, saved by the operator.
        #[arg(long)]
        inventory: PathBuf,
        /// Facts a listing lacks (TOML): plan, paid_users, members,
        /// readers_per_repo, the role accounts, per-repo readers and
        /// changes_per_day.
        #[arg(long)]
        facts: Option<PathBuf>,
        /// The sweep sizing check (R119): a JSON object keyed by
        /// workspace slug, each the saved first page (or every page) of
        /// `/2.0/workspaces/{workspace}/permissions/repositories?pagelen=1`.
        #[arg(long)]
        perm_size: Option<PathBuf>,
        /// The host's id, when the config has more than one Bitbucket
        /// Cloud host.
        #[arg(long)]
        host: Option<String>,
        /// The same figures as JSON.
        #[arg(long)]
        json: bool,
        /// Also list the N largest repositories by name.
        #[arg(long, default_value_t = 0)]
        top: usize,
        /// A manifest of the kept refs and their mirrors, from a previous
        /// index build (its generation keeps one in `manifests/`). Adds
        /// the index content measured from the mirrors under the config's
        /// content rules: what `content.bin` will hold (a re-estimate after
        /// a build, not a preview before the first). Costs about the
        /// content part of a build; reads the mirrors with read-only git;
        /// writes nothing.
        #[arg(long)]
        manifest: Option<PathBuf>,
    },
    /// Exit 0 if the operator listener's `/healthz` answers 200 within 2 s
    /// (the container HEALTHCHECK; no curl in the image).
    Healthcheck {
        #[arg(long)]
        config: PathBuf,
    },
    /// Copy the live permission store online into a new 0600 file. The
    /// copy carries a restore marker: restoring it (or copying it into
    /// place by hand) resets every permission until a fresh sync.
    Backup {
        #[arg(long)]
        config: PathBuf,
        /// The backup file to create (refused if it exists).
        #[arg(long)]
        out: PathBuf,
    },
    /// Put a store backup in place and reset every permission (nothing is
    /// visible until every host has resynced). Refused while any daemon
    /// process runs on the data_dir.
    Restore {
        #[arg(long)]
        config: PathBuf,
        /// The backup file (from `backup`).
        #[arg(long)]
        from: PathBuf,
    },
    /// Set the store's clock high-water mark to this host's clock, for a
    /// mark set by a clock that ran fast. Run it only when the clock is
    /// known correct: it re-opens the stepped-back-clock window once.
    /// Refused while any daemon process runs on the data_dir.
    ResetClockMark {
        #[arg(long)]
        config: PathBuf,
    },
    /// Take a quarantined repository back to active and make it due at once
    /// (backing up the store first). Refused while any daemon process runs
    /// on the data_dir, and while its mirror is still over the size cap
    /// unless --delete-mirror is given.
    Unquarantine {
        #[arg(long)]
        config: PathBuf,
        /// Remove the repository's mirror when it is over the cap, so the
        /// next sync re-clones it in full, and any mirror an interrupted
        /// earlier run moved aside. Only once the content on the code host
        /// fits under the cap, with room for at least what later fetches
        /// add.
        #[arg(long)]
        delete_mirror: bool,
        /// The repository id, as search results and the `startup_unserved`
        /// log event name it (`<host>/<path>`).
        repo: String,
    },
    /// Permanently retire one IdP principal, host and account mapping, even if absent.
    RemoveIdpLink {
        #[arg(long)]
        config: PathBuf,
        /// The old principal id, including its original OIDC prefix.
        #[arg(long)]
        principal: String,
        #[arg(long)]
        host: String,
        /// The stable account id on that host.
        #[arg(long)]
        account: String,
    },
    /// Enrolled principals of a team evaluation (static mode with
    /// `auth.enrollment_key`; docs/design/team-eval.md).
    Principal {
        #[command(subcommand)]
        cmd: PrincipalCmd,
    },
    /// Write a new enrollment key file and suspend every active enrolled
    /// principal (bring each back with `principal rotate`). Refused while
    /// any daemon process runs on the data_dir.
    RotateEnrollmentKey {
        #[arg(long)]
        config: PathBuf,
    },
    /// Print the BLAKE3 hash of a token read from stdin (for the token file).
    TokenHash,
    /// Print the OpenAPI 3.1 description (JSON, stdout) of the query
    /// listener's HTTP API that this config serves (`serve.arm`,
    /// `[index.nav]`). Opens no index, binds nothing, contacts no host,
    /// reads no file but the config and no environment variable.
    Openapi {
        #[arg(long)]
        config: PathBuf,
    },
    /// Write a config, branch policies and a report from a Sourcebot
    /// configuration file (v3 schema).
    ///
    /// Exit codes: 0 identical (reserved: today every import has at least
    /// the trigram-cap difference); 2 written, differences listed (the
    /// config is usable; stdout and import-report.md name every
    /// difference, the caps first, "indexes more than the source" before
    /// losses); 1 refused, nothing written.
    ImportSourcebot {
        /// The configuration file to read (JSON with comments).
        #[arg(long)]
        input: PathBuf,
        /// A new or empty directory for the outputs.
        #[arg(long)]
        out: PathBuf,
        /// Operator-written answers (TOML), see answers.template.toml.
        #[arg(long)]
        answers: Option<PathBuf>,
        /// The daemon's data_dir (default /var/lib/lanternfish).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Where the config expects the secret files (default <out>/secrets).
        #[arg(long)]
        secrets_dir: Option<PathBuf>,
    },
    /// The one-command quick start's generator: scan, init, token
    /// (docs/design/install.md §3.6). Single-user evaluation mode only.
    Quickstart {
        #[command(subcommand)]
        cmd: lanternfish_daemon::quickstart::Cmd,
    },
}

#[derive(Debug, Subcommand)]
enum PrincipalCmd {
    /// Enroll a member: prints their token on stdout, once.
    Add {
        #[arg(long)]
        config: PathBuf,
        /// The member's name; the principal id is `eval:<name>`.
        name: String,
        /// `<host>=<stable account id>` (repeat per host).
        #[arg(long = "link")]
        links: Vec<String>,
        /// `<host>=<login>`: resolved to the stable id through the host,
        /// which alone is stored (repeat per host).
        #[arg(long = "login")]
        logins: Vec<String>,
        /// A login on the config's only GitLab host.
        #[arg(long)]
        gitlab_login: Option<String>,
        /// The last day of the token (default and cap: auth.trial_ends).
        #[arg(long)]
        until: Option<String>,
        /// For logs and the UI.
        #[arg(long)]
        display: Option<String>,
        /// A service account rather than a person.
        #[arg(long)]
        service: bool,
        /// Link without asking the host what the account is (loud).
        #[arg(long)]
        no_host_check: bool,
        /// Do not ask `[y/N]`: the host is still asked and its answer
        /// printed. With a login it needs --expect-id.
        #[arg(long)]
        yes: bool,
        /// The id the login must resolve to (with --yes).
        #[arg(long)]
        expect_id: Option<String>,
    },
    /// What the host says a login is (id, login, display name), or, for
    /// Bitbucket Cloud, a workspace's members. Writes nothing.
    Lookup {
        #[arg(long)]
        config: PathBuf,
        host: String,
        #[arg(required_unless_present = "workspace", conflicts_with = "workspace")]
        login: Option<String>,
        /// Bitbucket Cloud: list this configured workspace's members.
        #[arg(long)]
        workspace: Option<String>,
        /// Only members whose display name or nickname contains this text
        /// (case-insensitive).
        #[arg(long, requires = "workspace")]
        filter: Option<String>,
    },
    /// Enrolled principals, their state, expiry and links.
    List {
        #[arg(long)]
        config: PathBuf,
        /// Also print the audit rows.
        #[arg(long)]
        audit: bool,
    },
    /// A new token for a principal, same id and links.
    Rotate {
        #[arg(long)]
        config: PathBuf,
        name: String,
        #[arg(long)]
        until: Option<String>,
    },
    /// Move the expiry of one principal, or of every active one, without a
    /// new token (capped at 90 days from the token's issue).
    Extend {
        #[arg(long)]
        config: PathBuf,
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        name: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        until: String,
        /// Allow a date earlier than a principal's current expiry: it
        /// shortens (or, for a past date, ends) their access. Use it after
        /// a suspected leak; `revoke` and `rotate` end a token at once.
        #[arg(long)]
        shorten: bool,
    },
    /// Revoke a principal (final): its token fails from the next request.
    Revoke {
        #[arg(long)]
        config: PathBuf,
        name: String,
    },
}

/// `principal …`: the operator's text on stderr first, then the command's
/// log lines, held until it ends (operator UX P1), so a JSON line never
/// lands between a question and its answer. stdout carries the token line
/// only.
fn principal_cmd(cmd: PrincipalCmd) -> anyhow::Result<()> {
    lanternfish_daemon::log::hold();
    let r = principal_run(cmd);
    let mut err = std::io::stderr().lock();
    for l in lanternfish_daemon::log::take_held() {
        let _ = writeln!(err, "{l}");
    }
    r
}

fn principal_run(cmd: PrincipalCmd) -> anyhow::Result<()> {
    use lanternfish_daemon::enroll_cli as e;
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr());
    match cmd {
        PrincipalCmd::Add {
            config,
            name,
            links,
            until,
            logins,
            gitlab_login,
            display,
            service,
            no_host_check,
            yes,
            expect_id,
        } => e::add(
            &Config::load(&config)?,
            &e::AddArgs {
                name,
                links,
                logins,
                gitlab_login,
                until,
                display,
                service,
                no_host_check,
                yes,
                expect_id,
            },
            &mut out,
            &mut err,
        ),
        PrincipalCmd::Lookup {
            config,
            host,
            login,
            workspace,
            filter,
        } => {
            // clap's `requires` does not hold `--filter` to `--workspace`
            // next to a positional login, so the rule is enforced here.
            if filter.is_some() && workspace.is_none() {
                anyhow::bail!("--filter lists members: it needs --workspace");
            }
            let cfg = Config::load(&config)?;
            let tf = &lanternfish_daemon::sync::rest_transport;
            match (login, workspace) {
                (Some(l), None) => e::lookup_login(&cfg, &host, &l, tf, &mut out, &mut err),
                (None, Some(w)) => {
                    e::lookup_members(&cfg, &host, &w, filter.as_deref(), tf, &mut out, &mut err)
                }
                _ => anyhow::bail!("give a login, or --workspace for Bitbucket Cloud"),
            }
        }
        PrincipalCmd::List { config, audit } => {
            e::list(&Config::load(&config)?, audit, &mut out, &mut err)
        }
        PrincipalCmd::Rotate {
            config,
            name,
            until,
        } => e::rotate(
            &Config::load(&config)?,
            &name,
            until.as_deref(),
            &mut e::ask_stdin,
            &mut out,
            &mut err,
        ),
        PrincipalCmd::Extend {
            config,
            name,
            all: _,
            until,
            shorten,
        } => e::extend(
            &Config::load(&config)?,
            name.as_deref(),
            &until,
            shorten,
            &mut err,
        ),
        PrincipalCmd::Revoke { config, name } => {
            e::revoke(&Config::load(&config)?, &name, &mut err)
        }
    }?;
    out.flush()?;
    Ok(())
}

/// Have glibc give freed buffers of 128 KiB and more back to the system. By
/// itself it raises that bound to as much as 32 MiB once such buffers were
/// freed, and then each thread that ran a large search keeps what it used.
fn give_memory_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[allow(unsafe_code)]
    // SAFETY: mallopt sets a number in the allocator, before any other
    // thread runs. A refusal (0) leaves the default: more memory is kept.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 << 10);
    }
}

fn main() -> anyhow::Result<()> {
    // The nav parse worker (docs/design/nav.md §5): this binary re-run by
    // the supervisor with a cleared environment, dispatched before the
    // argument parser, which never sees it (as `lanternfish __nav-worker`).
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "__nav-worker")
    {
        lanternfish_nav::worker::main();
    }
    match Cli::parse().cmd {
        Cmd::Run { config } => {
            give_memory_back();
            let c = Config::load_to_serve(&config)?;
            // The same check as `check-config`, before anything starts
            // (R46).
            c.check_startup_files()?;
            run::run(c)
        }
        Cmd::CheckConfig { config } => {
            let c = Config::load_to_serve(&config)?;
            c.check_startup_files()?;
            let (d, git) = lanternfish_daemon::preflight::check_environment(&c)?;
            // R160: which git, from where (`run` logs the same line).
            eprintln!("note: git_selected {}", git.describe());
            match lanternfish_daemon::preflight::check_disk(&c) {
                lanternfish_daemon::preflight::DiskVerdict::Ok => {}
                lanternfish_daemon::preflight::DiskVerdict::Warn(w) => eprintln!("warning: {w}"),
                lanternfish_daemon::preflight::DiskVerdict::Refuse(e) => anyhow::bail!("{e}"),
            }
            for w in c.warnings() {
                eprintln!("warning: {w}");
            }
            if let Some(w) = lanternfish_index::update::test_seams_warning("lanternfish-daemon") {
                eprintln!("WARNING: {w}");
            }
            if c.content_verify() == lanternfish_daemon::config::ContentVerifyMode::Off {
                eprintln!(
                    "note: index.content_verify = \"off\": document checksums are not checked \
                     on read and the scrub does not run; a corrupt index byte can give a wrong \
                     answer marked complete"
                );
            }
            if d == lanternfish_daemon::preflight::DataDir::WillCreate {
                eprintln!(
                    "note: data_dir {} does not exist; run creates it with mode 0700",
                    c.data_dir.display()
                );
            }
            println!("ok");
            Ok(())
        }
        Cmd::Estimate {
            config,
            inventory,
            facts,
            perm_size,
            host,
            json,
            top,
            manifest,
        } => {
            let c = Config::load_without_secrets(&config)?;
            let inventory = std::fs::read(&inventory)
                .map_err(|e| anyhow::anyhow!("reading inventory {}: {e}", inventory.display()))?;
            let facts = match &facts {
                Some(p) => Some(
                    std::fs::read_to_string(p)
                        .map_err(|e| anyhow::anyhow!("reading facts {}: {e}", p.display()))?,
                ),
                None => None,
            };
            let perm_size = match &perm_size {
                Some(p) => Some(
                    std::fs::read(p)
                        .map_err(|e| anyhow::anyhow!("reading perm-size {}: {e}", p.display()))?,
                ),
                None => None,
            };
            let mut r =
                lanternfish_daemon::estimate::estimate(&lanternfish_daemon::estimate::Inputs {
                    config: &c,
                    host: host.as_deref(),
                    inventory: &inventory,
                    facts: facts.as_deref(),
                    perm_size: perm_size.as_deref(),
                    now: lanternfish_scm::model::UnixMillis::now(),
                    top,
                })?;
            if let Some(p) = &manifest {
                let m = lanternfish_core::Manifest::load(p)
                    .map_err(|e| anyhow::anyhow!("reading manifest {}: {e}", p.display()))?;
                r.content = Some(lanternfish_daemon::estimate::mirror_content(
                    &m,
                    &c.content_rules()?,
                )?);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print!("{}", r.text());
            }
            Ok(())
        }
        Cmd::Healthcheck { config } => {
            let c = Config::load(&config)?;
            let ops = c.ops.as_ref().ok_or_else(|| {
                anyhow::anyhow!("healthcheck needs an [ops] listener in the config")
            })?;
            let addr = lanternfish_daemon::ops::probe_addr(ops.listen)?;
            let tls = match (ops.transport, &c.serve.tls) {
                (lanternfish_daemon::config::Transport::Tls, Some(t)) => {
                    Some(lanternfish_daemon::tls::pinned_client_config(t)?)
                }
                _ => None,
            };
            lanternfish_daemon::ops::probe_healthz_with(
                addr,
                std::time::Duration::from_secs(2),
                tls,
            )?;
            println!("ok");
            Ok(())
        }
        Cmd::RemoveIdpLink {
            config,
            principal,
            host,
            account,
        } => {
            let cfg = Config::load(&config)?;
            let removed =
                lanternfish_daemon::identity::remove_idp_link(&cfg, principal, &host, &account)?;
            println!(
                "{}",
                serde_json::json!({ "retired": true, "removed": removed })
            );
            Ok(())
        }
        Cmd::Backup { config, out } => {
            let c = Config::load(&config)?;
            let v = lanternfish_daemon::restore::backup(&c, &out)?;
            println!("{v}");
            Ok(())
        }
        // `restore`, `reset-clock-mark` and `unquarantine` run with the
        // service stopped and read no secret; under systemd the secrets
        // are credential paths that exist only while the service runs.
        Cmd::Restore { config, from } => {
            let c = Config::load_without_secrets(&config)?;
            let v = lanternfish_daemon::restore::restore(&c, &from)?;
            println!("{v}");
            Ok(())
        }
        Cmd::ResetClockMark { config } => {
            let c = Config::load_without_secrets(&config)?;
            let v = lanternfish_daemon::restore::reset_clock_mark(&c)?;
            println!("{v}");
            Ok(())
        }
        Cmd::Unquarantine {
            config,
            delete_mirror,
            repo,
        } => {
            // One line on refusal, nothing else (every refusal changes
            // nothing; the message says so where a step had run).
            let r = Config::load_without_secrets(&config).and_then(|c| {
                lanternfish_daemon::unquarantine::unquarantine(
                    &c,
                    &lanternfish_daemon::unquarantine::Request {
                        repo,
                        delete_mirror,
                    },
                    lanternfish_scm::model::UnixMillis::now(),
                )
            });
            match r {
                Ok(v) => {
                    println!("{v}");
                    Ok(())
                }
                Err(e) => {
                    eprintln!("error: {e:#}");
                    std::process::exit(1);
                }
            }
        }
        Cmd::Openapi { config } => {
            // Parse only (R43): no `validate()`, so no secret, CA, token
            // or policy file is read and no environment is resolved.
            let text = std::fs::read_to_string(&config)
                .map_err(|e| anyhow::anyhow!("reading config {}: {e}", config.display()))?;
            let c = Config::parse(&text)
                .map_err(|e| anyhow::anyhow!("config {}: {e}", config.display()))?;
            let doc = run::openapi_document(&c)?;
            let mut out = std::io::stdout().lock();
            out.write_all(doc.as_bytes())?;
            out.flush()?;
            Ok(())
        }
        Cmd::TokenHash => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            let t = s
                .strip_suffix("\r\n")
                .or_else(|| s.strip_suffix('\n'))
                .unwrap_or(&s);
            anyhow::ensure!(!t.is_empty(), "empty token on stdin");
            println!("{}", lanternfish_server::principal::token_hash_hex(t));
            Ok(())
        }
        Cmd::ImportSourcebot {
            input,
            out,
            answers,
            data_dir,
            secrets_dir,
        } => {
            let o =
                lanternfish_daemon::sbimport::command(&lanternfish_daemon::sbimport::Command {
                    input,
                    out,
                    answers,
                    data_dir,
                    secrets_dir,
                })?;
            let mut stdout = std::io::stdout().lock();
            for l in &o.lines {
                writeln!(stdout, "{l}")?;
            }
            stdout.flush()?;
            if o.code != 0 {
                // Written with gaps (design sb-import.md §2.1): every file is
                // written and synced, stdout flushed.
                std::process::exit(o.code);
            }
            Ok(())
        }
        Cmd::Quickstart { cmd } => lanternfish_daemon::quickstart::main(cmd),
        Cmd::Principal { cmd } => principal_cmd(cmd),
        Cmd::RotateEnrollmentKey { config } => {
            let c = Config::load(&config)?;
            lanternfish_daemon::enroll_cli::rotate_enrollment_key(&c, &mut std::io::stderr())
        }
    }
}

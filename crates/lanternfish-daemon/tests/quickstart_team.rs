//! R124 slice 3: `quickstart.sh up --team` (design `team-eval.md` §2.1,
//! smoke steps 1, 2 and 7), for the parts that live in the script. As in
//! `quickstart_ux.rs`, functions are cut out of the script and run under
//! bash with `docker` and the lookups stubbed. No Docker, no network.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use lanternfish_daemon::config::{LogFormat, LogLevel};
use lanternfish_daemon::log;
use serde_json::{Value, json};

fn root() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

fn script() -> String {
    std::fs::read_to_string(root().join("ops/quickstart/quickstart.sh")).unwrap()
}

/// One shell function of `quickstart.sh`, from `name() {` to its lone `}`.
fn func(name: &str) -> String {
    let s = script();
    let start = s
        .find(&format!("\n{name}() {{"))
        .unwrap_or_else(|| panic!("quickstart.sh defines {name}"))
        + 1;
    let len = s[start..]
        .find("\n}\n")
        .unwrap_or_else(|| panic!("{name} ends with a lone }}"))
        + 3;
    s[start..start + len].to_string()
}

struct Run {
    ok: bool,
    out: String,
    err: String,
}

/// Runs `body` under bash after the named functions and a prelude (the
/// prelude comes after the functions, so it can stub them).
fn bash(funcs: &[&str], prelude: &str, body: &str) -> Run {
    let defs: String = funcs.iter().map(|f| func(f)).collect::<Vec<_>>().join("\n");
    let text = format!(
        "set -euo pipefail\numask 077\nexport LC_ALL=C\n\
         die() {{ printf 'quickstart.sh: %s\\n' \"$*\" >&2; exit 1; }}\n\
         say() {{ printf '%s\\n' \"$*\"; }}\nME=quickstart.sh\n{defs}\n{prelude}\n{body}\n"
    );
    let out = Command::new("bash").arg("-c").arg(text).output().unwrap();
    Run {
        ok: out.status.success(),
        out: String::from_utf8_lossy(&out.stdout).into_owned(),
        err: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn qs(args: &[&str]) -> std::process::Output {
    Command::new("/bin/bash")
        .arg(root().join("ops/quickstart/quickstart.sh"))
        .args(args)
        .env("HOME", "/nonexistent")
        .output()
        .unwrap()
}

fn token_file(d: &Path) -> String {
    let f = d.join("gl.token");
    std::fs::write(&f, "glpat-secret\n").unwrap();
    f.to_string_lossy().into_owned()
}

/// Smoke step 7 and design §2.1: `--team` without `--name`, or with
/// `--repos`, `--url` or `--url-file`, is refused before anything runs;
/// so is a team without a host, a bad name, and the team-only flags
/// without `--team`.
#[test]
fn team_without_name_or_with_repos_or_urls_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let tf = token_file(d.path());
    let repos = d.path().to_string_lossy().into_owned();
    let gl = [
        "--gitlab",
        "https://gitlab.corp.example",
        "--sync-token-file",
        &tf,
    ];
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["up", "--team"], "--name"),
        ([&["up", "--team"][..], &gl].concat(), "--name"),
        (
            [
                &["up", "--team", "--name", "a.example", "--repos", &repos][..],
                &gl,
            ]
            .concat(),
            "--repos",
        ),
        (
            [
                &[
                    "up",
                    "--team",
                    "--name",
                    "a.example",
                    "--url",
                    "https://x.example/r",
                ][..],
                &gl,
            ]
            .concat(),
            "--url",
        ),
        (
            vec!["up", "--team", "--name", "a.example"],
            "a permission-aware host",
        ),
        (
            [&["up", "--team", "--name", "A.Example"][..], &gl].concat(),
            "--name",
        ),
        (
            vec![
                "up",
                "--team",
                "--name",
                "a.example",
                "--gitlab",
                "https://g.example",
            ],
            "--sync-token-file",
        ),
        (
            vec![
                "up",
                "--team",
                "--name",
                "a.example",
                "--sync-token-file",
                &tf,
            ],
            "--gitlab",
        ),
        (
            [
                &["up", "--team", "--name", "a.example", "--publish", "::"][..],
                &gl,
            ]
            .concat(),
            "--publish",
        ),
        (
            [
                &[
                    "up",
                    "--team",
                    "--name",
                    "a.example",
                    "--trial-ends",
                    "soon",
                ][..],
                &gl,
            ]
            .concat(),
            "--trial-ends",
        ),
        (
            vec!["up", "--repos", &repos, "--name", "a.example"],
            "--team",
        ),
        (
            vec![
                "up",
                "--url",
                "https://x.example/r",
                "--gitlab",
                "https://g",
            ],
            "--team",
        ),
    ];
    for (args, want) in cases {
        let o = qs(&args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains(want), "{args:?}: want {want}: {err}");
        assert!(!err.contains("glpat-secret"), "{err}");
    }
}

fn publish(prelude: &str, name: &str, given: &str) -> Run {
    bash(
        &["ipv4_ok", "team_publish"],
        prelude,
        &format!(
            "NAME='{name}' PUBLISH='{given}'\nteam_publish\nprintf 'PUBLISH=%s\\n' \"$PUBLISH\""
        ),
    )
}

const LOCAL: &str = "local_addrs() { printf '127.0.0.1\\n10.0.0.5\\n192.168.1.9\\n'; }\n";

/// UX #10, design §2.1: `--publish` defaults to the one local address
/// `--name` resolves to; none or several are refused; it is never
/// defaulted to a wildcard, and an explicit `0.0.0.0` is accepted.
#[test]
fn publish_defaults_to_the_one_local_address_of_the_name() {
    let res = |ips: &str| format!("{LOCAL}resolve_name() {{ printf '{ips}'; }}\n");
    let r = publish(&res("10.0.0.5\\n"), "search.corp.example", "");
    assert!(r.ok, "{}", r.err);
    assert!(r.out.contains("PUBLISH=10.0.0.5"), "{}", r.out);
    // Also a remote address: only the local one is taken.
    let r = publish(&res("203.0.113.7\\n10.0.0.5\\n"), "search.corp.example", "");
    assert!(r.out.contains("PUBLISH=10.0.0.5"), "{} {}", r.out, r.err);
    // An IPv4 name is its own address.
    let r = publish(&res(""), "192.168.1.9", "");
    assert!(r.out.contains("PUBLISH=192.168.1.9"), "{} {}", r.out, r.err);
    for (ips, name, want) in [
        (
            "",
            "search.corp.example",
            "resolves to no address of this machine",
        ),
        (
            "203.0.113.7\\n",
            "search.corp.example",
            "resolves to no address of this machine",
        ),
        (
            "10.0.0.5\\n192.168.1.9\\n",
            "search.corp.example",
            "several",
        ),
        ("", "203.0.113.7", "resolves to no address of this machine"),
        (
            "0.0.0.0\\n",
            "search.corp.example",
            "resolves to no address of this machine",
        ),
    ] {
        let r = publish(&res(ips), name, "");
        assert!(!r.ok, "{ips} {name}: {}", r.out);
        assert!(r.err.contains(want), "{ips}: {want}: {}", r.err);
        assert!(r.err.contains("--publish"), "{}", r.err);
    }
    // Explicit: kept when it is an IPv4 address, the wildcard included.
    for given in ["0.0.0.0", "10.0.0.5"] {
        let r = publish(&res(""), "search.corp.example", given);
        assert!(
            r.ok && r.out.contains(&format!("PUBLISH={given}")),
            "{}",
            r.err
        );
    }
    let r = publish(&res(""), "search.corp.example", "10.0.0");
    assert!(!r.ok);
}

/// The operator's files reach the one-shot on stdin, framed as
/// `quickstart init --team-input -` reads them; nothing in argv.
#[test]
fn team_input_frames_the_operators_files() {
    let d = tempfile::tempdir().unwrap();
    let gl = d.path().join("gl.token");
    std::fs::write(&gl, "glpat-secret\n").unwrap();
    let ca = d.path().join("ca.pem");
    std::fs::write(
        &ca,
        "-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    let r = bash(
        &["team_input"],
        "",
        &format!(
            "SYNC_TOKEN_FILE='{}' CA_FILE='{}' BBC_PERMS_FILE='' BBC_INV_FILE='' HOST_FILE='' HOST_SECRETS=()\nteam_input",
            gl.display(),
            ca.display()
        ),
    );
    assert!(r.ok, "{}", r.err);
    let files = lanternfish_daemon::quickstart::read_team_input(&mut r.out.as_bytes()).unwrap();
    // Byte-exact: init trims a credential itself.
    assert_eq!(files["gitlab.token"], b"glpat-secret\n");
    assert!(files["gitlab-ca.pem"].starts_with(b"-----BEGIN CERTIFICATE-----"));
    assert_eq!(files.len(), 2);

    // Host secrets go under their own base name.
    let s = d.path().join("gitea.token");
    std::fs::write(&s, "gt\n").unwrap();
    let h = d.path().join("hosts.toml");
    std::fs::write(&h, "[[host]]\nid = \"gt\"\n").unwrap();
    let r = bash(
        &["team_input"],
        "",
        &format!(
            "SYNC_TOKEN_FILE='' CA_FILE='' BBC_PERMS_FILE='' BBC_INV_FILE='' HOST_FILE='{}' HOST_SECRETS=('{}')\nteam_input",
            h.display(),
            s.display()
        ),
    );
    assert!(r.ok, "{}", r.err);
    let files = lanternfish_daemon::quickstart::read_team_input(&mut r.out.as_bytes()).unwrap();
    assert_eq!(files["gitea.token"], b"gt\n");
    assert!(files["hosts.toml"].starts_with(b"[[host]]"));

    // An unreadable file is refused by flag, never shown.
    let r = bash(
        &["team_input"],
        "",
        "SYNC_TOKEN_FILE='/nonexistent/gl.token' CA_FILE='' BBC_PERMS_FILE='' BBC_INV_FILE='' HOST_FILE='' HOST_SECRETS=()\nteam_input",
    );
    assert!(!r.ok && r.err.contains("--sync-token-file"), "{}", r.err);
}

/// `quickstart.sh principal …` runs the daemon's own CLI in the running
/// container with `exec -T` (no TTY: stdout carries the bundle line only,
/// stderr the notes; exec output never reaches the container log).
#[test]
fn principal_runs_the_daemon_cli_in_the_container() {
    let r = bash(
        &["cmd_principal"],
        "load_state() { TEAM=1; }\nsetup_compose() { :; }\nrunning() { return 0; }\n\
         dc() { printf 'dc:'; printf ' %s' \"$@\"; printf '\\n'; }\n",
        "cmd_principal add jane --link gitlab=17 --no-host-check",
    );
    assert!(r.ok, "{}", r.err);
    assert_eq!(
        r.out.trim(),
        "dc: exec -T lanternfish lanternfish-daemon principal add --config /etc/lanternfish/lanternfish.toml jane --link gitlab=17 --no-host-check"
    );
    for (pre, want) in [
        (
            "load_state() { TEAM=0; }\nrunning() { return 0; }\n",
            "--team",
        ),
        (
            "load_state() { TEAM=1; }\nrunning() { return 1; }\n",
            "not running",
        ),
    ] {
        let r = bash(
            &["cmd_principal"],
            &format!("{pre}setup_compose() {{ :; }}\ndc() {{ :; }}\n"),
            "cmd_principal list",
        );
        assert!(!r.ok && r.err.contains(want), "{want}: {}", r.err);
    }
    let r = bash(
        &["cmd_principal"],
        "load_state() { TEAM=1; }\nsetup_compose() { :; }\nrunning() { return 0; }\ndc() { :; }\n",
        "cmd_principal",
    );
    assert!(!r.ok && r.err.contains("add"), "{}", r.err);
}

/// The team banner prints no token (there is none), the https URL, the
/// fingerprint, how to enroll (the operator too), and the member's
/// `lfrg setup` and agent lines (design §2.2).
#[test]
fn team_banner_names_the_next_steps_and_prints_no_token() {
    let r = bash(
        &["team_banner"],
        "NAME=search.corp.example PORT=8443 PUBLISH=10.0.0.5 PIN=sha256/abcd TRIAL=2027-01-15\n\
         HOSTS='gitlab'\nguide() { printf 'docs/operator-guide.md'; }\n",
        "team_banner",
    );
    assert!(r.ok, "{}", r.err);
    for want in [
        "https://search.corp.example:8443/",
        "10.0.0.5:8443",
        "sha256/abcd",
        "2027-01-15",
        "quickstart.sh principal add me --login gitlab=<your login>",
        "lfrg setup -",
        "claude mcp add lanternfish -- lfrg mcp",
        "NODE_TLS_REJECT_UNAUTHORIZED",
        "§4.1.1",
    ] {
        assert!(r.out.contains(want), "{want}: {}", r.out);
    }
    assert!(!r.out.contains("Bearer"), "{}", r.out);
    assert!(!r.out.contains("sign in:  paste this token"), "{}", r.out);
}

/// The kept `up` arguments carry the team settings (no secret, no token
/// file path), and every other command reads them back.
#[test]
fn team_state_round_trips() {
    let d = tempfile::tempdir().unwrap();
    let r = bash(
        &[
            "save_state",
            "load_state",
            "check_args",
            "check_team",
            "ipv4_ok",
            "valid_name",
        ],
        &format!("STATE='{}'\n", d.path().join("st").display()),
        "IMAGE=lanternfish/daemon:0.1.0 PORT=8443 REPOS='' RUID='' RGID='' MEMORY=4g FLOOR=5 URLS=()\n\
         TEAM=1 NAME=search.corp.example PUBLISH=10.0.0.5 GITLAB=https://gitlab.corp.example BBC_WS=''\n\
         save_state\n\
         TEAM=0 NAME='' PUBLISH='' GITLAB=''\n\
         load_state\n\
         printf '%s|%s|%s|%s\\n' \"$TEAM\" \"$NAME\" \"$PUBLISH\" \"$GITLAB\"",
    );
    assert!(r.ok, "{}", r.err);
    assert!(
        r.out
            .contains("1|search.corp.example|10.0.0.5|https://gitlab.corp.example"),
        "{}",
        r.out
    );
    let kept = std::fs::read_to_string(d.path().join("st/args")).unwrap();
    assert!(!kept.contains("token"), "{kept}");
}

/// `token` and `rotate-token` have nothing to print in team mode: there
/// is no shared token. They say what to use instead.
#[test]
fn token_commands_point_to_principal_rotate_in_team_mode() {
    for f in ["cmd_token", "cmd_rotate_token"] {
        let r = bash(
            &[f],
            "load_state() { TEAM=1; }\npreflight_docker() { :; }\nsetup_compose() { :; }\n",
            f,
        );
        assert!(
            !r.ok && r.err.contains("principal rotate"),
            "{f}: {}",
            r.err
        );
    }
}

/// Review M-1: the banner tells the member to paste the whole line.
#[test]
fn team_banner_says_paste_the_whole_line() {
    let r = bash(
        &["team_banner"],
        "NAME=search.corp.example PORT=8443 PUBLISH=10.0.0.5 PIN=sha256/abcd TRIAL=2027-01-15\n\
         HOSTS='gitlab'\nguide() { printf 'docs/operator-guide.md'; }\n",
        "team_banner",
    );
    assert!(r.ok, "{}", r.err);
    assert!(r.out.contains("whole line"), "{}", r.out);
}

/// Review LOW-1: a refused `up --team` keeps the earlier arguments, so a
/// later `start` or `status` does not use the refused NAME or PUBLISH.
#[test]
fn refused_up_keeps_the_earlier_arguments() {
    let d = tempfile::tempdir().unwrap();
    let st = d.path().join("st");
    let stubs = format!(
        "STATE='{}'\n\
         parse_up() {{ IMAGE=img PORT=8443 REPOS='' RUID='' RGID='' MEMORY=4g FLOOR=5 URLS=(); \
           TEAM=1 NAME=new.example PUBLISH=0.0.0.0 GITLAB=https://g.example BBC_WS=''; }}\n\
         preflight_docker() {{ :; }}\nnote_image() {{ :; }}\nteam_publish() {{ :; }}\n\
         compose_override_ok() {{ :; }}\n\
         setup_compose() {{ :; }}\npreflight_port() {{ :; }}\npreflight_disk() {{ :; }}\n\
         check_config() {{ :; }}\nbring_up() {{ :; }}\nteam_read_summary() {{ :; }}\nteam_banner() {{ :; }}\n\
         wait_hosts() {{ :; }}\nhosts_status() {{ :; }}\n",
        st.display()
    );
    let old = "image=img\nport=8443\nrepos=\nuid=\ngid=\nmemory=4g\ndisk_floor_gb=5\nteam=1\n\
               name=old.example\npublish=10.0.0.5\ngitlab=https://g.example\nbbc_workspace=\n";
    // generate refuses: the kept arguments are the old ones.
    std::fs::create_dir_all(&st).unwrap();
    std::fs::write(st.join("args"), old).unwrap();
    let r = bash(
        &["save_state", "cmd_up"],
        &format!("{stubs}generate() {{ die 'init refused'; }}\n"),
        "cmd_up",
    );
    assert!(!r.ok && r.err.contains("init refused"), "{}", r.err);
    assert_eq!(std::fs::read_to_string(st.join("args")).unwrap(), old);
    // generate succeeds: the new ones are kept.
    let r = bash(
        &["save_state", "cmd_up"],
        &format!("{stubs}generate() {{ [[ -d \"$STATE\" ]] || die 'no state dir'; }}\n"),
        "cmd_up",
    );
    assert!(r.ok, "{}", r.err);
    let kept = std::fs::read_to_string(st.join("args")).unwrap();
    assert!(
        kept.contains("name=new.example") && kept.contains("publish=0.0.0.0"),
        "{kept}"
    );
    assert!(!st.join("args.prev").exists());
    // A first up that is refused keeps its own arguments (destroy and
    // status need them to find the project's files), and leaves no copy.
    let st2 = d.path().join("st2");
    let r = bash(
        &["save_state", "cmd_up"],
        &format!(
            "{}generate() {{ [[ -d \"$STATE\" ]] || die 'no state dir'; die 'init refused'; }}\n",
            stubs.replace(&st.display().to_string(), &st2.display().to_string())
        ),
        "cmd_up",
    );
    assert!(r.err.contains("init refused"), "{}", r.err);
    assert!(
        std::fs::read_to_string(st2.join("args"))
            .unwrap()
            .contains("name=new.example")
    );
    assert!(!st2.join("args.prev").exists());
}

/// Review LOW-9: `compose.team.yaml`'s `ports: !override` needs Docker
/// Compose 2.24.4 or later; team mode checks the version.
#[test]
fn team_mode_checks_the_compose_version() {
    let run = |v: &str| {
        bash(
            &["compose_override_ok", "compose_at_least", "compose_shown"],
            &format!("docker() {{ printf '%s\\n' '{v}'; }}\n"),
            "compose_override_ok && echo OK",
        )
    };
    for ok in [
        "2.24.4",
        "v2.24.4",
        "2.29.1-desktop.1",
        "5.0.2",
        "v2.30.0",
        "3.0.0",
    ] {
        let r = run(ok);
        assert!(r.ok && r.out.contains("OK"), "{ok}: {}", r.err);
    }
    for bad in ["2.24.3", "v2.20.2", "1.29.2", "garbage", ""] {
        let r = run(bad);
        assert!(
            !r.ok && r.err.contains("2.24.4"),
            "{bad}: {} {}",
            r.out,
            r.err
        );
    }
}

/// Nit: an explicit `--port` is kept in team mode, even 8765 (only the
/// default moves to 8443); `--name 0.0.0.0` is refused.
#[test]
fn team_keeps_an_explicit_port_and_refuses_the_wildcard_name() {
    let d = tempfile::tempdir().unwrap();
    let tf = token_file(d.path());
    let run = |extra: &str| {
        bash(
            &[
                "parse_up",
                "parse_team",
                "valid_name",
                "ipv4_ok",
                "check_args",
                "check_team",
            ],
            "IMAGE='' PORT=8765 REPOS='' MEMORY=4g FLOOR=5 RUID='' RGID='' URLS=()\n\
             TEAM=0 NAME='' PUBLISH='' GITLAB='' BBC_WS='' TRIAL='' ROTATE_CERT=0\n\
             SYNC_TOKEN_FILE='' CA_FILE='' BBC_PERMS_FILE='' BBC_INV_FILE='' HOST_FILE='' HOST_SECRETS=()\n\
             PORT_GIVEN=0\ndefault_image() { printf 'img'; }\nusage() { exit 2; }\n",
            &format!(
                "parse_up --team --gitlab https://g.example --sync-token-file '{tf}' {extra}\nprintf 'PORT=%s\\n' \"$PORT\""
            ),
        )
    };
    let r = run("--name a.example --port 8765");
    assert!(r.ok && r.out.contains("PORT=8765"), "{} {}", r.out, r.err);
    let r = run("--name a.example");
    assert!(r.ok && r.out.contains("PORT=8443"), "{} {}", r.out, r.err);
    let r = run("--name a.example --port 9000");
    assert!(r.ok && r.out.contains("PORT=9000"), "{} {}", r.out, r.err);
    let r = run("--name 0.0.0.0");
    assert!(!r.ok && r.err.contains("--name"), "{} {}", r.out, r.err);
}

// ---- R124 operator UX ----------------------------------------------------

/// A1: `principal lookup` passes through to the daemon's CLI (a Bitbucket
/// Cloud uuid is found with it); an unknown subcommand is still refused.
#[test]
fn principal_passes_lookup_through() {
    let pre = "load_state() { TEAM=1; }\nsetup_compose() { :; }\nrunning() { return 0; }\n\
               dc() { printf 'dc:'; printf ' %s' \"$@\"; printf '\\n'; }\n";
    let r = bash(
        &["cmd_principal"],
        pre,
        "cmd_principal lookup bbc --workspace acme --filter jane",
    );
    assert!(r.ok, "{}", r.err);
    assert_eq!(
        r.out.trim(),
        "dc: exec -T lanternfish lanternfish-daemon principal lookup --config /etc/lanternfish/lanternfish.toml bbc --workspace acme --filter jane"
    );
    let r = bash(&["cmd_principal"], pre, "cmd_principal delete jane");
    assert!(!r.ok && r.err.contains("lookup"), "{}", r.err);
}

/// A2: the banner teaches the host-checked `principal add` (by login,
/// confirmed with the host), and the Bitbucket Cloud uuid lookup when
/// there is a Bitbucket host; not `--link … --no-host-check`.
#[test]
fn team_banner_teaches_the_host_checked_add() {
    let r = bash(
        &["team_banner"],
        "NAME=search.corp.example PORT=8443 PUBLISH=10.0.0.5 PIN=sha256/abcd TRIAL=2027-01-15\n\
         HOSTS='gitlab, bbc' BBC_WS=acme\nguide() { printf 'docs/operator-guide.md'; }\n",
        "team_banner",
    );
    assert!(r.ok, "{}", r.err);
    for want in [
        "quickstart.sh principal add me --login gitlab=<your login>",
        "quickstart.sh principal lookup bbc --workspace acme --filter",
        "--link bbc=<uuid>",
        "confirm",
    ] {
        assert!(r.out.contains(want), "{want}: {}", r.out);
    }
    assert!(!r.out.contains("--no-host-check"), "{}", r.out);
}

/// One sync line as the daemon renders it: `engine::warn`/`info` put the
/// host first, then the event's own fields (review round 1 M2: built with
/// `log::render`, never written by hand).
fn sync_line(
    secs: u64,
    level: LogLevel,
    event: &str,
    host: &str,
    fields: &[(&str, Value)],
) -> String {
    let mut f = vec![("host", Value::from(host))];
    f.extend(fields.iter().cloned());
    log::render(
        LogFormat::Json,
        UNIX_EPOCH + Duration::from_secs(1_797_069_600 + secs),
        level,
        "sync",
        event,
        &f,
    )
}

/// The fields `bbc::credential_checks` logs for one identity's check
/// (warn unless accepted without warnings).
fn bbc_check(secs: u64, role: &str, accepted: bool) -> String {
    bbc_check_warning(secs, role, accepted, &[])
}

fn bbc_check_warning(secs: u64, role: &str, accepted: bool, warnings: &[&str]) -> String {
    sync_line(
        secs,
        if accepted && warnings.is_empty() {
            LogLevel::Info
        } else {
            LogLevel::Warn
        },
        "bbc_credential_check",
        "bbc",
        &[
            ("identity_role", Value::from(role)),
            ("accepted", Value::from(accepted)),
            ("days_left", Value::Null),
            ("warnings", json!(warnings)),
            (
                "rejections",
                if accepted {
                    json!([])
                } else {
                    json!(["expired"])
                },
            ),
        ],
    )
}

/// The fields `gitlab`'s credential check logs.
fn gitlab_check(secs: u64, accepted: Option<bool>, reason: Option<&str>) -> String {
    sync_line(
        secs,
        if accepted == Some(true) {
            LogLevel::Info
        } else {
            LogLevel::Warn
        },
        "gitlab_credential_check",
        "gitlab",
        &[
            ("accepted", Value::from(accepted)),
            ("days_left", Value::Null),
            ("warnings", json!([])),
            ("rejections", json!([])),
            ("reason", Value::from(reason)),
        ],
    )
}

fn sync_log() -> String {
    [
        log::render(
            LogFormat::Json,
            UNIX_EPOCH + Duration::from_secs(1_797_069_600),
            LogLevel::Info,
            "serve",
            "listening",
            &[("listener", Value::from("query"))],
        ),
        gitlab_check(1, Some(false), Some("transient")),
        sync_line(
            2,
            LogLevel::Warn,
            "inventory_failed",
            "gitlab",
            &[(
                "error",
                Value::from("GET /api/v4/projects: host not found <script>"),
            )],
        ),
        bbc_check(3, "perms", true),
    ]
    .map(|l| l + "\n")
    .concat()
}

/// `host_problems` of `log` (stdin).
fn problems(log: &str) -> Run {
    bash(
        &["host_problems", "safe"],
        "",
        &format!(
            "printf '%s' '{}' | host_problems",
            log.replace('\'', "'\\''")
        ),
    )
}

/// A8: host failures the daemon logged are surfaced (event name, class,
/// time; never the error text, which may hold host bytes).
#[test]
fn host_problems_are_read_from_the_log() {
    let r = problems(&sync_log());
    assert!(r.ok, "{}", r.err);
    assert_eq!(
        r.out, "gitlab\t-\tinventory_failed\t-\t2026-12-12T10:00:02Z\n",
        "latest per host"
    );
    let r = problems(&(gitlab_check(9, None, Some("transient")) + "\n"));
    assert_eq!(
        r.out, "gitlab\t-\tgitlab_credential_check\ttransient\t2026-12-12T10:00:09Z\n",
        "{}",
        r.err
    );
}

/// Review round 1 M2: a Bitbucket Cloud identity the host refused is
/// reported, per credential role, and only that role's accepted check
/// clears it. The lines are the daemon's own (`log::render`, the fields
/// `bbc::credential_checks` logs).
#[test]
fn bbc_credential_problems_are_reported_and_cleared_per_role() {
    let mut log = [
        bbc_check(1, "perms", false),
        // Accepted with a warning (the daemon logs it at warn): the token
        // works, so it is no problem, and it clears only its own role.
        bbc_check_warning(2, "inventory", true, &["expiry unknown"]),
        gitlab_check(3, Some(false), Some("credential_rejected")),
        gitlab_check(4, Some(true), None),
    ]
    .map(|l| l + "\n")
    .concat();
    let r = problems(&log);
    assert!(r.ok, "{}", r.err);
    assert_eq!(
        r.out, "bbc\tperms\tbbc_credential_check\tcredential_rejected\t2026-12-12T10:00:01Z\n",
        "the inventory check does not clear the perms token's problem"
    );
    log.push_str(&(bbc_check(5, "perms", true) + "\n"));
    let r = problems(&log);
    assert!(r.ok, "{}", r.err);
    assert_eq!(r.out, "", "the perms token's accepted check clears it");
}

/// Review round 1 L6: a log that is not JSON (`log.format = "text"`) is
/// not read as "no problem": `host_problems` says it cannot tell, and
/// `status` says so.
#[test]
fn a_text_log_cannot_tell_rather_than_no_problem() {
    let text = log::render(
        LogFormat::Text,
        UNIX_EPOCH + Duration::from_secs(1_797_069_600),
        LogLevel::Warn,
        "sync",
        "inventory_failed",
        &[("host", Value::from("gitlab")), ("error", Value::from("x"))],
    ) + "\n";
    let r = problems(&text);
    assert!(r.ok, "{}", r.err);
    assert_eq!(r.out, "?\n", "{}", r.err);
    let d = tempfile::tempdir().unwrap();
    let log = text.replace('\'', "'\\''");
    let r = bash(
        &["cmd_status", "host_problems", "hosts_status", "safe"],
        &format!(
            "STATE='{}'\nPROJECT=p\nload_state() {{ TEAM=1; NAME=a.example; PORT=8443; PUBLISH=10.0.0.5; IMAGE=i; REPOS=''; URLS=(); }}\n\
             setup_compose() {{ :; }}\nguide() {{ printf 'guide'; }}\ncontainer() {{ printf c1; }}\n\
             dc() {{ if [[ $1 == logs ]]; then printf '%s' '{log}'; fi; }}\n",
            d.path().display()
        ),
        "cmd_status",
    );
    assert!(r.ok, "{}", r.err);
    assert!(r.out.contains("hosts:    cannot tell"), "{}", r.out);
    assert!(!r.out.contains("no host problem"), "{}", r.out);
}

/// A8: `status` in team mode says when a host failed (and that it is in
/// `logs`), and says so when no host problem was logged.
#[test]
fn status_surfaces_host_problems() {
    let d = tempfile::tempdir().unwrap();
    let pre = format!(
        "STATE='{}'\nPROJECT=p\nload_state() {{ TEAM=1; NAME=a.example; PORT=8443; PUBLISH=10.0.0.5; IMAGE=i; REPOS=''; URLS=(); }}\n\
         setup_compose() {{ :; }}\nguide() {{ printf 'guide'; }}\ncontainer() {{ printf c1; }}\n",
        d.path().display()
    );
    let log = sync_log().replace('\'', "'\\''");
    let r = bash(
        &["cmd_status", "host_problems", "hosts_status", "safe"],
        &format!("{pre}dc() {{ if [[ $1 == logs ]]; then printf '%s' '{log}'; fi; }}\n"),
        "cmd_status",
    );
    assert!(r.ok, "{}", r.err);
    assert!(
        r.out
            .contains("  gitlab: inventory_failed at 2026-12-12T10:00:02Z\n")
            && r.out.contains("quickstart.sh logs"),
        "{}",
        r.out
    );
    assert!(!r.out.contains("<script>"), "{}", r.out);
    let r = bash(
        &["cmd_status", "host_problems", "hosts_status", "safe"],
        &format!("{pre}dc() {{ :; }}\n"),
        "cmd_status",
    );
    assert!(r.ok, "{}", r.err);
    assert!(r.out.contains("no host problem logged"), "{}", r.out);
}

/// P11: `status` does not repeat `certificate: new` from the first `up`.
#[test]
fn status_does_not_say_the_certificate_is_new_forever() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("init.out"),
        format!(
            "configured: team evaluation at https://a.example:8443; hosts: gitlab; trial ends 2027-01-15; certificate: new sha256/{}\n",
            "a".repeat(64)
        ),
    )
    .unwrap();
    let r = bash(
        &["cmd_status", "host_problems", "hosts_status", "safe"],
        &format!(
            "STATE='{}'\nPROJECT=p\nload_state() {{ TEAM=1; NAME=a.example; PORT=8443; PUBLISH=10.0.0.5; IMAGE=i; REPOS=''; URLS=(); }}\n\
             setup_compose() {{ :; }}\nguide() {{ printf 'guide'; }}\ndc() {{ :; }}\ncontainer() {{ :; }}\n",
            d.path().display()
        ),
        "cmd_status",
    );
    assert!(r.ok, "{}", r.err);
    assert!(
        r.out
            .contains(&format!("certificate: sha256/{}", "a".repeat(64))),
        "{}",
        r.out
    );
    assert!(!r.out.contains("certificate: new"), "{}", r.out);
}

/// P7: `destroy` of a team quick start does not claim it removed lfrg's
/// token file (team mode never writes one).
#[test]
fn destroy_in_team_mode_does_not_claim_lfrgs_token_file() {
    for (team, claims) in [(1, false), (0, true)] {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("args"), "x").unwrap();
        let r = bash(
            &["cmd_destroy"],
            &format!(
                "STATE='{}'\nload_state() {{ TEAM={team}; }}\nsetup_compose() {{ :; }}\ndc() {{ :; }}\n\
                 remove_client_config() {{ :; }}\n",
                d.path().display()
            ),
            "cmd_destroy --yes",
        );
        assert!(r.ok, "{}", r.err);
        assert_eq!(
            r.out.contains("lfrg's token file"),
            claims,
            "{team}: {}",
            r.out
        );
    }
}

/// P8: a refused `up` while a quick start runs says the running one is
/// unchanged, not that nothing was started.
#[test]
fn refused_up_on_a_running_quick_start_says_it_is_unchanged() {
    for (running, want, not) in [
        (
            0,
            "the running quick start is unchanged",
            "nothing was started",
        ),
        (1, "nothing was started", "unchanged"),
    ] {
        let r = bash(
            &["check_config", "not_started"],
            &format!("running() {{ return {running}; }}\ndcrun() {{ return 1; }}\n"),
            "check_config",
        );
        assert!(!r.ok, "{}", r.out);
        assert!(
            r.err.contains(want) && !r.err.contains(not),
            "{running}: {}",
            r.err
        );
    }
}

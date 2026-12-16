//! Host-environment hardening (security-gaps slice S2, `deploy.md` §10
//! slice 6): secret files (TM-G6), `data_dir` (TM-G7), the git binary and
//! its version (TM-G9), and `git://` remotes (TM-G11).
//!
//! The rules themselves are unit-tested next to the code
//! (`lanternfish_scm::secfile`, `lanternfish_daemon::preflight`,
//! `lanternfish_scm::gitx`); these tests pin what an operator sees from
//! `check-config` and `run`. Fake git binaries are shell scripts in a temp
//! directory, handed to the child through `LANTERNFISH_GIT` (never
//! `set_var` in this process).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use lanternfish_daemon::config::Config;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_lanternfish-daemon")
}

fn chmod(p: &Path, m: u32) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

/// A secret file at `mode` holding an empty token list.
fn tokens(dir: &Path, mode: u32) -> PathBuf {
    let p = dir.join("tokens.json");
    std::fs::write(&p, "{\"tokens\":[]}").unwrap();
    chmod(&p, mode);
    p
}

/// A minimal serve-only config; `extra` is appended verbatim.
fn config(dir: &Path, data: &Path, tokens: &Path, extra: &str) -> PathBuf {
    let p = dir.join("lanternfish.toml");
    std::fs::write(
        &p,
        format!(
            r#"data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"
{extra}"#,
            data = data.display(),
            tokens = tokens.display(),
        ),
    )
    .unwrap();
    p
}

/// A private world: `dir` 0700, `data` 0700, a 0600 token file.
///
/// Under `CARGO_TARGET_TMPDIR`, not the system temp directory: R160 refuses
/// a git under a directory others can write, and Linux `/tmp` is 1777.
fn world() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    chmod(d.path(), 0o700);
    let data = d.path().join("data");
    std::fs::create_dir(&data).unwrap();
    chmod(&data, 0o700);
    let t = tokens(d.path(), 0o600);
    (d, data, t)
}

fn real_git() -> PathBuf {
    let g = lanternfish_core::git::git_binary();
    assert!(
        g.is_absolute(),
        "these tests need an absolute git: set LANTERNFISH_GIT"
    );
    g
}

/// `lanternfish-daemon <sub> --config <cfg>` with `LANTERNFISH_GIT=git`.
fn daemon(sub: &str, cfg: &Path, git: &Path) -> Output {
    Command::new(bin())
        .args([sub, "--config"])
        .arg(cfg)
        .env("LANTERNFISH_GIT", git)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn ok(o: &Output) {
    assert!(
        o.status.success(),
        "expected success: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

fn refused(o: &Output, needle: &str) -> String {
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(!o.status.success(), "expected a refusal ({needle:?})");
    assert!(err.contains(needle), "expected {needle:?} in {err}");
    err
}

/// A fake git printing `git version <v>`, and for `--exec-path` a
/// directory `core/` beside it holding `git-remote-https` (all 0755).
fn fake_git(dir: &Path, v: &str) -> PathBuf {
    let core = dir.join("core");
    std::fs::create_dir_all(&core).unwrap();
    chmod(&core, 0o755);
    for name in ["git-remote-https", "git"] {
        let h = core.join(name);
        std::fs::write(&h, "#!/bin/sh\nexit 1\n").unwrap();
        chmod(&h, 0o755);
    }
    let p = dir.join(format!("git-{}", v.replace([' ', '(', ')'], "_")));
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\nfor a; do last=$a; done\ncase \"$last\" in\n  --exec-path) echo '{}' ;;\n  *) echo 'git version {v}' ;;\nesac\n",
            core.display()
        ),
    )
    .unwrap();
    chmod(&p, 0o755);
    p
}

/// TM-G9, R88: `check-config` and `run` refuse a git older than 2.46, a
/// relative git (a `PATH` lookup), a git others can write, and a git whose
/// helpers (`--exec-path`) others can write. `run`
/// refuses before it opens anything (no store is created).
#[test]
fn old_relative_or_writable_git_is_refused() {
    let (d, data, t) = world();
    let cfg = config(d.path(), &data, &t, "");
    ok(&daemon("check-config", &cfg, &real_git()));

    let old = fake_git(d.path(), "2.39.5 (Apple Git-154)");
    refused(&daemon("check-config", &cfg, &old), "2.46 or newer");
    let e = refused(&daemon("run", &cfg, &old), "2.46 or newer");
    assert!(e.contains("2.39"), "{e}");
    assert!(
        std::fs::read_dir(&data).unwrap().next().is_none(),
        "run opened data_dir before the git check"
    );

    refused(
        &daemon("check-config", &cfg, Path::new("git")),
        "LANTERNFISH_GIT",
    );
    refused(&daemon("run", &cfg, Path::new("git")), "LANTERNFISH_GIT");

    let new = fake_git(d.path(), "2.47.3");
    chmod(&new, 0o777);
    refused(
        &daemon("check-config", &cfg, &new),
        "group- or other-writable",
    );
    chmod(&new, 0o755);
    ok(&daemon("check-config", &cfg, &new));

    // R88: 2.45 is refused; so is a git whose exec-path others can write.
    let v245 = fake_git(d.path(), "2.45.2");
    refused(&daemon("check-config", &cfg, &v245), "2.46 or newer");
    chmod(&d.path().join("core"), 0o777);
    refused(&daemon("check-config", &cfg, &new), "exec-path");
    let e = refused(&daemon("run", &cfg, &new), "exec-path");
    assert!(e.contains("writable"), "{e}");
    chmod(&d.path().join("core"), 0o755);
    chmod(&d.path().join("core/git-remote-https"), 0o757);
    refused(&daemon("check-config", &cfg, &new), "git-remote-https");
    chmod(&d.path().join("core/git-remote-https"), 0o755);
    // R88 M1: `<exec-path>/git` others can write, and a missing one.
    chmod(&d.path().join("core/git"), 0o775);
    refused(&daemon("check-config", &cfg, &new), "git helper git ");
    chmod(&d.path().join("core/git"), 0o755);
    std::fs::rename(d.path().join("core/git"), d.path().join("core-git")).unwrap();
    refused(&daemon("run", &cfg, &new), "git helper git ");
    std::fs::rename(d.path().join("core-git"), d.path().join("core/git")).unwrap();
    ok(&daemon("check-config", &cfg, &new));
}

/// TM-G7: `data_dir` must be 0700 and the daemon's; `check-config`
/// reports an absent one and creates nothing, `run` creates it 0700.
#[test]
fn data_dir_mode_is_checked_and_created_private() {
    let (d, data, t) = world();
    let cfg = config(d.path(), &data, &t, "");
    for m in [0o755, 0o750, 0o701] {
        chmod(&data, m);
        refused(&daemon("check-config", &cfg, &real_git()), "must be 0700");
        refused(&daemon("run", &cfg, &real_git()), "must be 0700");
    }

    let fresh = d.path().join("fresh/data");
    let cfg = config(d.path(), &fresh, &t, "");
    let o = daemon("check-config", &cfg, &real_git());
    ok(&o);
    assert!(String::from_utf8_lossy(&o.stderr).contains("run creates it with mode 0700"));
    assert!(!fresh.exists(), "check-config created data_dir");

    // run creates it 0700, then serves (waiting for a generation); stop it.
    let mut child = Command::new(bin())
        .args(["run", "--config"])
        .arg(&cfg)
        .env("LANTERNFISH_GIT", real_git())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fresh.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(&fresh).unwrap().mode() & 0o777, 0o700);
}

/// TM-G6: group read needs `[secrets] allow_group_read` and the daemon's
/// own group; other bits never pass; a secret reached through a directory
/// others can write is refused.
#[test]
fn secret_files_owner_mode_and_path() {
    let (d, data, t) = world();
    let git = real_git();

    chmod(&t, 0o640);
    let cfg = config(d.path(), &data, &t, "");
    refused(&daemon("check-config", &cfg, &git), "allow_group_read");

    // The file's group must be the daemon's effective group: make it so
    // (a user may chown to its own groups).
    let ids = lanternfish_scm::secfile::Ids::current();
    std::os::unix::fs::chown(&t, None, Some(ids.egid)).unwrap();
    let cfg = config(
        d.path(),
        &data,
        &t,
        "\n[secrets]\nallow_group_read = true\n",
    );
    ok(&daemon("check-config", &cfg, &git));
    chmod(&t, 0o660);
    refused(&daemon("check-config", &cfg, &git), "only group read");
    chmod(&t, 0o644);
    refused(&daemon("check-config", &cfg, &git), "no other bits");

    // A symlink whose target sits in a world-writable, non-sticky
    // directory: refused even though the file itself is 0600 and ours.
    chmod(&t, 0o600);
    let open = d.path().join("open");
    std::fs::create_dir(&open).unwrap();
    chmod(&open, 0o777);
    let moved = open.join("tokens.json");
    std::fs::rename(&t, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &t).unwrap();
    let cfg = config(d.path(), &data, &t, "");
    refused(&daemon("check-config", &cfg, &git), "must be sticky");
    // Into a private directory, the same link is accepted.
    chmod(&open, 0o700);
    ok(&daemon("check-config", &cfg, &git));
}

fn parse(text: &str) -> anyhow::Result<Config> {
    let c = Config::parse(text)?;
    c.validate()?;
    Ok(c)
}

/// TM-G11: `git://` remotes need the host's explicit opt-in, which only a
/// plain-git host may give; a `git://` `base_url` needs it too.
#[test]
fn git_protocol_needs_the_host_opt_in() {
    let (d, data, t) = world();
    let base = std::fs::read_to_string(config(d.path(), &data, &t, "")).unwrap();
    let host = |extra: &str, base_url: &str, url: &str| {
        format!(
            "{base}\n[[host]]\nid = \"local\"\nkind = \"plain_git\"\nbase_url = \"{base_url}\"\n{extra}\n\
             [[host.repo]]\npath = \"a\"\nurl = \"{url}\"\n"
        )
    };
    let e = format!(
        "{:#}",
        parse(&host(
            "",
            "https://git.example.test",
            "git://git.example.test/a.git"
        ))
        .unwrap_err()
    );
    assert!(e.contains("allow_insecure_git_protocol"), "{e}");
    let e = format!(
        "{:#}",
        parse(&host(
            "",
            "git://git.example.test",
            "https://git.example.test/a.git"
        ))
        .unwrap_err()
    );
    assert!(e.contains("base_url"), "{e}");
    parse(&host(
        "allow_insecure_git_protocol = true",
        "git://git.example.test",
        "git://git.example.test/a.git",
    ))
    .unwrap();
    parse(&host(
        "",
        "https://git.example.test",
        "https://git.example.test/a.git",
    ))
    .unwrap();
    // Only plain git may opt in.
    let api = format!(
        "{base}\n[[host]]\nid = \"g\"\nkind = \"gitea\"\nbase_url = \"https://gitea.example.test\"\n\
         allow_insecure_git_protocol = true\n"
    );
    let e = format!("{:#}", parse(&api).unwrap_err());
    assert!(e.contains("for plain_git hosts"), "{e}");

    // The same refusal from the binary.
    let cfg = d.path().join("g.toml");
    std::fs::write(
        &cfg,
        host(
            "",
            "https://git.example.test",
            "git://git.example.test/a.git",
        ),
    )
    .unwrap();
    refused(
        &daemon("check-config", &cfg, &real_git()),
        "allow_insecure_git_protocol",
    );
}

/// The per-host git options carry the opt-in: off by default, on only for
/// the host that sets it.
#[test]
fn git_options_follow_the_host_setting() {
    let (d, data, t) = world();
    let base = std::fs::read_to_string(config(d.path(), &data, &t, "")).unwrap();
    let c = parse(&format!(
        "{base}\n[[host]]\nid = \"a\"\nkind = \"plain_git\"\nbase_url = \"https://a.example.test\"\n\
         [[host]]\nid = \"b\"\nkind = \"plain_git\"\nbase_url = \"git://b.example.test\"\n\
         allow_insecure_git_protocol = true\n"
    ))
    .unwrap();
    let a = lanternfish_daemon::sync::git_options(&c, c.host("a").unwrap());
    let b = lanternfish_daemon::sync::git_options(&c, c.host("b").unwrap());
    assert!(!a.allow_git_protocol);
    assert!(b.allow_git_protocol);
}

/// TM-G8: `fsck_skip` takes only the closed list of tree-format ids;
/// checkout and path safety ids and ids outside git's grammar are refused
/// by `check-config`; `[sync] fsck_objects` defaults on and reaches the
/// host's fetch policy.
#[test]
fn fsck_skip_refuses_protected_and_malformed_ids() {
    let (d, data, t) = world();
    let base = std::fs::read_to_string(config(d.path(), &data, &t, "")).unwrap();
    let host = |skip: &str| {
        format!(
            "{base}\n[[host]]\nid = \"local\"\nkind = \"plain_git\"\nbase_url = \"https://git.example.test\"\n\
             fsck_skip = [{skip}]\n\
             [[host.repo]]\npath = \"legacy/a\"\nurl = \"https://git.example.test/a.git\"\n"
        )
    };
    for (skip, needle) in [
        (
            r#"{ repo = "legacy/**", ids = ["hasDotgit"] }"#,
            "cannot be downgraded",
        ),
        (
            r#"{ repo = "legacy/**", ids = ["gitmodulesUrl"] }"#,
            "cannot be downgraded",
        ),
        (
            r#"{ repo = "legacy/**", ids = ["fullPathname"] }"#,
            "cannot be downgraded",
        ),
        (
            r#"{ repo = "legacy/**", ids = ["dup=error"] }"#,
            "not a git fsck msg-id",
        ),
        (
            r#"{ repo = "legacy/**", ids = ["missingTree"] }"#,
            "downgradable list",
        ),
        (r#"{ repo = "legacy/**", ids = [] }"#, "no ids"),
        (
            r#"{ repo = "legacy/[x]", ids = ["duplicateEntries"] }"#,
            "repo glob",
        ),
    ] {
        let e = format!("{:#}", parse(&host(skip)).unwrap_err());
        assert!(e.contains(needle), "{skip}: {e}");
    }
    let c = parse(&host(
        r#"{ repo = "legacy/**", ids = ["duplicateEntries"] }"#,
    ))
    .unwrap();
    let h = c.host("local").unwrap();
    let p = h.fsck_policy(&c.sync).unwrap();
    assert!(p.enabled);
    assert!(
        p.config(Some("legacy/a"))
            .contains(&"fetch.fsck.duplicateEntries=warn".to_string())
    );
    let off_base = std::fs::read_to_string(config(
        d.path(),
        &data,
        &t,
        "[sync]\nfsck_objects = false\n",
    ))
    .unwrap();
    let off = parse(&format!(
        "{off_base}\n[[host]]\nid = \"local\"\nkind = \"plain_git\"\nbase_url = \"https://git.example.test\"\n"
    ))
    .unwrap();
    assert!(
        !off.host("local")
            .unwrap()
            .fsck_policy(&off.sync)
            .unwrap()
            .enabled
    );

    // The same refusal from the binary.
    let cfg = d.path().join("f.toml");
    std::fs::write(&cfg, host(r#"{ repo = "**", ids = ["hasDotgit"] }"#)).unwrap();
    refused(
        &daemon("check-config", &cfg, &real_git()),
        "cannot be downgraded",
    );
}

/// D37: `[serve] index_lag_bound_s` is 0 to 86400; check-config refuses
/// more, naming the key.
#[test]
fn index_lag_bound_is_validated() {
    let (d, data, t) = world();
    let base = std::fs::read_to_string(config(d.path(), &data, &t, "")).unwrap();
    let with = |b: &str| {
        base.replace(
            "listen = \"127.0.0.1:0\"",
            &format!("listen = \"127.0.0.1:0\"\nindex_lag_bound_s = {b}"),
        )
    };
    for ok in ["0", "30", "86400"] {
        let c = parse(&with(ok)).unwrap();
        assert_eq!(c.serve.index_lag_bound_s, Some(ok.parse().unwrap()));
    }
    let e = format!("{:#}", parse(&with("86401")).unwrap_err());
    assert!(e.contains("serve.index_lag_bound_s"), "{e}");
    assert!(parse(&with("-1")).is_err());
    assert_eq!(parse(&base).unwrap().serve.index_lag_bound_s, None);
}

/// `[serve.api_search]` (docs/design/api-search-partial.md §1.2): both
/// keys optional with strict defaults, unknown keys and values refused,
/// and `check-config` warns when `allow_partial_request = false` cannot
/// matter.
#[test]
fn api_search_partial_policy_is_validated() {
    use lanternfish_server::zoekt_api::{ApiSearchPolicy, PartialMode};
    let (d, data, t) = world();
    let base = std::fs::read_to_string(config(d.path(), &data, &t, "")).unwrap();
    let with = |body: &str| format!("{base}\n[serve.api_search]\n{body}\n");
    let warned = |c: &Config| {
        c.warnings()
            .iter()
            .any(|w| w.contains("serve.api_search.allow_partial_request"))
    };
    let c = parse(&base).unwrap();
    assert_eq!(c.serve.api_search.policy(), ApiSearchPolicy::default());
    assert_eq!(c.serve.api_search.on_incomplete, PartialMode::Error);
    assert!(c.serve.api_search.allow_partial_request);
    assert_eq!(
        parse(&with("")).unwrap().serve.api_search,
        c.serve.api_search
    );
    assert!(!warned(&c));
    for (on, allow, warn) in [
        ("error", "true", false),
        ("error", "false", false),
        ("disclose", "true", false),
        ("disclose", "false", true),
    ] {
        let c = parse(&with(&format!(
            "on_incomplete = \"{on}\"\nallow_partial_request = {allow}"
        )))
        .unwrap();
        let p = c.serve.api_search.policy();
        assert_eq!(p.on_incomplete.as_str(), on);
        assert_eq!(p.allow_partial_request, allow == "true");
        assert_eq!(warned(&c), warn, "{on} {allow}");
    }
    for bad in [
        "on_incomplete = \"Disclose\"",
        "on_incomplete = \"partial\"",
        "on_incomplete = 1",
        "allow_partial_request = \"yes\"",
        "on_incomplete_default = \"error\"",
    ] {
        assert!(parse(&with(bad)).is_err(), "{bad} was accepted");
    }
    let e = format!("{:#}", parse(&with("on_incomplete = \"x\"")).unwrap_err());
    assert!(e.contains("error") && e.contains("disclose"), "{e}");
}

/// `[serve.tools]` (R92, docs/design/r92-on-incomplete.md §4): both keys
/// optional with `disclose` / `true` defaults, unknown keys and values
/// refused, `check-config` warns when `allow_partial_request = false`
/// cannot matter and when an evaluation arm would ignore the table.
#[test]
fn tools_on_incomplete_policy_is_validated() {
    use lanternfish_daemon::config::ToolsConfig;
    use lanternfish_server::on_incomplete::OnIncompletePolicy;
    use lanternfish_server::zoekt_api::PartialMode;
    let (d, data, t) = world();
    let base = std::fs::read_to_string(config(d.path(), &data, &t, "")).unwrap();
    let with = |body: &str| format!("{base}\n[serve.tools]\n{body}\n");
    let warned = |c: &Config| {
        c.warnings()
            .iter()
            .any(|w| w.contains("serve.tools.allow_partial_request"))
    };
    let c = parse(&base).unwrap();
    assert_eq!(c.serve.tools, ToolsConfig::default());
    assert_eq!(c.serve.tools.policy(), OnIncompletePolicy::default());
    assert_eq!(c.serve.tools.on_incomplete, PartialMode::Disclose);
    assert!(c.serve.tools.allow_partial_request);
    assert_eq!(parse(&with("")).unwrap().serve.tools, c.serve.tools);
    assert!(!warned(&c));
    for (on, allow, warn) in [
        ("error", "true", false),
        ("error", "false", false),
        ("disclose", "true", false),
        ("disclose", "false", true),
    ] {
        let c = parse(&with(&format!(
            "on_incomplete = \"{on}\"\nallow_partial_request = {allow}"
        )))
        .unwrap();
        let p = c.serve.tools.policy();
        assert_eq!(p.on_incomplete.as_str(), on);
        assert_eq!(p.allow_partial_request, allow == "true");
        assert_eq!(warned(&c), warn, "{on} {allow}");
    }
    for bad in [
        "on_incomplete = \"Error\"",
        "on_incomplete = \"partial\"",
        "on_incomplete = 1",
        "allow_partial_request = \"yes\"",
        "default = \"error\"",
    ] {
        assert!(parse(&with(bad)).is_err(), "{bad} was accepted");
    }
    let e = format!("{:#}", parse(&with("on_incomplete = \"x\"")).unwrap_err());
    assert!(e.contains("error") && e.contains("disclose"), "{e}");
}

/// `[serve.in_flight]` (D46 item 1): on by default with the §8.1 caps
/// (16 interactive, 2 batch); each cap 1 to 1024, a 0 refused with the way
/// to turn the caps off; `enabled = false` turns them off and
/// `check-config` warns; unknown keys refused.
#[test]
fn in_flight_caps_are_validated() {
    use lanternfish_daemon::config::InFlightConfig;
    use lanternfish_server::admission::InFlightCaps;
    let (d, data, t) = world();
    let base = std::fs::read_to_string(config(d.path(), &data, &t, "")).unwrap();
    let with = |body: &str| format!("{base}\n[serve.in_flight]\n{body}\n");
    let warned = |c: &Config| {
        c.warnings()
            .iter()
            .any(|w| w.contains("serve.in_flight.enabled = false"))
    };
    let c = parse(&base).unwrap();
    assert_eq!(c.serve.in_flight, InFlightConfig::default());
    assert_eq!(c.serve.in_flight.caps(), Some(InFlightCaps::DEFAULT));
    assert_eq!(
        (c.serve.in_flight.interactive, c.serve.in_flight.batch),
        (16, 2)
    );
    assert!(!warned(&c));
    assert_eq!(parse(&with("")).unwrap().serve.in_flight, c.serve.in_flight);
    let c = parse(&with("interactive = 4\nbatch = 1024")).unwrap();
    let caps = c.serve.in_flight.caps().unwrap();
    assert_eq!((caps.interactive.get(), caps.batch.get()), (4, 1024));
    let c = parse(&with("enabled = false")).unwrap();
    assert_eq!(c.serve.in_flight.caps(), None);
    assert!(warned(&c));
    for key in ["interactive", "batch"] {
        let e = format!("{:#}", parse(&with(&format!("{key} = 0"))).unwrap_err());
        assert!(
            e.contains(&format!("serve.in_flight.{key} = 0")) && e.contains("enabled = false"),
            "{e}"
        );
        let e = format!("{:#}", parse(&with(&format!("{key} = 1025"))).unwrap_err());
        assert!(e.contains(&format!("serve.in_flight.{key}")), "{e}");
    }
    // A zero is refused even with the caps off: it is a typo either way.
    assert!(parse(&with("enabled = false\nbatch = 0")).is_err());
    for bad in [
        "interactive = -1",
        "batch = \"2\"",
        "enabled = \"no\"",
        "max = 3",
    ] {
        assert!(parse(&with(bad)).is_err(), "{bad} was accepted");
    }
}

/// `[serve.rank]` (docs/design/ranking.md §4.7, §5.5): every key optional
/// with the shipped defaults, unknown keys and values refused, `open`
/// only with a non-blank `open_note` and the note refused otherwise, and
/// `check-config` notices for `default_order = "rank"` and the opt-in;
/// `eval_variants` (§7.8) off by default, needing `enabled` and the
/// default arm, with a notice when on.
#[test]
fn rank_config_is_validated() {
    use lanternfish_server::rank::{Order, ProfileSetting, RankConfig};
    let (d, data, t) = world();
    let base = std::fs::read_to_string(config(d.path(), &data, &t, "")).unwrap();
    let with = |body: &str| format!("{base}\n[serve.rank]\n{body}\n");
    let warned = |c: &Config, key: &str| c.warnings().iter().any(|w| w.contains(key));
    let c = parse(&base).unwrap();
    assert_eq!(c.serve.rank.core(), RankConfig::default());
    assert!(c.serve.rank.enabled);
    assert_eq!(c.serve.rank.default_order, Order::Canonical);
    assert_eq!(c.serve.rank.profile, ProfileSetting::Auto);
    assert_eq!(parse(&with("")).unwrap().serve.rank, c.serve.rank);
    assert!(!warned(&c, "serve.rank"));
    let c = parse(&with("default_order = \"rank\"")).unwrap();
    assert_eq!(c.serve.rank.default_order, Order::Rank);
    assert!(warned(&c, "serve.rank.default_order"));
    let c = parse(&with(
        "profile = \"open\"\nopen_note = \"ops: accepted 2026-12\"",
    ))
    .unwrap();
    assert_eq!(c.serve.rank.profile, ProfileSetting::Open);
    assert!(warned(&c, "serve.rank.profile = \"open\""));
    let c = parse(&with("profile = \"strict\"\nenabled = false")).unwrap();
    assert!(!c.serve.rank.enabled);
    assert!(!warned(&c, "serve.rank"));
    assert!(!RankConfig::default().eval_variants);
    let c = parse(&with("eval_variants = true")).unwrap();
    assert!(c.serve.rank.core().eval_variants);
    assert!(warned(&c, "serve.rank.eval_variants = true"));
    assert!(lanternfish_daemon::run::build_toolset(&c).is_ok());
    for bad in [
        "profile = \"open\"",
        "profile = \"open\"\nopen_note = \"  \"",
        "profile = \"strict\"\nopen_note = \"x\"",
        "open_note = \"x\"",
        "open_note = \" \"",
        "profile = \"strict\"\nopen_note = \"\"",
        "enabled = false\ndefault_order = \"rank\"",
        "enabled = false\neval_variants = true",
        "eval_variants = \"yes\"",
        "profile = \"Open\"",
        "profile = \"lenient\"",
        "default_order = \"best\"",
        "enabled = \"yes\"",
        "weights = \"r1\"",
    ] {
        assert!(parse(&with(bad)).is_err(), "{bad} was accepted");
    }
    // The ranked arm with ranked order disabled: refused by `check-config`
    // (validate) and by `run` (`build_toolset`); allowed when enabled.
    let ranked_arm = base.replace("[serve]\n", "[serve]\narm = \"search_ranked1\"\n");
    assert_ne!(ranked_arm, base);
    let off = format!("{ranked_arm}\n[serve.rank]\nenabled = false\n");
    let e = parse(&off).unwrap_err().to_string();
    assert!(e.contains("ranked order disabled"), "{e}");
    let raw = Config::parse(&off).unwrap();
    let e = lanternfish_daemon::run::build_toolset(&raw)
        .unwrap_err()
        .to_string();
    assert!(e.contains("ranked order disabled"), "{e}");
    let on = parse(&ranked_arm).unwrap();
    assert!(lanternfish_daemon::run::build_toolset(&on).is_ok());
    // The evaluation variants on a frozen arm: refused both ways.
    let frozen = format!("{ranked_arm}\n[serve.rank]\neval_variants = true\n");
    let e = parse(&frozen).unwrap_err().to_string();
    assert!(e.contains("is a frozen evaluation arm"), "{e}");
    // A live evaluation arm is refused too, and not called frozen.
    let search_arm = base.replace("[serve]\n", "[serve]\narm = \"search\"\n");
    assert_ne!(search_arm, base);
    let live = format!("{search_arm}\n[serve.rank]\neval_variants = true\n");
    let e = parse(&live).unwrap_err().to_string();
    assert!(e.contains("is a non-default evaluation arm"), "{e}");
    assert!(!e.contains("frozen"), "{e}");
    let raw = Config::parse(&frozen).unwrap();
    let e = lanternfish_daemon::run::build_toolset(&raw)
        .unwrap_err()
        .to_string();
    assert!(e.contains("default arm only"), "{e}");
}

/// `[history]` (history design §11, slice S2): off by default; only the
/// keys S2 builds; `enabled` on the default arm only, refused by
/// `check-config` and by `run`; `content_search` only false.
#[test]
fn history_config_is_validated() {
    let (d, data, t) = world();
    let base = std::fs::read_to_string(config(d.path(), &data, &t, "")).unwrap();
    let with = |body: &str| format!("{base}\n[history]\n{body}\n");
    let c = parse(&base).unwrap();
    assert!(!c.history.enabled);
    assert!(c.history.show_emails);
    assert_eq!(c.history.blame_max_lines, 500);
    let t0 = lanternfish_daemon::run::build_toolset(&c).unwrap();
    assert!(!t0.has_history());
    let on = parse(&with(
        "enabled = true\nshow_emails = false\nblame_max_lines = 80\ncursor_max_age_idle_s = 20\ncursor_max_age_abs_s = 90\nspill_max_bytes = 4096\nspill_max_chains = 3",
    ))
    .unwrap();
    assert!(
        lanternfish_daemon::run::build_toolset(&on)
            .unwrap()
            .has_history()
    );
    let core = on.history.core();
    assert!(!core.show_emails);
    assert_eq!(core.blame_max_lines, 80);
    assert_eq!(core.cursor_max_age_idle.as_secs(), 20);
    assert_eq!(core.cursor_max_age_abs.as_secs(), 90);
    assert_eq!(core.spill_max_bytes, 4096);
    assert_eq!(core.spill_max_chains, 3);
    for bad in [
        "content_search = true",
        "blame_max_lines = 0",
        "walk_commits = 30000",
        "cursor_max_age_idle_s = 0",
        "cursor_max_age_abs_s = 0",
        "spill_max_bytes = -1",
        "message_max_bytes = 65536",
        // Review C-L2: zero caps refuse every paging call as busy, and an
        // absolute age below the idle age makes the idle age meaningless.
        "spill_max_bytes = 0",
        "spill_max_chains = 0",
        "cursor_max_age_idle_s = 100\ncursor_max_age_abs_s = 50",
    ] {
        assert!(parse(&with(bad)).is_err(), "{bad} was accepted");
    }
    assert!(
        parse(&with(
            "cursor_max_age_idle_s = 60\ncursor_max_age_abs_s = 60"
        ))
        .is_ok()
    );
    // Review C-L2: the spill directory the server would refuse to use is
    // refused at start (`check-config` and `run` both call this), only
    // when history is served.
    let spill = data.join("history-spill");
    assert_eq!(on.history_spill_dir(), spill);
    on.check_startup_files().unwrap();
    std::fs::create_dir(&spill).unwrap();
    chmod(&spill, 0o755);
    let e = on.check_startup_files().unwrap_err().to_string();
    assert!(e.contains("history-spill"), "{e}");
    assert!(!e.contains(&data.display().to_string()), "{e}");
    c.check_startup_files().unwrap();
    chmod(&spill, 0o700);
    on.check_startup_files().unwrap();
    std::fs::remove_dir(&spill).unwrap();
    std::os::unix::fs::symlink(d.path(), &spill).unwrap();
    assert!(on.check_startup_files().is_err());
    let search_arm = base.replace("[serve]\n", "[serve]\narm = \"search\"\n");
    assert_ne!(search_arm, base);
    let text = format!("{search_arm}\n[history]\nenabled = true\n");
    let e = parse(&text).unwrap_err().to_string();
    assert!(e.contains("default arm only"), "{e}");
    let raw = Config::parse(&text).unwrap();
    let e = lanternfish_daemon::run::build_toolset(&raw)
        .unwrap_err()
        .to_string();
    assert!(e.contains("default arm only"), "{e}");
}

/// `lanternfish-daemon <sub> --config <cfg>` with `LANTERNFISH_GIT` unset
/// and `PATH` set to `path`, run in `cwd` (R160).
fn daemon_path(sub: &str, cfg: &Path, path: &str, cwd: &Path) -> Output {
    Command::new(bin())
        .args([sub, "--config"])
        .arg(cfg)
        .env_remove("LANTERNFISH_GIT")
        .env("PATH", path)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// A fake git (see [`fake_git`]) named exactly `git` in `dir/bin`, which
/// is returned (R160).
fn path_git(dir: &Path, v: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::rename(fake_git(dir, v), bin.join("git")).unwrap();
    bin
}

/// R160: with `LANTERNFISH_GIT` unset, `check-config` takes the first
/// `git` on `PATH`, says which (`git_selected`, source `path`) on stderr
/// and keeps stdout `ok`; relative and empty `PATH` entries are skipped
/// (a `git` in the working directory is never chosen); a `PATH` git others
/// can write is refused, not passed over for another git; an old `PATH`
/// git with no Homebrew git to fall back to is refused naming
/// `LANTERNFISH_GIT`.
#[test]
fn path_git_is_selected_and_checked() {
    let (d, data, t) = world();
    let cfg = config(d.path(), &data, &t, "");

    let good = path_git(&d.path().join("good"), "2.47.3");
    let o = daemon_path("check-config", &cfg, good.to_str().unwrap(), d.path());
    ok(&o);
    assert_eq!(String::from_utf8_lossy(&o.stdout), "ok\n");
    let err = String::from_utf8_lossy(&o.stderr);
    // The path as found is reported (and pinned).
    let want = format!(
        "git_selected path={} version=2.47 source=path",
        good.join("git").display()
    );
    assert!(err.contains(&want), "expected {want:?} in {err}");

    // A relative entry (`rel`, resolved against the working directory)
    // and an empty one (the working directory) come first and both hold
    // a git; neither is taken.
    let cwd = d.path().join("cwd");
    path_git(&cwd, "2.48.0");
    std::fs::rename(cwd.join("bin/git"), cwd.join("git")).unwrap();
    path_git(&cwd.join("rel"), "2.48.0");
    std::fs::rename(cwd.join("rel/bin/git"), cwd.join("rel/git")).unwrap();
    let p = format!(":rel::{}", good.display());
    let o = daemon_path("check-config", &cfg, &p, &cwd);
    ok(&o);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains(&want), "expected {want:?} in {err}");
    assert!(!err.contains("version=2.48"), "{err}");

    // A PATH git others can write is refused, even with a good git later
    // on PATH.
    let bad = path_git(&d.path().join("bad"), "2.47.3");
    chmod(&bad.join("git"), 0o775);
    let p = format!("{}:{}", bad.display(), good.display());
    let e = refused(
        &daemon_path("check-config", &cfg, &p, d.path()),
        "group- or other-writable",
    );
    assert!(e.contains(&bad.join("git").display().to_string()), "{e}");
    refused(
        &daemon_path("run", &cfg, &p, d.path()),
        "group- or other-writable",
    );

    // An old PATH git, then a good one: the first git on PATH decides; it
    // is old and (unless this host has a qualifying Homebrew git) refused.
    let old = path_git(&d.path().join("old"), "2.39.5 (Apple Git-154)");
    let p = format!("{}:{}", old.display(), good.display());
    let o = daemon_path("check-config", &cfg, &p, d.path());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("source=path"), "{err}");
    if !o.status.success() {
        assert!(err.contains("2.46 or newer"), "{err}");
        assert!(err.contains("LANTERNFISH_GIT"), "{err}");
    } else {
        assert!(err.contains("source=homebrew"), "{err}");
    }
}

/// R160: `run` logs `git_selected` (path, version, source) at start; with
/// `LANTERNFISH_GIT` set the source is `env`.
#[test]
fn run_logs_git_selected() {
    use std::io::BufRead;
    let (d, data, t) = world();
    let cfg = config(d.path(), &data, &t, "");
    let real = real_git();
    let pbin = d.path().join("bin");
    std::fs::create_dir(&pbin).unwrap();
    std::os::unix::fs::symlink(&real, pbin.join("git")).unwrap();
    // Each is logged (and pinned) as found: the `PATH` entry's link, and
    // `LANTERNFISH_GIT` as given (R160 re-read ruling 1).
    for (env, source, path) in [
        (None, "path", pbin.join("git")),
        (Some(real.clone()), "env", real.clone()),
    ] {
        let mut c = Command::new(bin());
        c.args(["run", "--config"])
            .arg(&cfg)
            .env_remove("LANTERNFISH_GIT")
            .env("PATH", &pbin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(g) = &env {
            c.env("LANTERNFISH_GIT", g);
        }
        let mut child = c.spawn().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if line.contains("git_selected") {
                    let _ = tx.send(line);
                    break;
                }
            }
        });
        let line = rx.recv_timeout(Duration::from_secs(20));
        let _ = child.kill();
        let _ = child.wait();
        let line = line.expect("run logged no git_selected line");
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["event"], "git_selected", "{line}");
        assert_eq!(v["level"], "info", "{line}");
        assert_eq!(v["source"], source, "{line}");
        assert_eq!(v["path"], path.display().to_string(), "{line}");
        assert!(
            v["version"].as_str().is_some_and(|s| s.starts_with("2.")),
            "{line}"
        );
    }
}

/// R160 review M1: a `PATH` git is refused when any directory the kernel
/// walks to reach it is writable by others: the `PATH` entry itself
/// (0777), one group-writable by a group that is not root's (or admin on
/// macOS), or the directory a link in a sound `PATH` entry points into. A
/// good git later on `PATH` does not rescue it.
#[test]
fn path_git_under_a_directory_others_can_write_is_refused() {
    use std::os::unix::fs::MetadataExt;
    let (d, data, t) = world();
    let cfg = config(d.path(), &data, &t, "");
    let good = path_git(&d.path().join("good"), "2.47.3");

    // The PATH entry is 0777.
    let open = path_git(&d.path().join("open"), "2.47.3");
    chmod(&open, 0o777);
    let p = format!("{}:{}", open.display(), good.display());
    let e = refused(
        &daemon_path("check-config", &cfg, &p, d.path()),
        "other-writable",
    );
    let open_c = std::fs::canonicalize(&open).unwrap();
    assert!(e.contains(&open_c.display().to_string()), "{e}");
    refused(&daemon_path("run", &cfg, &p, d.path()), "other-writable");

    // A sound entry whose `git` is a link into the 0777 directory.
    let via = d.path().join("via");
    std::fs::create_dir(&via).unwrap();
    chmod(&via, 0o755);
    std::os::unix::fs::symlink(open.join("git"), via.join("git")).unwrap();
    let p = format!("{}:{}", via.display(), good.display());
    let e = refused(
        &daemon_path("check-config", &cfg, &p, d.path()),
        "other-writable",
    );
    assert!(e.contains(&open_c.display().to_string()), "{e}");

    // The entry is 0775 and its group is neither root's nor admin.
    let grp = path_git(&d.path().join("grp"), "2.47.3");
    chmod(&grp, 0o775);
    let gid = std::fs::metadata(&grp).unwrap().gid();
    if gid == 0 || (cfg!(target_os = "macos") && gid == 80) {
        eprintln!("the test directory's group is {gid}: group case skipped");
    } else {
        let p = format!("{}:{}", grp.display(), good.display());
        let e = refused(
            &daemon_path("check-config", &cfg, &p, d.path()),
            "group-writable",
        );
        assert!(
            e.contains(&std::fs::canonicalize(&grp).unwrap().display().to_string()),
            "{e}"
        );
    }

    // LANTERNFISH_GIT gets the same directory rule.
    refused(
        &daemon("check-config", &cfg, &open.join("git")),
        "other-writable",
    );

    // Restored, the same gits pass.
    chmod(&open, 0o755);
    ok(&daemon_path(
        "check-config",
        &cfg,
        &open.display().to_string(),
        d.path(),
    ));
    ok(&daemon_path(
        "check-config",
        &cfg,
        &via.display().to_string(),
        d.path(),
    ));
}

//! R125, the quick start's tripping points, for the parts that live in
//! `ops/quickstart/quickstart.sh`: the shell functions are cut out of the
//! script and run under bash with `docker` stubbed, as `release_files.rs`
//! does for `wait_listening`. No Docker, no network.

use std::path::{Path, PathBuf};
use std::process::Command;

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

/// Runs `body` under bash after the named functions and a prelude.
fn bash(funcs: &[&str], prelude: &str, body: &str) -> Run {
    let defs: String = funcs.iter().map(|f| func(f)).collect::<Vec<_>>().join("\n");
    let text = format!(
        "set -euo pipefail\numask 077\nexport LC_ALL=C\n\
         die() {{ printf 'quickstart.sh: %s\\n' \"$*\" >&2; exit 1; }}\n\
         say() {{ printf '%s\\n' \"$*\"; }}\n{prelude}\n{defs}\n{body}\n"
    );
    let out = Command::new("bash").arg("-c").arg(text).output().unwrap();
    Run {
        ok: out.status.success(),
        out: String::from_utf8_lossy(&out.stdout).into_owned(),
        err: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

const TOKEN: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ_-01234";

// ------------------------------------------------------ 1. agent lines

const PIN: &str = "sha256/00000000000000000000000000000000000000000000000000000000000000aa";

/// `claude mcp add` goes through lfrg, which pins the certificate before
/// it sends the token: the plain form, the per-project form (with the
/// project's own config home) and, with no lfrg found, the bare name and
/// how to install it. No token, no http transport, no curl.
#[test]
fn up_prints_the_lfrg_mcp_line() {
    let run = |args: &str| {
        let r = bash(
            &["shq", "agent_lines"],
            "PROJECT=qs-p\n",
            &format!("agent_lines {args}"),
        );
        assert!(r.ok, "{}", r.err);
        assert!(!r.out.contains("Bearer"), "{}", r.out);
        assert!(!r.out.contains("--transport http"), "{}", r.out);
        r.out
    };
    assert_eq!(
        run("/home/u/.local/bin/lfrg ''"),
        "  claude mcp add lanternfish -- /home/u/.local/bin/lfrg mcp\n            check:  /home/u/.local/bin/lfrg whoami\n"
    );
    assert_eq!(
        run("/home/u/.local/bin/lfrg /home/u/.config/lanternfish/quickstart-qs-p"),
        "  claude mcp add --env XDG_CONFIG_HOME=/home/u/.config/lanternfish/quickstart-qs-p --transport stdio lanternfish-qs-p -- /home/u/.local/bin/lfrg mcp\n            check:  XDG_CONFIG_HOME=/home/u/.config/lanternfish/quickstart-qs-p /home/u/.local/bin/lfrg whoami\n"
    );
    let none = run("'' ''");
    assert!(
        none.starts_with("  claude mcp add lanternfish -- lfrg mcp\n"),
        "{none}"
    );
    assert!(none.contains("lfrg is not installed"), "{none}");
    // A path with a space is quoted so one paste runs it.
    let spaced = run("'/home/a b/lfrg' ''");
    assert!(
        spaced.starts_with("  claude mcp add lanternfish -- /home/a\\ b/lfrg mcp\n"),
        "{spaced}"
    );
}

/// The banner shows the agent line once, the https address and the pin,
/// and the token alone on its line (a first version printed lines twice:
/// `$'\n'` is not expanded inside an unquoted heredoc).
#[test]
fn the_banner_shows_each_agent_line_once() {
    let state = tempfile::tempdir().unwrap();
    std::fs::write(
        state.path().join("init.out"),
        format!("configured: 1 repositories (1 local, 0 by URL); skipped: 0; sign-in token: new; certificate: new {PIN}\n"),
    )
    .unwrap();
    let prelude = format!(
        "ME=quickstart.sh PORT=8765 PROJECT=qs-p REPOS=/r URLS=() STATE='{}' MISSING=0 STALE=0 INDEXED=1 CONFIGURED=1 V6=1\n\
         CLIENT_NOTE='lfrg:     configured (x, pinned)' CLIENT_XDG=\n\
         guide() {{ printf 'docs/operator-guide.md'; }}\n\
         find_lfrg() {{ printf '/opt/x/lfrg'; }}\n\
         uname() {{ printf 'Darwin\\n'; }}\n",
        state.path().display()
    );
    let r = bash(
        &["shq", "agent_lines", "open_lines", "banner"],
        &prelude,
        &format!("banner {TOKEN} {PIN}"),
    );
    assert!(r.ok, "{}", r.err);
    let count = |p: &str| r.out.lines().filter(|l| l.starts_with(p)).count();
    assert_eq!(
        count("  claude mcp add lanternfish -- /opt/x/lfrg mcp"),
        1,
        "{}",
        r.out
    );
    assert_eq!(
        count("            check:  /opt/x/lfrg whoami"),
        1,
        "{}",
        r.out
    );
    assert_eq!(count("  browser:  /opt/x/lfrg open"), 1, "{}", r.out);
    assert_eq!(count("  open:     https://127.0.0.1:8765/"), 1, "{}", r.out);
    assert_eq!(count(&format!("  certificate: {PIN}")), 1, "{}", r.out);
    assert_eq!(
        count("It listens on this machine's loopback only (127.0.0.1 and [::1])"),
        1,
        "{}",
        r.out
    );
    for gone in ["Bearer", "curl ", "--transport http", "http://"] {
        assert!(!r.out.contains(gone), "{gone}: {}", r.out);
    }
    assert!(!r.out.contains("$'"), "{}", r.out);
    assert!(
        r.out.contains("  lfrg:     configured (x, pinned)"),
        "{}",
        r.out
    );
    // The token still stands alone on its own line for the smoke test.
    assert_eq!(
        r.out
            .lines()
            .filter(|l| *l == format!("            {TOKEN}"))
            .count(),
        1
    );
}

/// The functions `write_client_config` needs.
const CLIENT_FUNCS: [&str; 8] = [
    "cfg_dir",
    "project_cfg_home",
    "client_mark",
    "private_dir",
    "write_private",
    "client_toml",
    "projects",
    "write_client_config",
];

fn cfg_prelude(home: &Path) -> String {
    format!(
        "export HOME='{h}'; unset XDG_CONFIG_HOME; PROJECT=lfr125-t PORT=8765 CLIENT_NOTE=\n\
         STATE=\"${{STATE:-$HOME/.local/state/lanternfish-quickstart/lfr125-t}}\"\n",
        h = home.display()
    )
}

#[test]
fn up_writes_client_toml_and_a_0600_token_file() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let r = bash(
        &CLIENT_FUNCS,
        &cfg_prelude(home.path()),
        &format!("write_client_config {TOKEN} {PIN}"),
    );
    assert!(r.ok, "{}", r.err);
    let dir = home.path().join(".config/lanternfish");
    let tf = dir.join("quickstart-lfr125-t.token");
    // The token, then the line that binds it to this server and pin.
    assert_eq!(
        std::fs::read_to_string(&tf).unwrap(),
        format!("{TOKEN}\n# lfrg setup: server=https://127.0.0.1:8765 pin={PIN}\n")
    );
    let want = format!(
        "# written by lanternfish quickstart.sh (project lfr125-t); `quickstart.sh destroy` removes it\n\
         server = \"https://127.0.0.1:8765\"\n\
         token_file = \"{}\"\n\
         pin = \"{PIN}\"\n",
        tf.display()
    );
    let own = dir.join("quickstart-lfr125-t/lanternfish/client.toml");
    for f in [dir.join("client.toml"), own] {
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            want,
            "{}",
            f.display()
        );
        assert_eq!(
            std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(
        std::fs::metadata(&tf).unwrap().permissions().mode() & 0o777,
        0o600
    );
    for d in [
        dir.clone(),
        dir.join("quickstart-lfr125-t"),
        dir.join("quickstart-lfr125-t/lanternfish"),
    ] {
        assert_eq!(
            std::fs::metadata(&d).unwrap().permissions().mode() & 0o777,
            0o700,
            "{}",
            d.display()
        );
    }
    // A pin that is not one is refused before anything is written.
    let other = tempfile::tempdir().unwrap();
    let r = bash(
        &CLIENT_FUNCS,
        &cfg_prelude(other.path()),
        &format!("write_client_config {TOKEN} ''"),
    );
    assert!(!r.ok);
    assert!(!other.path().join(".config").exists());
}

#[test]
fn a_client_toml_that_is_not_ours_is_never_overwritten() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".config/lanternfish");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("client.toml"),
        "server = \"https://real.example\"\n",
    )
    .unwrap();
    let r = bash(
        &CLIENT_FUNCS,
        &cfg_prelude(home.path()),
        &format!(
            "write_client_config {TOKEN} {PIN}\nprintf 'NOTE=%s\\nXDG=%s\\n' \"$CLIENT_NOTE\" \"$CLIENT_XDG\""
        ),
    );
    assert!(r.ok, "{}", r.err);
    assert_eq!(
        std::fs::read_to_string(dir.join("client.toml")).unwrap(),
        "server = \"https://real.example\"\n"
    );
    // The token file and the project's own config home are written; the
    // agent line uses that config home (environment variables cannot
    // carry a pin).
    assert!(dir.join("quickstart-lfr125-t.token").exists());
    assert!(
        dir.join("quickstart-lfr125-t/lanternfish/client.toml")
            .exists()
    );
    assert!(
        r.out.contains(&format!(
            "XDG={}\n",
            dir.join("quickstart-lfr125-t").display()
        )),
        "{}",
        r.out
    );
    assert!(!r.out.contains("LANTERNFISH_SERVER"), "{}", r.out);
}

#[test]
fn rotate_updates_the_token_file_and_destroy_removes_ours_only() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".config/lanternfish");
    let two = "ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ";
    let r = bash(
        &CLIENT_FUNCS,
        &cfg_prelude(home.path()),
        &format!("write_client_config {TOKEN} {PIN}\nwrite_client_config {two} {PIN}"),
    );
    assert!(r.ok, "{}", r.err);
    assert_eq!(
        std::fs::read_to_string(dir.join("quickstart-lfr125-t.token"))
            .unwrap()
            .lines()
            .next(),
        Some(two)
    );
    let r = bash(
        &[
            "cfg_dir",
            "project_cfg_home",
            "client_mark",
            "remove_client_config",
        ],
        &cfg_prelude(home.path()),
        "remove_client_config",
    );
    assert!(r.ok, "{}", r.err);
    assert!(!dir.join("client.toml").exists());
    assert!(!dir.join("quickstart-lfr125-t.token").exists());
    assert!(!dir.join("quickstart-lfr125-t").exists());
    // Nothing else was in it: the directory went too.
    assert!(!dir.exists());
    // Not ours: left alone.
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("client.toml"),
        "server = \"https://real.example\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("quickstart-lfr125-t.token"), "x\n").unwrap();
    let r = bash(
        &[
            "cfg_dir",
            "project_cfg_home",
            "client_mark",
            "remove_client_config",
        ],
        &cfg_prelude(home.path()),
        "remove_client_config",
    );
    assert!(r.ok, "{}", r.err);
    assert!(dir.join("client.toml").exists());
    assert!(!dir.join("quickstart-lfr125-t.token").exists());
}

/// `destroy` after `up` leaves nothing in HOME: the token file, our
/// client.toml and the project's state go, and so do the two directories
/// the quick start made for them (`~/.config/lanternfish`,
/// `~/.local/state/lanternfish-quickstart`) once they are empty. A
/// directory that still holds something (another project's state, the
/// user's own client.toml), and a state directory the user named with
/// LF_STATE_DIR, stay.
#[test]
fn destroy_leaves_no_empty_directory_of_its_own() {
    let mut funcs = CLIENT_FUNCS.to_vec();
    funcs.extend(["remove_client_config", "cmd_destroy"]);
    // other: a second project's state; mine: the user's client.toml; named:
    // LF_STATE_DIR set by the user.
    for case in ["alone", "other", "mine", "named"] {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let root = if case == "named" {
            h.join("my-state/lanternfish-quickstart")
        } else {
            h.join(".local/state/lanternfish-quickstart")
        };
        let state = root.join("lfr125-t");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("args"), "x\n").unwrap();
        if case == "other" {
            std::fs::create_dir_all(root.join("another")).unwrap();
        }
        let cfg = h.join(".config/lanternfish");
        if case == "mine" {
            std::fs::create_dir_all(&cfg).unwrap();
            std::fs::write(
                cfg.join("client.toml"),
                "server = \"https://real.example\"\n",
            )
            .unwrap();
        }
        let named = if case == "named" {
            format!("export LF_STATE_DIR='{}'\n", root.display())
        } else {
            "unset LF_STATE_DIR\n".to_string()
        };
        let r = bash(
            &funcs,
            &format!(
                "{}{named}STATE='{}'\nload_state() {{ TEAM=0; }}\nsetup_compose() {{ :; }}\ndc() {{ :; }}\n",
                cfg_prelude(h),
                state.display()
            ),
            &format!("write_client_config {TOKEN} {PIN}\ncmd_destroy --yes"),
        );
        assert!(r.ok, "{case}: {}", r.err);
        assert!(!state.exists(), "{case}: the project's state is left");
        match case {
            "alone" => {
                assert!(!root.exists(), "{case}: {} is left", root.display());
                assert!(!cfg.exists(), "{case}: {} is left", cfg.display());
                assert!(
                    h.join(".local/state").is_dir(),
                    "{case}: ~/.local/state was removed"
                );
                assert!(h.join(".config").is_dir(), "{case}: ~/.config was removed");
            }
            "other" => assert!(
                root.join("another").is_dir(),
                "{case}: another project's state went"
            ),
            "mine" => assert!(
                cfg.join("client.toml").is_file(),
                "{case}: the user's client.toml went"
            ),
            _ => assert!(
                root.is_dir(),
                "{case}: the directory named by LF_STATE_DIR went"
            ),
        }
    }
}

// ------------------------------------------------------- 5. the archive

fn sha256_hex(path: &Path) -> String {
    let out = Command::new("shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

/// `load_archive` with `docker` stubbed: `load -i F` records F and makes
/// `image inspect` succeed afterwards.
fn archive_run(images: &Path, sums: Option<&str>, tamper: bool) -> (Run, bool) {
    let name = "lanternfish-daemon-0.1.0-arm64.tar.gz";
    std::fs::create_dir_all(images).unwrap();
    let arch = images.join(name);
    std::fs::write(&arch, b"image bytes").unwrap();
    let h = sha256_hex(&arch);
    if let Some(mode) = sums {
        let line = match mode {
            "good" => format!("{h}  {name}\n"),
            "other" => format!("{h}  other.tar.gz\n"),
            _ => String::new(),
        };
        std::fs::write(images.join("IMAGE-SHA256SUMS"), line).unwrap();
    }
    if tamper {
        std::fs::write(&arch, b"tampered").unwrap();
    }
    let loaded = images.join("loaded");
    let prelude = format!(
        "IMAGE=lanternfish/daemon:0.1.0 IMAGE_DEFAULT=1 LF_IMAGE_DIR='{d}'\n\
         docker() {{\n  case \"$1\" in\n\
           info) printf 'aarch64\\n' ;;\n\
           load) printf '%s\\n' \"$3\" >'{l}' ;;\n\
           image) [[ -f '{l}' ]] ;;\n  esac\n}}\n",
        d = images.display(),
        l = loaded.display()
    );
    let r = bash(&["host_arch", "load_archive"], &prelude, "load_archive");
    (r, loaded.exists())
}

#[test]
fn a_verified_archive_is_loaded() {
    let d = tempfile::tempdir().unwrap();
    let (r, loaded) = archive_run(&d.path().join("images"), Some("good"), false);
    assert!(r.ok, "{}", r.err);
    assert!(loaded, "docker load was not run");
    assert!(r.out.contains("loading"), "{}", r.out);
}

#[test]
fn an_archive_that_does_not_match_its_sum_is_not_loaded() {
    let d = tempfile::tempdir().unwrap();
    let (r, loaded) = archive_run(&d.path().join("images"), Some("good"), true);
    assert!(!r.ok && !loaded, "{} {}", r.out, r.err);
    assert!(r.err.contains("does not match"), "{}", r.err);
}

#[test]
fn an_archive_without_a_sum_line_is_not_loaded() {
    for mode in [None, Some("other"), Some("empty")] {
        let d = tempfile::tempdir().unwrap();
        let (r, loaded) = archive_run(&d.path().join("images"), mode, false);
        assert!(!r.ok && !loaded, "{mode:?}: {} {}", r.out, r.err);
        assert!(r.err.contains("IMAGE-SHA256SUMS"), "{mode:?}: {}", r.err);
    }
}

#[test]
fn no_archive_is_not_an_error_here() {
    let d = tempfile::tempdir().unwrap();
    let prelude = format!(
        "IMAGE=lanternfish/daemon:0.1.0 IMAGE_DEFAULT=1 LF_IMAGE_DIR='{}'\n\
         docker() {{ case \"$1\" in info) printf 'aarch64\\n' ;; *) return 1 ;; esac; }}\n",
        d.path().join("none").display()
    );
    let r = bash(
        &["host_arch", "load_archive"],
        &prelude,
        "load_archive || echo none",
    );
    assert!(r.ok, "{}", r.err);
    assert_eq!(r.out.trim(), "none");
}

/// `resolve_image` with a verified archive at hand and `docker image
/// inspect` answering `inspect_err` (on stderr, exit 1): whether
/// `docker load` ran.
fn resolve_run(dir: &Path, inspect_err: &str) -> (Run, bool) {
    let images = dir.join("images");
    std::fs::create_dir_all(&images).unwrap();
    let name = "lanternfish-daemon-0.1.0-arm64.tar.gz";
    std::fs::write(images.join(name), b"image bytes").unwrap();
    let h = sha256_hex(&images.join(name));
    std::fs::write(images.join("IMAGE-SHA256SUMS"), format!("{h}  {name}\n")).unwrap();
    let loaded = dir.join("loaded");
    let prelude = format!(
        "IMAGE=lanternfish/daemon:0.1.0 IMAGE_DEFAULT=1 LF_IMAGE_DIR='{d}' ME=lanternfish-quickstart\n\
         docker() {{\n  case \"$1\" in\n\
           info) printf 'aarch64\\n' ;;\n\
           load) printf '%s\\n' \"$3\" >'{l}' ;;\n\
           image) [[ $2 == inspect ]] || return 1; [[ ! -f '{l}' ]] || return 0; printf '%s\\n' '{e}' >&2; return 1 ;;\n\
         esac\n}}\n",
        d = images.display(),
        l = loaded.display(),
        e = inspect_err
    );
    let mut funcs = vec!["host_arch", "load_archive", "resolve_image"];
    if script().contains("\nimage_present() {") {
        funcs.push("image_present");
    }
    let r = bash(&funcs, &prelude, "resolve_image && echo \"image $IMAGE\"");
    (r, loaded.exists())
}

#[test]
fn an_engine_that_cannot_answer_is_not_taken_for_a_missing_image() {
    // A failed inspect that is not "No such image" (no permission, no
    // engine, a template error) must not lead to a docker load, which
    // would move the name off an image that is there.
    let d = tempfile::tempdir().unwrap();
    let (r, loaded) = resolve_run(
        d.path(),
        "permission denied while trying to connect to the docker API at unix:///var/run/docker.sock",
    );
    assert!(!loaded, "docker load ran: {} {}", r.out, r.err);
    assert!(!r.ok, "{}", r.out);
    assert!(
        r.err.contains("could not tell whether") && r.err.contains("permission denied"),
        "{}",
        r.err
    );
}

#[test]
fn no_such_image_loads_the_archive() {
    let d = tempfile::tempdir().unwrap();
    let (r, loaded) = resolve_run(
        d.path(),
        "Error response from daemon: No such image: lanternfish/daemon:0.1.0",
    );
    assert!(r.ok, "{} {}", r.out, r.err);
    assert!(loaded, "docker load was not run: {}", r.out);
    assert!(
        r.out.contains("image lanternfish/daemon:0.1.0"),
        "{}",
        r.out
    );
}

// ------------------------------------------------- 5b. the image commit

#[test]
fn the_image_commit_is_named_and_a_different_checkout_is_warned_about() {
    let prelude = "IMAGE=lanternfish/daemon:0.1.0 HERE=/nonexistent\n\
        docker() { printf '134bf69399e377eaf58865b1da9459664d42fde0\\n'; }\n\
        checkout_commit() { printf 'ec4cff491354aaaaaaaaaaaaaaaaaaaaaaaaaaaa\\n'; }\n";
    let r = bash(&["image_commit", "note_image"], prelude, "note_image");
    assert!(r.ok, "{}", r.err);
    assert!(
        r.out
            .contains("image: lanternfish/daemon:0.1.0 (commit 134bf69399e3)"),
        "{}",
        r.out
    );
    assert!(
        r.out.contains("differs from this checkout (ec4cff491354)"),
        "{}",
        r.out
    );
    let prelude = prelude.replace(
        "ec4cff491354aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "134bf69399e377eaf58865b1da9459664d42fde0",
    );
    let r = bash(&["image_commit", "note_image"], &prelude, "note_image");
    assert!(
        r.out.contains("(commit 134bf69399e3)") && !r.out.contains("differs"),
        "{}",
        r.out
    );
}

// ------------------------------------------------------------ 6. --help

fn qs(args: &[&str]) -> std::process::Output {
    Command::new("/bin/bash")
        .arg(root().join("ops/quickstart/quickstart.sh"))
        .args(args)
        .env("HOME", "/nonexistent")
        .output()
        .unwrap()
}

#[test]
fn help_exits_zero_on_stdout_and_a_bad_command_does_not() {
    for args in [&["--help"][..], &["-h"], &["help"], &["up", "--help"]] {
        let o = qs(args);
        assert_eq!(o.status.code(), Some(0), "{args:?}");
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(
            out.contains("quickstart.sh up --repos DIR"),
            "{args:?}: {out}"
        );
        assert!(o.stderr.is_empty(), "{args:?}");
    }
    assert_eq!(qs(&[]).status.code(), Some(2));
    assert_eq!(qs(&["bogus"]).status.code(), Some(1));
}

// ------------------------------------------- 7. the name it tells you to run

fn qs_as(args: &[&str], cmd: Option<&str>) -> String {
    let mut c = Command::new("/bin/bash");
    c.arg(root().join("ops/quickstart/quickstart.sh"))
        .args(args)
        .env("HOME", "/nonexistent")
        .env_remove("LF_QUICKSTART_CMD");
    if let Some(v) = cmd {
        c.env("LF_QUICKSTART_CMD", v);
    }
    String::from_utf8_lossy(&c.output().unwrap().stderr).into_owned()
}

#[test]
fn through_the_installed_wrapper_it_names_the_wrapper() {
    // The installer's wrapper sets LF_QUICKSTART_CMD=lanternfish-quickstart:
    // the commands it prints are then the ones the installer names.
    let err = qs_as(&["up", "--bogus"], Some("lanternfish-quickstart"));
    assert!(err.contains("(see lanternfish-quickstart --help)"), "{err}");
    // Run directly, it names its own path.
    let err = qs_as(&["up", "--bogus"], None);
    assert!(err.contains("quickstart.sh --help)"), "{err}");
    // Any other value is ignored, not printed.
    let err = qs_as(&["up", "--bogus"], Some("rm -rf ~; lanternfish-quickstart"));
    assert!(err.contains("quickstart.sh --help)"), "{err}");
    assert!(!err.contains("rm -rf"), "{err}");
}

// ------------------------------------------------- 8. GitHub SSH clone

#[test]
fn a_github_ssh_url_names_the_https_form() {
    for (u, want) in [
        (
            "git@github.com:acme/widgets.git",
            "https://github.com/acme/widgets.git",
        ),
        (
            "ssh://git@github.com/acme/widgets.git",
            "https://github.com/acme/widgets.git",
        ),
        (
            "git@github.com:acme/widgets",
            "https://github.com/acme/widgets",
        ),
    ] {
        let o = qs(&["up", "--url", u]);
        assert_eq!(o.status.code(), Some(1), "{u}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains(want), "{u}: {err}");
        assert!(!err.contains("only https:// URLs"), "{u}: {err}");
    }
    // The generic refusal is unchanged for another scheme.
    let o = qs(&["up", "--url", "git://example.test/r.git"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("only https:// URLs"));
}

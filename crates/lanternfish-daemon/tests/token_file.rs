//! R46: the daemon treats the static token file (`auth.static_tokens`) as
//! hostile input. `run` and `check-config`, and only they, parse it, both
//! through `Config::check_startup_files` (the function `run` builds its
//! authenticator with), so the two give the same verdict, and neither
//! quotes the file: a parse error gives serde_json's category with a line
//! and column, an unusable entry its index with a fixed reason. The other
//! commands that load the config (`healthcheck`, `backup`) only read its
//! bytes, as before, and do not depend on its content; `openapi`,
//! `restore` and `reset-clock-mark` do not read it at all (R43,
//! `offline_commands`). The same holds for a GitHub App private key.
//!
//! `run` fails right after loading the config, before it binds or opens
//! anything, so these runs start no server.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use lanternfish_server::principal::token_hash_hex;

#[path = "../../lanternfish-server/tests/support/token_cases.rs"]
mod token_cases;

use token_cases::{Case, MARKER, cases};

fn private(p: &Path, body: &[u8]) {
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// A static-mode config naming `tokens` (the shape of `openapi_daemon`'s).
fn config(dir: &Path, tokens: &Path) -> std::path::PathBuf {
    let p = dir.join("lanternfish.toml");
    std::fs::write(
        &p,
        format!(
            r#"
data_dir = "{data}"
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "{tokens}"
[[host]]
id = "local"
kind = "plain_git"
base_url = "file:///srv/git"
[[principal]]
id = "alice"
"#,
            data = dir.join("data").display(),
            tokens = tokens.display(),
        ),
    )
    .unwrap();
    p
}

fn daemon(args: &[&str], cfg: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
        .args(args)
        .arg("--config")
        .arg(cfg)
        .output()
        .unwrap()
}

fn good_tokens() -> Vec<u8> {
    format!(
        r#"{{"tokens":[{{"blake3":"{}","principal":{{"id":"alice"}}}}]}}"#,
        token_hash_hex("t")
    )
    .into_bytes()
}

#[test]
fn run_and_check_config_refuse_a_hostile_token_file_alike_without_quoting_it() {
    let d = tempfile::tempdir().unwrap();
    let tokens = d.path().join("tokens.json");
    let cfg = config(d.path(), &tokens);
    let mut all = cases();
    // The checked secret reader's cap, before the parser's.
    all.push(Case {
        what: "huge",
        bytes: [vec![b' '; 4 << 20], MARKER.as_bytes().to_vec()].concat(),
        want: "is larger than 4194304 bytes",
    });
    for Case { what, bytes, want } in all {
        private(&tokens, &bytes);
        let mut verdicts = Vec::new();
        for cmd in ["run", "check-config"] {
            let out = daemon(&[cmd], &cfg);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{what}, {cmd}: {stderr}");
            assert!(out.stdout.is_empty(), "{what}, {cmd}: {stdout}");
            assert!(!stderr.contains(MARKER), "{what}, {cmd}: {stderr}");
            assert!(!stderr.contains("FAKESECRET"), "{what}, {cmd}: {stderr}");
            assert!(
                stderr.contains("auth.static_tokens"),
                "{what}, {cmd}: {stderr}"
            );
            assert!(
                stderr.contains(want),
                "{what}, {cmd}: want {want:?}, got {stderr}"
            );
            verdicts.push((out.status.code(), stderr.to_string()));
        }
        // The same function, so the same verdict and the same words.
        assert_eq!(verdicts[0], verdicts[1], "{what}");
        // The printer reads no token file (R43): it still prints.
        let out = daemon(&["openapi"], &cfg);
        assert!(
            out.status.success(),
            "{what}, openapi: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains(MARKER),
            "{what}"
        );
    }
}

/// `healthcheck`, `backup`, `restore` and `reset-clock-mark` do not
/// depend on the token file's content: with each hostile file they end
/// exactly as with a good one (here each fails for its own reason: no
/// `[ops]` listener, no store, no backup), and print no marker. Each run
/// gets a fresh directory, so no run sees state another left; paths are
/// replaced before comparing. (The byte-level checks `healthcheck` and
/// `backup` make of a secret file, owner, mode and the 4 MiB cap, are
/// unchanged and not exercised here; `restore` and `reset-clock-mark`
/// read no secret.)
#[test]
fn other_commands_do_not_depend_on_the_token_file() {
    let outcome = |cmd: &str, tokens_body: &[u8]| -> (Option<i32>, String, String) {
        let d = tempfile::tempdir().unwrap();
        let tokens = d.path().join("tokens.json");
        private(&tokens, tokens_body);
        let cfg = config(d.path(), &tokens);
        let out_file = d.path().join("store.bak");
        let missing = d.path().join("no-such.bak");
        let out = match cmd {
            "backup" => daemon(&["backup", "--out", out_file.to_str().unwrap()], &cfg),
            "restore" => daemon(&["restore", "--from", missing.to_str().unwrap()], &cfg),
            _ => daemon(&[cmd], &cfg),
        };
        let mut text = (
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        );
        // Both spellings of the directory (macOS links /var to /private/var).
        let mut dirs = vec![d.path().display().to_string()];
        if let Ok(c) = d.path().canonicalize() {
            dirs.insert(0, c.display().to_string());
        }
        for dir in dirs {
            text.0 = text.0.replace(&dir, "<dir>");
            text.1 = text.1.replace(&dir, "<dir>");
        }
        (out.status.code(), text.0, text.1)
    };
    for cmd in ["healthcheck", "backup", "restore", "reset-clock-mark"] {
        let good = outcome(cmd, &good_tokens());
        assert!(!good.2.contains("token file"), "{cmd}: {}", good.2);
        for Case { what, bytes, .. } in cases() {
            let got = outcome(cmd, &bytes);
            assert!(
                !got.1.contains(MARKER) && !got.2.contains(MARKER),
                "{what}, {cmd}: {} {}",
                got.1,
                got.2
            );
            assert!(!got.2.contains("token file"), "{what}, {cmd}: {}", got.2);
            assert_eq!(got, good, "{what}, {cmd}");
        }
    }
}

/// A GitHub App private key: `check-config` parses it with the function
/// `run` uses at start, so a malformed key fails both alike, and neither
/// quotes it. `healthcheck` does not parse it.
#[test]
fn a_malformed_github_app_key_fails_run_and_check_config_alike() {
    let d = tempfile::tempdir().unwrap();
    let tokens = d.path().join("tokens.json");
    private(&tokens, &good_tokens());
    let key = d.path().join("app.pem");
    let cfg = d.path().join("gh.toml");
    std::fs::write(
        &cfg,
        format!(
            r#"
data_dir = "{data}"
roles = ["sync"]
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "{tokens}"
[[host]]
id = "gh"
kind = "github"
base_url = "https://api.github.example.test"
[host.sync_identity]
cred_kind = "github_app"
secret = "file:{key}"
[host.github]
app_id = "Iv23liEXAMPLE"
deployment = "cloud"
git_base = "https://github.example.test"
[[host.github.org]]
login = "acme"
id = 100
"#,
            data = d.path().join("data").display(),
            tokens = tokens.display(),
            key = key.display(),
        ),
    )
    .unwrap();
    let bad_keys = [
        ("no PEM at all", format!("{MARKER}_appkey\n")),
        (
            "a PEM block that is not a key",
            format!("-----BEGIN PRIVATE KEY-----\n{MARKER}appkey\n-----END PRIVATE KEY-----\n"),
        ),
        (
            "an RSA block with a bad body",
            format!(
                "-----BEGIN RSA PRIVATE KEY-----\nAAAA{MARKER}\n-----END RSA PRIVATE KEY-----\n"
            ),
        ),
    ];
    for (what, body) in bad_keys {
        private(&key, body.as_bytes());
        let mut verdicts = Vec::new();
        for cmd in ["run", "check-config"] {
            let out = daemon(&[cmd], &cfg);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{what}, {cmd}: {stderr}");
            assert!(out.stdout.is_empty(), "{what}, {cmd}: {stdout}");
            assert!(!stderr.contains(MARKER), "{what}, {cmd}: {stderr}");
            assert!(!stderr.contains("FAKESECRET"), "{what}, {cmd}: {stderr}");
            assert!(
                stderr.contains("host gh: the App private key"),
                "{what}, {cmd}: {stderr}"
            );
            verdicts.push((out.status.code(), stderr.to_string()));
        }
        assert_eq!(verdicts[0], verdicts[1], "{what}");
        let out = daemon(&["healthcheck"], &cfg);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("App private key"), "{what}: {stderr}");
        assert!(!stderr.contains(MARKER), "{what}: {stderr}");
    }
}

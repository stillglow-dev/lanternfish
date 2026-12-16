//! `lanternfish-daemon openapi --config` (backlog R14): the daemon prints
//! the same OpenAPI description as `lanternfish-server openapi` for the
//! same surface (the config's `serve.arm`, `[index.nav]` and `[history]`
//! `enabled`, the daemon's form of `--history`), naming what
//! its listener serves beside the API from the config. It opens no index,
//! binds nothing and contacts no host (the hosts here do not exist).

use std::path::Path;
use std::process::Command;

use lanternfish_server::openapi::{Listener, describe, describe_listener_text};
use lanternfish_server::toolset::Toolset;
use serde_json::Value;

fn config(dir: &Path, nav: bool) -> std::path::PathBuf {
    config_with(dir, nav, false)
}

fn config_with(dir: &Path, nav: bool, history: bool) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let tokens = dir.join("tokens.json");
    std::fs::write(&tokens, "{\"tokens\":[]}").unwrap();
    std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut t = format!(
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
    );
    if nav {
        t.push_str("[index.nav]\nenabled = true\n");
    }
    if history {
        t.push_str("[history]\nenabled = true\n");
    }
    let p = dir.join(format!("nav{nav}-history{history}.toml"));
    std::fs::write(&p, t).unwrap();
    p
}

fn without_info(mut v: Value) -> Value {
    v.as_object_mut().unwrap().remove("info");
    v
}

#[test]
fn the_daemon_prints_the_server_document_for_its_surface() {
    let d = tempfile::tempdir().unwrap();
    for (nav, history) in [(false, false), (true, false), (false, true), (true, true)] {
        let cfg = config_with(d.path(), nav, history);
        let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
            .args(["openapi", "--config"])
            .arg(&cfg)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "nav {nav}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout).unwrap();
        let t = Toolset::default()
            .with_nav(nav)
            .unwrap()
            .with_history(history)
            .unwrap();
        let l = Listener {
            ui: false,
            resource_metadata: false,
        };
        // Exactly the library's document for this listener.
        assert_eq!(text, describe_listener_text(&t, Some(&l)), "nav {nav}");
        // And, but for `info`, exactly what `lanternfish-server openapi`
        // prints for the same arm and nav (its tests pin that to
        // `describe`).
        let got: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            without_info(got.clone()),
            without_info(describe(&t)),
            "nav {nav}"
        );
        let surface = &got["info"]["x-lanternfish-surface"];
        assert_eq!(surface["arm"], "default");
        assert_eq!(surface["nav"], nav);
        assert_eq!(
            surface.get("history").is_some(),
            history,
            "history {history}"
        );
        assert_eq!(surface["ui"], false);
        assert_eq!(surface["resource_metadata"], false);
        let desc = got["info"]["description"].as_str().unwrap();
        assert!(desc.contains("the browser UI is off"), "{desc}");
        assert!(desc.contains("is not served"), "{desc}");
        assert!(!desc.contains("/auth/callback"), "{desc}");
    }
    // A config that does not parse prints nothing.
    let bad = d.path().join("bad.toml");
    std::fs::write(
        &bad,
        std::fs::read_to_string(config(d.path(), false))
            .unwrap()
            .replace("[serve]", "[serv]"),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
        .args(["openapi", "--config"])
        .arg(&bad)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}

// R43 below: the printer is a pure function of the config's surface
// settings, and no command that reads a config quotes it in an error.

fn daemon(args: &[&str], cfg: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
        .args(args)
        .arg("--config")
        .arg(cfg)
        .env_remove("LF_R43_UNSET_SECRET")
        .output()
        .unwrap()
}

fn printed(cfg: &Path) -> Value {
    let out = daemon(&["openapi"], cfg);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// A minimal surface config, with none of the files it names present.
fn surface(dir: &Path, extra: &str) -> std::path::PathBuf {
    let p = dir.join("surface.toml");
    std::fs::write(
        &p,
        format!(
            r#"
data_dir = "{data}"
[serve]
listen = "127.0.0.1:0"
[auth]
static_tokens = "{missing}"
mode = "static"
{extra}
"#,
            data = dir.join("data").display(),
            missing = dir.join("no-such-tokens.json").display(),
        ),
    )
    .unwrap();
    p
}

/// The surface config without its static token file line, for OIDC.
fn oidc_base(cfg: &Path) -> String {
    std::fs::read_to_string(cfg)
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with("static_tokens"))
        .map(|l| format!("{l}\n"))
        .collect()
}

#[test]
fn a_config_error_never_quotes_a_value_on_any_command() {
    let d = tempfile::tempdir().unwrap();
    let base = std::fs::read_to_string(config(d.path(), false)).unwrap();
    let cases = [
        (
            "malformed line",
            "FAKESECRET_r43_malformed",
            base.replace(
                "mode = \"static\"",
                "mode = \"static\"\ntoken = FAKESECRET_r43_malformed oops",
            ),
            "TOML syntax error at line ",
        ),
        (
            "unknown key",
            "FAKESECRET_r43_unknown",
            base.replace(
                "mode = \"static\"",
                "mode = \"static\"\nbogus_token = \"FAKESECRET_r43_unknown\"",
            ),
            "(key auth.bogus_token): unknown field `bogus_token`",
        ),
        (
            "bad typed value",
            "FAKESECRET_r43_listen",
            base.replace(
                "listen = \"127.0.0.1:0\"",
                "listen = \"FAKESECRET_r43_listen:1\"",
            ),
            "(key serve.listen): invalid value",
        ),
        (
            "bad secret handle",
            "FAKESECRET_r43_handle",
            format!("{base}[ops]\nlisten = \"127.0.0.1:0\"\ntoken = \"FAKESECRET_r43_handle\"\n"),
            "(key ops.token): invalid value",
        ),
        (
            "wrong type",
            "FAKESECRET_r43_type",
            base.replace("[serve]", "roles = \"FAKESECRET_r43_type\"\n[serve]"),
            "(key roles): invalid type",
        ),
        (
            "integer key",
            "FAKESECRET_r43_int",
            format!("{base}[serve.in_flight]\ninteractive = \"FAKESECRET_r43_int\"\n"),
            "(key serve.in_flight.interactive): invalid type",
        ),
        (
            "enum key",
            "FAKESECRET_r43_enum",
            base.replace(
                "listen = \"127.0.0.1:0\"",
                "listen = \"127.0.0.1:0\"\ntransport = \"FAKESECRET_r43_enum\"",
            ),
            "(key serve.transport): unknown variant",
        ),
    ];
    for (what, planted, text, want) in cases {
        let cfg = d.path().join("planted.toml");
        std::fs::write(&cfg, &text).unwrap();
        assert!(text.contains(planted), "{what}");
        // `run` fails on the parse, before anything binds or opens.
        for cmd in ["run", "check-config", "openapi"] {
            let out = daemon(&[cmd], &cfg);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{what}, {cmd}: {stderr}");
            assert!(!stdout.contains(planted), "{what}, {cmd}: {stdout}");
            assert!(!stderr.contains(planted), "{what}, {cmd}: {stderr}");
            assert!(stderr.contains(want), "{what}, {cmd}: {stderr}");
            assert!(stderr.contains("line "), "{what}, {cmd}: {stderr}");
            assert!(out.stdout.is_empty(), "{what}, {cmd}: {stdout}");
        }
    }
}

/// R43's property for TOML syntax errors: the message is built from the
/// parser's fixed descriptions, never from the input. That rests on
/// `toml_parser` and `toml_datetime` (pinned only by `Cargo.lock`), so a
/// marker is planted in each kind of syntax error and must never be
/// printed: a dependency update that starts quoting input fails here.
#[test]
fn a_toml_syntax_error_never_quotes_the_input() {
    const M: &str = "FAKESECRET_r43_sweep";
    let d = tempfile::tempdir().unwrap();
    let base = std::fs::read_to_string(config(d.path(), false)).unwrap();
    let long = "A".repeat(200_000);
    let lines = [
        ("unterminated string", format!("token = \"{M}")),
        (
            "unterminated multi-line string",
            format!("token = \"\"\"{M}"),
        ),
        ("unterminated literal string", format!("token = '{M}")),
        ("bad escape", format!("token = \"{M}\\q\"")),
        ("bad unicode escape", format!("token = \"\\uZZZZ{M}\"")),
        (
            "control character in a string",
            format!("token = \"{M}\u{1}\""),
        ),
        ("bad number", format!("token = 12_{M}")),
        ("bad hex number", format!("token = 0x{M}")),
        ("bad exponent", format!("token = 1e+{M}")),
        ("bad date", format!("token = 1979-05-27T{M}")),
        ("bad month", format!("token = 1979-13-01T00:00:00{M}")),
        ("duplicate key, planted value", format!("mode = \"{M}\"")),
        ("duplicate key, planted key", format!("{M} = 1\n{M} = 2")),
        ("dotted key over a value", format!("mode.{M} = 1")),
        ("bare token line", M.to_string()),
        ("bare token value", format!("token = {M}")),
        ("bad key character", format!("{M}! = 1")),
        ("unterminated table header", format!("[{M}")),
        (
            "unterminated inline table",
            format!("token = {{ a = \"{M}\""),
        ),
        ("unterminated array", format!("token = [\"{M}\"")),
        (
            "very long line, marker last",
            format!("token = \"{long}{M}\" oops"),
        ),
        ("very long line, marker first", format!("token = {M}{long}")),
    ];
    for (what, line) in lines {
        let text = base.replace("mode = \"static\"", &format!("mode = \"static\"\n{line}"));
        assert!(text.contains(M), "{what}");
        let cfg = d.path().join("sweep.toml");
        std::fs::write(&cfg, &text).unwrap();
        for cmd in ["run", "check-config", "openapi"] {
            let out = daemon(&[cmd], &cfg);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{what}, {cmd}: {stderr}");
            assert!(out.stdout.is_empty(), "{what}, {cmd}: {stdout}");
            assert!(!stderr.contains(M), "{what}, {cmd}: {stderr}");
            assert!(!stderr.contains("FAKESECRET"), "{what}, {cmd}: {stderr}");
            assert!(stderr.contains("line "), "{what}, {cmd}: {stderr}");
            // Nothing of the long line comes back either.
            assert!(!stderr.contains("AAAAAAAA"), "{what}, {cmd}: {stderr}");
        }
    }
}

#[test]
fn the_printer_reads_no_secret_file_and_no_environment() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    // An `env:` secret that is not set, a token file that does not exist,
    // a CA file that does not exist and a secret file readable by all:
    // `check-config` refuses this config, the printer does not read them.
    let loose = d.path().join("loose-secret");
    std::fs::write(&loose, "x").unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
    for extra in [
        "[ops]\nlisten = \"127.0.0.1:0\"\ntoken = \"env:LF_R43_UNSET_SECRET\"\n".to_string(),
        format!(
            "[ops]\nlisten = \"127.0.0.1:0\"\ntoken = \"file:{}\"\n",
            loose.display()
        ),
    ] {
        let cfg = surface(d.path(), &extra);
        let check = daemon(&["check-config"], &cfg);
        assert!(!check.status.success(), "{extra}");
        let got = printed(&cfg);
        let l = Listener {
            ui: false,
            resource_metadata: false,
        };
        let want: Value =
            serde_json::from_str(&describe_listener_text(&Toolset::default(), Some(&l))).unwrap();
        assert_eq!(got, want, "{extra}");
    }
}

#[test]
fn the_printer_still_refuses_invalid_surface_settings() {
    let d = tempfile::tempdir().unwrap();
    // Roles without `serve`: no query listener binds, so there is no API
    // to describe (`run` skips the listener).
    let cfg = surface(d.path(), "");
    let text = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("roles = [\"sync\", \"index\"]\n{text}")).unwrap();
    let out = daemon(&["openapi"], &cfg);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("roles does not include \"serve\""),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for (serve, want) in [
        ("arm = \"no_such_arm\"\n", "no_such_arm"),
        (
            "arm = \"search_ranked1\"\n[serve.rank]\nenabled = false\n",
            "ranked order",
        ),
        ("[serve.rank]\nprofile = \"open\"\n", "open_note"),
    ] {
        let cfg = surface(d.path(), "");
        let text = std::fs::read_to_string(&cfg).unwrap().replace(
            "listen = \"127.0.0.1:0\"\n",
            &format!("listen = \"127.0.0.1:0\"\n{serve}"),
        );
        std::fs::write(&cfg, text).unwrap();
        let out = daemon(&["openapi"], &cfg);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{serve}: {stderr}");
        assert!(out.stdout.is_empty(), "{serve}");
        assert!(stderr.contains(want), "{serve}: {stderr}");
    }
    // An unusable auth.oidc.resource is refused, as the server refuses it.
    let cfg = surface(d.path(), "");
    let text = oidc_base(&cfg).replace(
        "mode = \"static\"",
        "mode = \"oidc\"\n[auth.oidc]\nissuer = \"https://idp.example\"\naudience = \"lf\"\n\
         principal_prefix = \"idp:\"\nresource = \"not a url\"",
    );
    std::fs::write(&cfg, text).unwrap();
    let out = daemon(&["openapi"], &cfg);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("auth.oidc.resource"));
}

#[test]
fn ui_and_oidc_resource_on_end_to_end() {
    let d = tempfile::tempdir().unwrap();
    let cfg = surface(d.path(), "");
    let text = oidc_base(&cfg)
        .replace(
            "listen = \"127.0.0.1:0\"\n",
            "listen = \"127.0.0.1:0\"\n[serve.ui]\nenabled = true\n\
             public_url = \"https://lf.example\"\n[serve.ui.oidc]\nclient_id = \"lf-ui\"\nscopes = [\"openid\"]\n\
             client_secret = \"env:LF_R43_UNSET_SECRET\"\n",
        )
        .replace(
            "mode = \"static\"",
            &format!(
                "mode = \"oidc\"\n[auth.oidc]\nissuer = \"https://idp.example\"\n\
                 audience = \"lf\"\nprincipal_prefix = \"idp:\"\n\
                 resource = \"https://lf.example/mcp\"\nca_file = \"{}\"",
                d.path().join("no-such-ca.pem").display()
            ),
        );
    std::fs::write(&cfg, text).unwrap();
    let got = printed(&cfg);
    let l = Listener {
        ui: true,
        resource_metadata: true,
    };
    let want: Value =
        serde_json::from_str(&describe_listener_text(&Toolset::default(), Some(&l))).unwrap();
    assert_eq!(got, want);
    let surface = &got["info"]["x-lanternfish-surface"];
    assert_eq!(surface["ui"], true);
    assert_eq!(surface["resource_metadata"], true);
    let desc = got["info"]["description"].as_str().unwrap();
    assert!(desc.contains("the browser UI is on"), "{desc}");
    assert!(desc.contains("is served"), "{desc}");
    assert!(
        desc.contains("/auth/callback) on this listener, under their own session sign-in"),
        "{desc}"
    );
}

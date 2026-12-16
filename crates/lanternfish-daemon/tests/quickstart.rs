//! The `published_loopback` transport's `check-config` rules (design
//! `install.md` §3.2 rules 1–8, test plan §8.1 item 7), over the config
//! `quickstart init` generates turned into that transport (the quick start
//! now serves TLS; the transport stays for configs operators write): the
//! shape is accepted, every rule refuses its own breach with its own
//! message, `check-config` prints the warning, and the daemon's `bound`
//! line carries the transport with a `published_loopback` warning at
//! start. Localhost only.

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use lanternfish_daemon::config::Config;
use lanternfish_daemon::quickstart::{self, CONFIG_FILE, CONTAINER_CONF, InitOpts};
use serde_json::Value;

struct World {
    dir: tempfile::TempDir,
    conf: PathBuf,
}

/// A generated quick-start config (one local repo) whose secrets are where
/// the test can read them.
fn world() -> World {
    use std::os::unix::fs::DirBuilderExt;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let conf = dir.path().join("conf");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&conf)
        .unwrap();
    let scan = r#"{"format":1,"repos":[{"path":"api","git_dir":"api/.git","bare":false}],"skipped":[],"done":true}"#;
    quickstart::init(
        &InitOpts {
            conf: conf.clone(),
            port: 8765,
            local: true,
            git_port: 9418,
            urls: Vec::new(),
            disk_floor_gb: 0,
            rotate_token: false,
            conf_mount: conf.clone(),
            data_dir: dir.path().join("data"),
        },
        &mut scan.as_bytes(),
    )
    .unwrap();
    // The generated TLS config, served as published_loopback instead.
    let p = conf.join(CONFIG_FILE);
    let t = std::fs::read_to_string(&p).unwrap();
    let (a, b) = (
        t.find("[serve]\n").unwrap(),
        t.find("[serve.ui]\n").unwrap(),
    );
    let t = format!(
        "{}[serve]\n{LISTEN}\n{TRANSPORT}{NOTE}{DEV}\n{}",
        &t[..a],
        &t[b..]
    )
    .replace("public_url = \"https://127.0.0.1:8765\"", PUBLIC);
    common::private_file(&p, &t);
    World { dir, conf }
}

impl World {
    fn text(&self) -> String {
        std::fs::read_to_string(self.conf.join(CONFIG_FILE)).unwrap()
    }
}

fn check(text: &str) -> Result<(), String> {
    Config::parse(text)
        .and_then(|c| c.validate())
        .map_err(|e| format!("{e:#}"))
}

/// `text` with `from` replaced (which must occur exactly once).
fn edit(text: &str, from: &str, to: &str) -> String {
    assert_eq!(text.matches(from).count(), 1, "{from:?} in\n{text}");
    text.replace(from, to)
}

fn refused(text: &str, what: &str, want: &[&str]) {
    let e = check(text).expect_err(what);
    for w in want {
        assert!(e.contains(w), "{what}: {w:?} not in: {e}");
    }
}

const LISTEN: &str = "listen = \"0.0.0.0:18765\"";
const NOTE: &str = "published_loopback_note = \"lanternfish quick start: compose publishes 127.0.0.1:8765 only\"\n";
const DEV: &str = "allow_dev_tokens_on_network = true\n";
const PUBLIC: &str = "public_url = \"http://127.0.0.1:8765\"";
const TRANSPORT: &str = "transport = \"published_loopback\"\n";

#[test]
fn the_generated_shape_is_accepted() {
    let w = world();
    let t = w.text();
    assert!(!t.contains(CONTAINER_CONF));
    check(&t).unwrap();
    // Loopback and the IPv6 unspecified address are accepted too.
    check(&edit(&t, LISTEN, "listen = \"127.0.0.1:18765\"")).unwrap();
    check(&edit(&t, LISTEN, "listen = \"[::]:18765\"")).unwrap();
    check(&edit(&t, LISTEN, "listen = \"[::1]:18765\"")).unwrap();
    // `localhost` and `[::1]` are loopback public URLs as well.
    check(&edit(&t, PUBLIC, "public_url = \"http://localhost:8765\"")).unwrap();
    // Without the UI, rule 5 has nothing to check.
    check(&edit(&t, "enabled = true", "enabled = false")).unwrap();
}

#[test]
fn every_rule_refuses_its_breach() {
    let w = world();
    let t = w.text();
    // Rule 1: static tokens only.
    refused(
        &edit(&t, "mode = \"static\"", "mode = \"oidc\""),
        "oidc",
        &["published_loopback", "oidc"],
    );
    // Rule 2: the opt-in, off loopback and on it.
    refused(
        &edit(&t, DEV, ""),
        "no dev-token opt-in",
        &["allow_dev_tokens_on_network = true"],
    );
    refused(
        &edit(
            &edit(&t, DEV, "allow_dev_tokens_on_network = false\n"),
            LISTEN,
            "listen = \"127.0.0.1:18765\"",
        ),
        "no dev-token opt-in on loopback",
        &["published_loopback", "allow_dev_tokens_on_network = true"],
    );
    // Rule 3: loopback or unspecified only.
    for addr in ["203.0.113.5:18765", "10.0.0.5:18765", "[fd00::5]:18765"] {
        refused(
            &edit(&t, LISTEN, &format!("listen = \"{addr}\"")),
            addr,
            &["needs a loopback or unspecified serve.listen"],
        );
    }
    // Rule 4: a note, not blank.
    refused(
        &edit(&t, NOTE, ""),
        "no note",
        &["needs serve.published_loopback_note"],
    );
    refused(
        &edit(&t, NOTE, "published_loopback_note = \"  \\t \"\n"),
        "blank note",
        &["needs serve.published_loopback_note"],
    );
    // Rule 5: an http:// loopback public URL.
    for u in ["https://127.0.0.1:8765", "https://search.example.test"] {
        refused(
            &edit(&t, PUBLIC, &format!("public_url = \"{u}\"")),
            u,
            &["serve.ui.public_url must be http:// on a loopback host"],
        );
    }
    refused(
        &edit(&t, PUBLIC, "public_url = \"http://search.example.test\""),
        "http on a name",
        &["only allowed on a loopback host"],
    );
    // Rule 6: no allowed_hosts.
    refused(
        &edit(
            &t,
            DEV,
            &format!("{DEV}allowed_hosts = [\"search.example.test\"]\n"),
        ),
        "allowed_hosts",
        &["serve.allowed_hosts must be empty"],
    );
    // Rule 7: not on the ops listener.
    refused(
        &edit(&t, "[ops]\n", &format!("[ops]\n{TRANSPORT}")),
        "ops",
        &["ops.transport = \"published_loopback\" is for the query listener only"],
    );
    // Rule 8: trusted_proxy_note is refused under published_loopback ...
    refused(
        &edit(&t, NOTE, &format!("{NOTE}trusted_proxy_note = \"nginx\"\n")),
        "trusted_proxy_note",
        &["trusted_proxy_note is only read with transport = \"tls_proxy\""],
    );
    // ... and published_loopback_note under every other transport.
    let ours = |tr: &str| edit(&t, TRANSPORT, &format!("transport = \"{tr}\"\n"));
    refused(
        &edit(&ours("loopback"), LISTEN, "listen = \"127.0.0.1:18765\""),
        "loopback",
        &["published_loopback_note is only read with transport = \"published_loopback\""],
    );
    refused(
        &ours("tls"),
        "tls",
        &["published_loopback_note is only read with transport = \"published_loopback\""],
    );
    refused(
        &edit(
            &edit(&ours("tls_proxy"), LISTEN, "listen = \"10.0.0.5:18765\""),
            NOTE,
            &format!("{NOTE}trusted_proxy_note = \"nginx\"\n"),
        ),
        "tls_proxy",
        &["published_loopback_note is only read with transport = \"published_loopback\""],
    );
    // An [ops] table cannot carry the note at all (unknown key).
    assert!(
        check(&edit(&t, "[ops]\n", &format!("[ops]\n{NOTE}"))).is_err(),
        "ops.published_loopback_note"
    );
}

/// `check-config` passes the generated config and prints the warning;
/// `quickstart token` prints exactly the stored token.
#[test]
fn check_config_warns() {
    let w = world();
    let cfg = w.conf.join(CONFIG_FILE);
    let out = Command::new(common::bin())
        .args(["check-config", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    assert!(
        err.contains("warning: serve.transport = \"published_loopback\": plaintext bearer tokens")
            && err.contains("operator guide §1.0"),
        "{err}"
    );
    let out = Command::new(common::bin())
        .args(["quickstart", "token", "--conf"])
        .arg(&w.conf)
        .output()
        .unwrap();
    assert!(out.status.success());
    let tok = std::fs::read_to_string(w.conf.join("secrets/signin.token")).unwrap();
    assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{tok}\n"));
    // Another transport: no such warning.
    let t = edit(
        &edit(&edit(&w.text(), TRANSPORT, ""), NOTE, ""),
        LISTEN,
        "listen = \"127.0.0.1:18765\"",
    );
    let other = w.dir.path().join("loopback.toml");
    common::private_file(&other, &t);
    let out = Command::new(common::bin())
        .args(["check-config", "--config"])
        .arg(&other)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stderr).contains("published_loopback"));
}

/// The query listener's `bound` line names the transport, and a
/// `published_loopback` warning with the note is logged at start.
#[test]
fn bound_carries_the_transport() {
    let _serial = common::serial();
    let w = world();
    // 127.0.0.1:0 (rule 3 accepts loopback): nothing binds off this host.
    let t = edit(
        &edit(&w.text(), LISTEN, "listen = \"127.0.0.1:0\""),
        "listen = \"127.0.0.1:18766\"",
        "listen = \"127.0.0.1:0\"",
    );
    let cfg = w.dir.path().join("run.toml");
    common::private_file(&cfg, &t);
    let mut d = common::spawn(&cfg, &[]);
    d.wait_bound(Duration::from_secs(60));
    let ev = d.events.lock().unwrap().clone();
    let bound = ev
        .iter()
        .find(|v| v["event"] == "bound" && v["listener"] == "query")
        .unwrap();
    assert_eq!(bound["transport"], "published_loopback", "{bound}");
    let warn: Vec<&Value> = ev
        .iter()
        .filter(|v| v["event"] == "published_loopback")
        .collect();
    assert_eq!(warn.len(), 1, "{ev:?}");
    assert_eq!(warn[0]["level"], "warn");
    assert_eq!(
        warn[0]["note"],
        "lanternfish quick start: compose publishes 127.0.0.1:8765 only"
    );
    d.kill9();
    let log = d.log.lock().unwrap().clone();
    for s in ["signin.token", "ops.token"] {
        let v = std::fs::read_to_string(w.conf.join("secrets").join(s)).unwrap();
        assert!(!log.contains(&v), "{s} in the log");
    }
}

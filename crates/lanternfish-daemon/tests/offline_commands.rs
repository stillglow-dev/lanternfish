//! `restore`, `reset-clock-mark` and `unquarantine` run with every daemon
//! process stopped. Under systemd the config names its secrets by
//! credential paths (`/run/credentials/lanternfish.service/…`), which
//! exist only while the service runs, so these commands read no secret:
//! they load the config without its secrets and still make every other
//! check and refusal of their own (the `data_dir` lock, the `data_dir`
//! owner and mode, a backup that is not a sound store).
//!
//! The config here names every kind of secret the reference systemd
//! config has (the static token file, `ops.token`, a host's
//! `sync_identity.secret`, the TLS key) at paths that do not exist, as on
//! a host whose service is stopped; the certificate is real.

mod common;
mod tls_util;

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};

use lanternfish_daemon::restore::{LockMode, lock_data_dir};
use lanternfish_scm::caps::{HostCaps, HostKind};
use lanternfish_scm::guard::GuardMode;
use lanternfish_scm::model::{HostId, HostRepoId, RepoKey, RepoMeta, UnixMillis, Visibility};
use lanternfish_scm::store::{self, HostRecord, RepoState, Store};
use serde_json::Value;

const REPO: &str = "plain/w";

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    config: PathBuf,
}

impl World {
    fn store_path(&self) -> PathBuf {
        store::default_path(&self.data)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(common::bin())
            .args(args)
            .arg("--config")
            .arg(&self.config)
            .output()
            .unwrap()
    }
}

fn key() -> RepoKey {
    RepoKey::new(
        HostId::new("local").unwrap(),
        HostRepoId::new(REPO).unwrap(),
    )
}

/// A `data_dir` (0700) with a store holding one quarantined repository,
/// and a config whose secrets are all missing credential paths.
fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let data = root.join("data");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&data)
        .unwrap();
    let pki = tls_util::pki(&root.join("pki"), &["127.0.0.1", "search.example.test"]);
    // The stopped service's credential directory: absent.
    let creds = root.join("run/credentials/lanternfish.service");
    let config = root.join("lanternfish.toml");
    std::fs::write(
        &config,
        format!(
            r#"
data_dir = "{data}"

[serve]
listen = "127.0.0.1:18765"
transport = "tls"
allowed_hosts = ["search.example.test"]

[serve.tls]
cert_file = "{cert}"
key_file = "{creds}/tls.key"

[ops]
listen = "127.0.0.1:18766"
token = "file:{creds}/ops.token"
transport = "tls"

[auth]
mode = "static"
static_tokens = "{creds}/tokens.json"

[[host]]
id = "local"
kind = "plain_git"
base_url = "https://git.example.test"

[[host]]
id = "gitea"
kind = "gitea"
base_url = "https://gitea.example.test"

[host.sync_identity]
cred_kind = "token"
secret = "file:{creds}/gitea.token"
scopes = ["all"]

[[principal]]
id = "alice"
"#,
            data = data.display(),
            cert = pki.cert.display(),
            creds = creds.display(),
        ),
    )
    .unwrap();
    let w = World {
        _dir: dir,
        root,
        data,
        config,
    };
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(w.store_path().parent().unwrap())
        .unwrap();
    let mut st = Store::open(&w.store_path()).unwrap();
    let now = UnixMillis::now();
    st.upsert_host(
        &HostRecord {
            id: HostId::new("local").unwrap(),
            base_url: "https://git.example.test".into(),
            caps: HostCaps::defaults(HostKind::PlainGit),
            guard_mode: GuardMode::FailClosed,
        },
        now,
    )
    .unwrap();
    st.upsert_repo(
        &RepoMeta {
            key: key(),
            repo_id: REPO.into(),
            clone_url: "https://git.example.test/plain/w.git".into(),
            default_branch: Some("refs/heads/main".into()),
            visibility: Visibility::Private,
            archived: false,
            disabled: false,
            fork_of: None,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        },
        now,
    )
    .unwrap();
    st.set_repo_state(&key(), RepoState::Quarantined, "test", now)
        .unwrap();
    drop(st);
    w
}

fn ok_json(what: &str, out: &Output) -> Value {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{what}: {stderr}");
    assert!(!stderr.contains("secret file"), "{what}: {stderr}");
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{what}: {e}: {}", String::from_utf8_lossy(&out.stdout)))
}

fn refused(what: &str, out: &Output, want: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{what}: succeeded");
    assert!(stderr.contains(want), "{what}: want {want:?}, got {stderr}");
    assert!(!stderr.contains("secret file"), "{what}: {stderr}");
}

#[test]
fn check_config_still_needs_the_secrets() {
    // The world's config is otherwise sound: what stops `check-config`
    // (and `run`) is a missing secret, as on a stopped service.
    let w = world();
    let out = w.run(&["check-config"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("No such file"), "{stderr}");
}

#[test]
fn reset_clock_mark_runs_without_the_secrets() {
    let w = world();
    let before = UnixMillis::now().0;
    let v = ok_json("reset-clock-mark", &w.run(&["reset-clock-mark"]));
    assert!(v["mark_ms"].as_i64().unwrap() >= before, "{v}");
}

#[test]
fn restore_runs_without_the_secrets() {
    let w = world();
    let backup = w.root.join("store.bak");
    store::backup(&w.store_path(), &backup, UnixMillis::now()).unwrap();
    let v = ok_json(
        "restore",
        &w.run(&["restore", "--from", backup.to_str().unwrap()]),
    );
    assert_eq!(v["restored"], w.store_path().display().to_string(), "{v}");
    assert!(v["repos_reset"].as_u64().unwrap() >= 1, "{v}");
}

#[test]
fn unquarantine_runs_without_the_secrets() {
    let w = world();
    let out = w.run(&["unquarantine", REPO]);
    ok_json("unquarantine", &out);
    let st = Store::open(&w.store_path()).unwrap();
    assert_eq!(st.repo(&key()).unwrap().unwrap().state, RepoState::Active);
}

/// The commands' own refusals still fire under the secret-free load.
#[test]
fn their_refusals_still_fire() {
    // A daemon process holds the data_dir lock.
    let w = world();
    let backup = w.root.join("store.bak");
    store::backup(&w.store_path(), &backup, UnixMillis::now()).unwrap();
    {
        let _held = lock_data_dir(&w.data, LockMode::Shared).unwrap();
        for args in [
            &["restore", "--from", backup.to_str().unwrap()][..],
            &["reset-clock-mark"],
            &["unquarantine", REPO],
        ] {
            refused(args[0], &w.run(args), "is held");
        }
    }
    let st = Store::open(&w.store_path()).unwrap();
    assert_eq!(
        st.repo(&key()).unwrap().unwrap().state,
        RepoState::Quarantined,
        "a refusal changed the store"
    );
    drop(st);

    // A backup that is not a sound store.
    let bad = w.root.join("bad.bak");
    std::fs::write(&bad, b"not a store").unwrap();
    refused(
        "restore of a bad backup",
        &w.run(&["restore", "--from", bad.to_str().unwrap()]),
        "is not a sound store backup",
    );

    // A data_dir open to its group.
    std::fs::set_permissions(&w.data, std::fs::Permissions::from_mode(0o750)).unwrap();
    for args in [
        &["restore", "--from", backup.to_str().unwrap()][..],
        &["unquarantine", REPO],
    ] {
        refused(args[0], &w.run(args), "it must be 0700");
    }
}

/// `reset-clock-mark` refuses a `data_dir` that its group or others can
/// read or write, with the same refusal as `restore` and `unquarantine`.
#[test]
fn reset_clock_mark_refuses_an_open_data_dir() {
    for mode in [0o750, 0o720, 0o705, 0o702] {
        let w = world();
        std::fs::set_permissions(&w.data, std::fs::Permissions::from_mode(mode)).unwrap();
        for args in [&["reset-clock-mark"][..], &["unquarantine", REPO]] {
            refused(
                &format!("{} on a {mode:o} data_dir", args[0]),
                &w.run(args),
                "it must be 0700",
            );
        }
    }
}

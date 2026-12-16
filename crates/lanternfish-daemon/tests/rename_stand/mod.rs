//! Shared helpers for the rename-and-recreate tests (R61 B2): local bare
//! repositories reached through an `ext::` remote helper, so the daemon's
//! real advertise and fetch path runs against a scripted host with no
//! network, and one pass of `run_host`.

#![allow(dead_code)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lanternfish_daemon::indexer::Wake;
use lanternfish_daemon::sync::{self, HostSync};
use lanternfish_scm::gitx::GitOptions;
use lanternfish_scm::model::RepoKey;
use lanternfish_scm::store::Store;

/// `git` in `dir` with no user or system config.
pub fn git_in(dir: &Path, args: &[&str]) -> String {
    let o = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "maintenance.auto")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_CONFIG_KEY_1", "gc.auto")
        .env("GIT_CONFIG_VALUE_1", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A bare repository at `<root>/remotes/<path>` whose `main` is one commit
/// holding `token`, replacing whatever was there. Returns the commit id.
pub fn bare_with(root: &Path, path: &str, token: &str) -> String {
    let work = root.join("work").join(path);
    let bare = root.join("remotes").join(path);
    for d in [&work, &bare] {
        if d.exists() {
            std::fs::remove_dir_all(d).unwrap();
        }
        std::fs::create_dir_all(d).unwrap();
    }
    git_in(&work, &["init", "-q", "-b", "main"]);
    std::fs::write(work.join("f.txt"), format!("{token}\n")).unwrap();
    git_in(&work, &["add", "f.txt"]);
    git_in(
        &work,
        &[
            "-c",
            "user.email=t@example.test",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            token,
        ],
    );
    git_in(&bare, &["init", "-q", "--bare"]);
    git_in(
        &work,
        &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
    );
    git_in(&work, &["rev-parse", "HEAD"])
}

/// Move the bare repository at `<root>/remotes/<from>` to `<to>` (a rename
/// on the host: the repository keeps its content).
pub fn rename(root: &Path, from: &str, to: &str) {
    let dst = root.join("remotes").join(to);
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    std::fs::rename(root.join("remotes").join(from), dst).unwrap();
    let w = root.join("work").join(from);
    if w.exists() {
        std::fs::remove_dir_all(w).unwrap();
    }
}

/// Git options (temp dir under `dir`) that send every `<prefix>/<path>`
/// clone URL to the local bare repository `<root>/remotes/<path>`.
/// `prefix` is the clone URLs' common start, without a trailing slash.
pub fn via_local_remotes(dir: &Path, root: &Path, prefix: &str) -> GitOptions {
    let hook = root.join("hook.sh");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nexec git \"$1\" \"{}/$2\"\n",
            root.join("remotes").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut g = GitOptions::new(dir.join("tmp"));
    g.extra_config = vec![
        "protocol.ext.allow=always".into(),
        format!("url.ext::{} %s .insteadOf={prefix}/", hook.display()),
    ];
    g
}

/// One `run_host` pass: its first round (inventory, the drain of due
/// reconciles, the permission round), then stop.
pub fn one_round(hs: &HostSync, store_path: &Path) {
    let wake = Wake::default();
    let stop = AtomicBool::new(false);
    let after = |_: &mut Store| -> anyhow::Result<()> {
        stop.store(true, Ordering::SeqCst);
        Ok(())
    };
    sync::run_host(
        hs,
        store_path,
        &wake,
        &stop,
        Duration::from_millis(10),
        // Short, so a restart's first-round stagger (a tenth of it) is too.
        Duration::from_secs(1),
        &after,
    )
    .unwrap();
}

/// Make `keys` due at once (a push hint or their schedule would).
pub fn make_due(store_path: &Path, keys: &[RepoKey]) {
    let c = rusqlite::Connection::open(store_path).unwrap();
    for k in keys {
        let n = c
            .execute(
                "UPDATE schedule SET next_due = 0 WHERE repo_key = ?1",
                [k.encode()],
            )
            .unwrap();
        assert_eq!(n, 1, "{} has a schedule row", k.encode());
    }
}

/// The stored tip of `refs/heads/main`.
pub fn main_tip(store: &Store, key: &RepoKey) -> Option<String> {
    store
        .ref_tips(key)
        .unwrap()
        .get("refs/heads/main")
        .map(|t| t.oid.as_str().to_string())
}

/// No stored ref of `key` points at `oid`.
pub fn holds_no(store: &Store, key: &RepoKey, oid: &str) -> bool {
    store
        .ref_tips(key)
        .unwrap()
        .values()
        .all(|t| t.oid.as_str() != oid)
}

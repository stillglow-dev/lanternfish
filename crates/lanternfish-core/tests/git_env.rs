//! Hardened git must not inherit environment variables that defeat the
//! `-c protocol.allow=never` allowlist or run commands.
//!
//! `std::env::set_var` is `unsafe` (edition 2024) and racy in a threaded
//! test binary, so the parent test re-runs this binary with the hostile
//! variables set on the child process only; the child (`probe`) does the
//! checks.

use std::path::Path;
use std::process::Command;

use lanternfish_core::git::{HARDENED_CONFIG, git_binary, hardened_git};

const PROBE_VAR: &str = "LANTERNFISH_GIT_ENV_PROBE";

fn ls_remote_ok(mut cmd: Command, url: &str) -> (bool, String) {
    let out = cmd.args(["ls-remote", url]).output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn hostile_environment_is_not_inherited() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("target.git");
    let ok = hardened_git()
        .args(["init", "--bare", "-q"])
        .arg(&repo)
        .status()
        .unwrap();
    assert!(ok.success());
    let marker = dir.path().join("proxy_marker");
    let script = dir.path().join("proxy.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    let ok = Command::new("chmod")
        .arg("+x")
        .arg(&script)
        .status()
        .unwrap();
    assert!(ok.success());

    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "probe", "--nocapture", "--test-threads=1"])
        .env(PROBE_VAR, dir.path())
        .env("GIT_ALLOW_PROTOCOL", "file:https:git")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
        .env("GIT_CONFIG_VALUE_0", "always")
        .env("GIT_CONFIG_PARAMETERS", "'protocol.file.allow'='always'")
        .env("GIT_PROXY_COMMAND", &script)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "probe failed:\n{text}");
    assert!(text.contains("probe checked"), "probe did not run:\n{text}");
}

/// Runs only as the re-executed child of the test above.
#[test]
fn probe() {
    let Some(dir) = std::env::var_os(PROBE_VAR) else {
        return;
    };
    let dir = Path::new(&dir);
    let url = format!("file://{}", dir.join("target.git").display());

    // The attack works on a git that only gets the -c options...
    let mut naive = Command::new(git_binary());
    for c in HARDENED_CONFIG {
        naive.arg("-c").arg(c);
    }
    let (ok, err) = ls_remote_ok(naive, &url);
    assert!(ok, "the hostile environment should defeat -c alone: {err}");

    // ...but not on hardened git.
    let (ok, err) = ls_remote_ok(hardened_git(), &url);
    assert!(!ok, "hardened git allowed file:// through the environment");
    assert!(err.contains("not allowed"), "{err}");

    // GIT_PROXY_COMMAND runs for git:// URLs when inherited...
    let marker = dir.join("proxy_marker");
    let mut naive = Command::new(git_binary());
    for c in HARDENED_CONFIG {
        naive.arg("-c").arg(c);
    }
    let _ = ls_remote_ok(naive, "git://example.invalid/x.git");
    assert!(marker.exists(), "the proxy probe should run on plain git");
    std::fs::remove_file(&marker).unwrap();
    // ...and never under hardened git.
    let _ = ls_remote_ok(hardened_git(), "git://example.invalid/x.git");
    assert!(
        !dir.join("proxy_marker").exists(),
        "hardened git ran GIT_PROXY_COMMAND"
    );
    println!("probe checked");
}

/// Make a commit on `parent` (none for a root) in the bare repo `dir`.
fn commit(dir: &Path, parent: Option<&str>, msg: &str) -> String {
    let tree = lanternfish_core::git::git_cmd(dir)
        .args(["mktree"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let tree = String::from_utf8(tree.stdout).unwrap();
    let mut cmd = lanternfish_core::git::git_cmd(dir);
    cmd.args(["commit-tree", tree.trim(), "-m", msg]);
    if let Some(p) = parent {
        cmd.args(["-p", p]);
    }
    let out = cmd
        .env("GIT_AUTHOR_NAME", "a")
        .env("GIT_AUTHOR_EMAIL", "a@example.test")
        .env("GIT_COMMITTER_NAME", "a")
        .env("GIT_COMMITTER_EMAIL", "a@example.test")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// R89 (H9 for every git process, not only the history walker): a
/// mirror's `info/grafts` and `refs/replace/*` never change ancestry as
/// hardened git sees it. Plain git, positive control, does follow them.
#[test]
fn grafts_and_replace_refs_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("m.git");
    assert!(
        hardened_git()
            .args(["init", "--bare", "-q"])
            .arg(&repo)
            .status()
            .unwrap()
            .success()
    );
    let a = commit(&repo, None, "a");
    let b = commit(&repo, Some(&a), "b");
    let c = commit(&repo, Some(&b), "c");
    let is_anc = |mut cmd: Command| {
        cmd.args(["merge-base", "--is-ancestor", &a, &c])
            .status()
            .unwrap()
            .success()
    };
    let plain = || {
        let mut cmd = Command::new(git_binary());
        cmd.arg("--git-dir").arg(&repo).env_remove("GIT_GRAFT_FILE");
        cmd
    };
    assert!(is_anc(lanternfish_core::git::git_cmd(&repo)));

    // A grafts file that makes `b` a root.
    std::fs::create_dir_all(repo.join("info")).unwrap();
    std::fs::write(repo.join("info/grafts"), format!("{b}\n")).unwrap();
    assert!(!is_anc(plain()), "plain git should follow the grafts file");
    assert!(
        is_anc(lanternfish_core::git::git_cmd(&repo)),
        "hardened git followed info/grafts"
    );
    std::fs::remove_file(repo.join("info/grafts")).unwrap();

    // A replace ref that swaps `b` for a root commit.
    let r = commit(&repo, None, "replacement");
    assert!(
        lanternfish_core::git::git_cmd(&repo)
            .args(["update-ref", &format!("refs/replace/{b}"), &r])
            .status()
            .unwrap()
            .success()
    );
    let mut p = plain();
    p.env_remove("GIT_NO_REPLACE_OBJECTS");
    assert!(!is_anc(p), "plain git should follow the replace ref");
    assert!(
        is_anc(lanternfish_core::git::git_cmd(&repo)),
        "hardened git followed refs/replace"
    );
}

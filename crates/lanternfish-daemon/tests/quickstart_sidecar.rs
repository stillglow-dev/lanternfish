//! The quick start's git sidecar (`ops/quickstart/compose.repos.yaml`,
//! service `git`) serves every branch and tag of every repository, whatever
//! the repository's own config hides. `git daemon` runs `upload-pack`,
//! which honours `uploadpack.hideRefs` and `transfer.hideRefs` from the
//! repository's config: without an override those refs are never fetched,
//! never indexed, and nothing says so. A repository that hides `HEAD` loses
//! its default branch, and one that hides `refs` looks empty.
//!
//! The test reads the sidecar's `command:` from the compose file, points
//! `/repos` and the port at a temp dir and a free port, runs it with the
//! host's git (not the image's), and lists and fetches every fixture over
//! `git://` with protocol v0 and v2. Without Docker; localhost only.

mod common;

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn git() -> Command {
    let mut c = Command::new(lanternfish_core::git::git_binary());
    lanternfish_core::git::scrub_env(&mut c);
    c.env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000");
    c
}

fn run(args: &[&str]) -> String {
    let out = git().args(args).output().expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// The `git` service's `command:` in `compose.repos.yaml` (a flow sequence
/// of quoted strings, so JSON).
fn sidecar_command() -> Vec<String> {
    let text = std::fs::read_to_string(root().join("ops/quickstart/compose.repos.yaml")).unwrap();
    let mut in_git = false;
    let mut found = Vec::new();
    for l in text.lines() {
        if l.starts_with("  ") && !l.starts_with("   ") && l.trim_end().ends_with(':') {
            in_git = l.trim() == "git:";
            continue;
        }
        if in_git && let Some(rest) = l.trim().strip_prefix("command: ") {
            let v: Value = serde_json::from_str(rest).expect("command: is a JSON array");
            found.push(
                v.as_array()
                    .expect("array")
                    .iter()
                    .map(|s| s.as_str().expect("string").to_string())
                    .collect::<Vec<_>>(),
            );
        }
    }
    assert_eq!(found.len(), 1, "one command: in the git service");
    found.pop().unwrap()
}

/// The sidecar's arguments with `/repos` and the port rewritten.
fn localise(cmd: &[String], repos: &Path, port: u16) -> Vec<String> {
    let mut seen = [false; 3];
    let out: Vec<String> = cmd
        .iter()
        .map(|a| match a.as_str() {
            "--base-path=/repos" => {
                seen[0] = true;
                format!("--base-path={}", repos.display())
            }
            "--port=9418" => {
                seen[1] = true;
                format!("--port={port}")
            }
            "/repos" => {
                seen[2] = true;
                repos.display().to_string()
            }
            _ => a.clone(),
        })
        .collect();
    assert_eq!(
        seen, [true; 3],
        "the sidecar command changed shape: {cmd:?}"
    );
    assert!(
        out.iter().any(|a| a == "--listen=127.0.0.1"),
        "the sidecar must listen on 127.0.0.1: {cmd:?}"
    );
    out
}

struct Sidecar {
    child: Child,
    port: u16,
}

impl Sidecar {
    fn start(cmd: &[String], repos: &Path) -> Self {
        for _ in 0..20 {
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut c = git();
            {
                use std::os::unix::process::CommandExt;
                c.process_group(0);
            }
            let child = c
                .args(localise(cmd, repos, port))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("git daemon");
            let mut s = Sidecar { child, port };
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = s.child.try_wait() {
                    break;
                }
                if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                    return s;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        panic!("the sidecar command did not start");
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        common::kill_group(&mut self.child);
    }
}

/// A working copy with `main` (HEAD), `side` and tag `v1`, then `config`
/// added to its own `.git/config` (`key value` pairs, in order).
fn repo(dir: &Path, name: &str, config: &[(&str, &str)]) {
    let p = dir.join(name);
    let p = p.to_str().unwrap();
    run(&["-c", "init.defaultBranch=main", "init", "-q", p]);
    std::fs::write(dir.join(name).join("f.txt"), format!("{name}\n")).unwrap();
    run(&["-C", p, "add", "f.txt"]);
    run(&["-C", p, "commit", "-qm", "c"]);
    run(&["-C", p, "branch", "side"]);
    run(&["-C", p, "tag", "v1"]);
    for (k, v) in config {
        run(&["-C", p, "config", "--add", k, v]);
    }
}

const EVERYTHING: &str = "HEAD->refs/heads/main HEAD refs/heads/main refs/heads/side refs/tags/v1";

/// `ls-remote --symref` as one line: `HEAD->target` for the symref, then
/// every advertised name.
fn advertised(url: &str, version: u8) -> String {
    let out = run(&[
        "-c",
        &format!("protocol.version={version}"),
        "ls-remote",
        "--symref",
        url,
    ]);
    out.lines()
        .map(|l| {
            let mut f = l.split_whitespace();
            match (f.next(), f.next(), f.next()) {
                (Some("ref:"), Some(t), Some(_)) => format!("HEAD->{t}"),
                (Some(_), Some(n), None) => n.to_string(),
                _ => panic!("ls-remote line {l:?}"),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn the_sidecar_serves_refs_a_repository_hides() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let repos = dir.path().join("repos");
    std::fs::create_dir(&repos).unwrap();
    let cases: &[(&str, &[(&str, &str)])] = &[
        ("plain", &[]),
        // receive-only: never affects a fetch (the control).
        ("receive", &[("receive.hideRefs", "refs/heads/side")]),
        ("upload", &[("uploadpack.hideRefs", "refs/heads/side")]),
        ("transfer", &[("transfer.hideRefs", "refs/heads/side")]),
        ("caret", &[("uploadpack.hideRefs", "^refs/heads/side")]),
        ("tags", &[("transfer.hideRefs", "refs/tags")]),
        ("all", &[("uploadpack.hideRefs", "refs")]),
        ("head-upload", &[("uploadpack.hideRefs", "HEAD")]),
        ("head-transfer", &[("transfer.hideRefs", "HEAD")]),
        (
            "head-and-all",
            &[("transfer.hideRefs", "HEAD"), ("transfer.hideRefs", "refs")],
        ),
        // The repository's own negation, then more specific patterns after
        // it: git lets the last matching entry win.
        (
            "negated-then-specific",
            &[
                ("transfer.hideRefs", "!refs/"),
                ("transfer.hideRefs", "refs/heads/side"),
                ("uploadpack.hideRefs", "refs/heads/side/"),
                ("uploadpack.hideRefs", "!HEAD"),
                ("uploadpack.hideRefs", "HEAD"),
            ],
        ),
        // Fetches switched off in the repository's own config (git
        // daemon's per-repository override, which the sidecar forbids).
        ("no-upload-pack", &[("daemon.uploadpack", "false")]),
        // Through an included file, relative to the repository's config.
        ("include", &[("include.path", "../../include.cfg")]),
    ];
    std::fs::write(
        repos.join("include.cfg"),
        "[uploadpack]\n\thideRefs = refs/heads/side\n\thideRefs = HEAD\n",
    )
    .unwrap();
    for (name, config) in cases {
        repo(&repos, name, config);
    }
    // A bare repository, as the scan also finds them.
    let bare = repos.join("bare.git");
    run(&[
        "-c",
        "init.defaultBranch=main",
        "init",
        "-q",
        "--bare",
        bare.to_str().unwrap(),
    ]);
    run(&[
        "-C",
        repos.join("plain").to_str().unwrap(),
        "push",
        "-q",
        bare.to_str().unwrap(),
        "main",
        "side",
        "v1",
    ]);
    run(&[
        "--git-dir",
        bare.to_str().unwrap(),
        "config",
        "uploadpack.hideRefs",
        "refs/heads/side",
    ]);

    let sidecar = Sidecar::start(&sidecar_command(), &repos);
    let names: Vec<&str> = cases.iter().map(|(n, _)| *n).chain(["bare.git"]).collect();
    let mut wrong = Vec::new();
    for name in &names {
        let url = format!("git://127.0.0.1:{}/{name}", sidecar.port);
        for v in [0, 2] {
            let got = advertised(&url, v);
            if got != EVERYTHING {
                wrong.push(format!("{name} (protocol v{v}): {got:?}"));
            }
        }
        // And a fetch gets them, as the daemon's does.
        let mirror = dir.path().join(format!("m-{name}"));
        let m = mirror.to_str().unwrap();
        run(&["init", "-q", "--bare", m]);
        run(&[
            "--git-dir",
            m,
            "fetch",
            "-q",
            &url,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ]);
        let got = run(&["--git-dir", m, "for-each-ref", "--format=%(refname)"]);
        let got: Vec<&str> = got.lines().collect();
        if got != ["refs/heads/main", "refs/heads/side", "refs/tags/v1"] {
            wrong.push(format!("{name} (fetch): {got:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "refs the sidecar did not serve ({} of {} repositories):\n{}",
        names
            .iter()
            .filter(|n| wrong.iter().any(|w| w.starts_with(&format!("{n} "))))
            .count(),
        names.len(),
        wrong.join("\n")
    );
}

/// R175 round 3: a submodule of a recursive clone is served from its own
/// git directory (`<super>/.git/modules/<name>`), and a clone nested in a
/// working copy from its own: the scan finds both, `init`'s entries name
/// them, and the sidecar's fetch of each URL brings every branch and tag.
#[test]
fn the_sidecar_serves_submodules_and_nested_clones() {
    use lanternfish_daemon::quickstart;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir(&src).unwrap();
    repo(&src, "lib", &[]);
    repo(&src, "super", &[]);
    let file = |n: &str| format!("file://{}", src.join(n).display());
    let sup = src.join("super");
    let sp = sup.to_str().unwrap();
    run(&[
        "-c",
        "protocol.file.allow=always",
        "-C",
        sp,
        "submodule",
        "add",
        "-q",
        &file("lib"),
        "lib",
    ]);
    run(&["-C", sp, "commit", "-qm", "sub"]);
    run(&["-C", sp, "tag", "-f", "v1"]);
    run(&["-C", sp, "branch", "-f", "side"]);
    let repos = dir.path().join("repos");
    std::fs::create_dir(&repos).unwrap();
    let at = |p: &str| repos.join(p).to_str().unwrap().to_string();
    run(&[
        "-c",
        "protocol.file.allow=always",
        "clone",
        "-q",
        "--recurse-submodules",
        &file("super"),
        &at("super"),
    ]);
    run(&["clone", "-q", &file("lib"), &at("super/vendor")]);
    for p in ["super", "super/vendor"] {
        // Every branch of the source, as the sidecar test's fixtures.
        run(&["-C", &at(p), "branch", "-q", "side", "origin/side"]);
    }
    run(&["-C", &at("super/lib"), "branch", "-q", "-f", "main", "HEAD"]);
    run(&[
        "-C",
        &at("super/lib"),
        "branch",
        "-q",
        "side",
        "origin/side",
    ]);

    let report = quickstart::scan(&repos, None).unwrap();
    let sidecar = Sidecar::start(&sidecar_command(), &repos);
    let mut skipped = Vec::new();
    let entries = quickstart::local_entries(&report, sidecar.port, &mut skipped);
    assert!(skipped.is_empty(), "{skipped:?}");
    let mut got: Vec<(&str, &str)> = entries
        .iter()
        .map(|e| {
            (
                e.path.as_str(),
                e.url.rsplit_once(&format!(":{}/", sidecar.port)).unwrap().1,
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            ("super", "super/.git"),
            ("super/lib", "super/.git/modules/lib"),
            ("super/vendor", "super/vendor/.git"),
        ]
    );
    for e in &entries {
        let mirror = dir.path().join(format!("m-{}", e.path.replace('/', "-")));
        let m = mirror.to_str().unwrap();
        run(&["init", "-q", "--bare", m]);
        run(&[
            "--git-dir",
            m,
            "fetch",
            "-q",
            &e.url,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ]);
        let refs = run(&["--git-dir", m, "for-each-ref", "--format=%(refname)"]);
        let refs: Vec<&str> = refs.lines().collect();
        assert_eq!(
            refs,
            ["refs/heads/main", "refs/heads/side", "refs/tags/v1"],
            "{}",
            e.path
        );
    }
}

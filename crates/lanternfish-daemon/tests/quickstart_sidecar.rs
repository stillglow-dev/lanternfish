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

// ------------------------------------------- scan, init, sync, index, search

/// One `up`: the scan of `repos` piped into `init` (the script's flags),
/// then the daemon's sync and index over the config `init` wrote, with
/// the sidecar serving `repos`. The data directory is kept between runs,
/// as `down` and `up` keep it.
struct Up {
    lines: Vec<String>,
    cfg: lanternfish_daemon::config::Config,
}

fn up(repos: &Path, work: &Path, port: u16) -> Up {
    use lanternfish_daemon::quickstart;
    let report = quickstart::scan_with(repos, None, Some(repos)).unwrap();
    let conf = work.join("conf");
    if !conf.exists() {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&conf)
            .unwrap();
    }
    let opts = quickstart::InitOpts {
        conf: conf.clone(),
        port: 8765,
        local: true,
        git_port: port,
        urls: Vec::new(),
        disk_floor_gb: 1,
        rotate_token: false,
        conf_mount: conf.clone(),
        data_dir: work.join("data"),
    };
    let json = serde_json::to_string(&report).unwrap();
    let s = quickstart::init(&opts, &mut json.as_bytes()).unwrap();
    let text = std::fs::read_to_string(conf.join(quickstart::CONFIG_FILE)).unwrap();
    let cfg = lanternfish_daemon::config::Config::parse(&text).unwrap();
    cfg.validate().unwrap();
    Up {
        lines: quickstart::summary_lines(&s),
        cfg,
    }
}

/// Sync every repository once (as the daemon's first round does), sweep
/// permissions, index; then every `(repo, ref)` holding `marker`, and each
/// served repository's default branch.
fn sync_index_search(cfg: &lanternfish_daemon::config::Config, markers: &[&str]) -> Served {
    use lanternfish_daemon::identity::{self, NoResolver};
    use lanternfish_daemon::indexer::{Indexer, IndexerConfig};
    use lanternfish_daemon::sync::{HostSync, inventory, plain_budget, plain_perm_sweep, revive};
    use lanternfish_scm::driver::SyncLoop;
    use lanternfish_scm::gitx::GitCred;
    use lanternfish_scm::model::UnixMillis;
    use lanternfish_scm::reconcile::Reconciler;
    use lanternfish_scm::schedule::Scheduler;
    use lanternfish_scm::store::{Sinks, Store};
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let hs = HostSync::from_config(cfg, &cfg.hosts[0]).unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, cfg, &NoResolver, UnixMillis::now()).unwrap();
    let now = UnixMillis::now();
    let keys = inventory(&mut store, &hs, now).unwrap();
    revive(&mut store, &keys, now).unwrap();
    let wake = lanternfish_daemon::indexer::Wake::default();
    let mut lp = SyncLoop {
        reconciler: Reconciler {
            host: hs.host(),
            identity: &hs.identity,
            policy: &hs.policy,
            advertiser: &hs.advertiser,
            fetcher: &hs.fetcher,
            cred: GitCred::none(),
            cfg: hs.reconcile,
            hook: None,
            pr_sources: None,
            location: None,
        },
        scheduler: Scheduler::new(hs.schedule, 1),
        budget: plain_budget().unwrap(),
    };
    for k in &keys {
        lp.scheduler.add_repo(k, now);
    }
    let sinks = Sinks {
        refs: &wake,
        repos: &wake,
        acl: &wake,
    };
    let r = lp.tick(&mut store, &sinks, now, 1000).unwrap();
    assert!(r.failed.is_empty(), "{r:?}");
    plain_perm_sweep(&mut store, &hs, UnixMillis::now()).unwrap();
    identity::apply(&mut store, cfg, &NoResolver, UnixMillis::now()).unwrap();
    let mut icfg = IndexerConfig::from_config(cfg);
    icfg.disk_floor_bytes = 0;
    let mut ix = Indexer::with_free_space(icfg, Box::new(|_| Some(u64::MAX)));
    ix.run_once(&store).unwrap();
    let held: Vec<String> = ix
        .last_isolated
        .iter()
        .map(|i| format!("{} {:?}", i.repo_id, i.cause))
        .collect();
    let snap = lanternfish_index::Snapshot::open(&cfg.index_dir(), None).unwrap();
    let rec = lanternfish_index::snapshot::read_record(&cfg.index_dir())
        .unwrap()
        .unwrap();
    let manifest = lanternfish_index::snapshot::read_manifest_copy(&cfg.index_dir(), &rec)
        .unwrap()
        .unwrap();
    let defaults = manifest
        .repos
        .iter()
        .map(|r| (r.repo_id.clone(), r.default_branch.clone()))
        .collect();
    let hits = markers
        .iter()
        .map(|m| {
            let q = lanternfish_core::Query {
                id: "q".into(),
                class: lanternfish_core::QueryClass::C1,
                pattern: (*m).into(),
                is_regex: false,
                case_sensitive: true,
                filters: Default::default(),
                k: None,
            };
            let opts = lanternfish_core::SearchOpts {
                exhaustive: true,
                ..Default::default()
            };
            let got = snap.search(&q, &opts).unwrap();
            assert!(got.complete);
            let mut at: Vec<(String, String)> =
                got.hits.into_iter().map(|h| (h.repo, h.ref_name)).collect();
            at.sort();
            at.dedup();
            at
        })
        .collect();
    Served {
        held,
        defaults,
        hits,
    }
}

struct Served {
    held: Vec<String>,
    defaults: std::collections::BTreeMap<String, String>,
    hits: Vec<Vec<(String, String)>>,
}

impl Served {
    /// Whether `marker` number `i` is found in `repo` on its served
    /// default branch, which a search without refs covers.
    fn on_default(&self, i: usize, repo: &str) -> bool {
        self.defaults
            .get(repo)
            .is_some_and(|d| self.hits[i].contains(&(repo.to_string(), d.clone())))
    }
}

/// R175 round 5 (team-lead's D, the review's M1 and probe p6): a real
/// `--recurse-submodules` clone, through the scan, `init`, the sidecar's
/// own command, the daemon's sync and the index. Every submodule checkout
/// is a detached HEAD: the submodule is searched on a branch the scan
/// chose, at its checked-out commit. After the everyday update (`git pull`
/// and `git submodule update`), the checked-out commit is on no local
/// branch: the submodule is counted (`detached_head`), and running the
/// printed remedy makes the new code searched on its default branch.
/// Then the user switches to a branch and runs up again: HEAD wins.
#[test]
fn a_recursive_clone_is_indexed_and_searched_whatever_its_submodules_check_out() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir(&src).unwrap();
    repo(&src, "lib", &[]);
    repo(&src, "super", &[]);
    let lib = src.join("lib");
    let lp = lib.to_str().unwrap();
    std::fs::write(lib.join("lib.go"), "func LibOnlyMarker() {}\n").unwrap();
    run(&["-C", lp, "add", "lib.go"]);
    run(&["-C", lp, "commit", "-qm", "marker"]);
    let file = |n: &str| format!("file://{}", src.join(n).display());
    let sp = src.join("super");
    let sp = sp.to_str().unwrap();
    let allow = ["-c", "protocol.file.allow=always"];
    run(&[
        allow[0],
        allow[1],
        "-C",
        sp,
        "submodule",
        "add",
        "-q",
        &file("lib"),
        "lib",
    ]);
    run(&["-C", sp, "commit", "-qm", "sub"]);
    let repos = dir.path().join("repos");
    std::fs::create_dir(&repos).unwrap();
    let sup = repos.join("super");
    let sup_s = sup.to_str().unwrap().to_string();
    run(&[
        allow[0],
        allow[1],
        "clone",
        "-q",
        "--recurse-submodules",
        &file("super"),
        &sup_s,
    ]);
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let sidecar = Sidecar::start(&sidecar_command(), &repos);
    let markers = ["LibOnlyMarker", "NewLibMarker"];

    // 1. Right after the clone: the submodule's HEAD is detached at the tip
    // of its main. Nothing is counted and the marker is found on main.
    let u = up(&repos, &work, sidecar.port);
    assert!(
        u.lines.iter().any(|l| l.contains("not searched: 0;")),
        "{:#?}",
        u.lines
    );
    let s = sync_index_search(&u.cfg, &markers);
    assert!(s.held.is_empty(), "held: {:?}", s.held);
    assert_eq!(
        s.defaults.get("local/super/lib").map(String::as_str),
        Some("refs/heads/main")
    );
    assert!(s.on_default(0, "local/super/lib"), "{:?}", s.hits);
    assert!(s.hits[1].is_empty());

    // 2. Upstream moves on: lib gets a commit, super records it, and the
    // clone updates as usual. The checked-out commit is on no local
    // branch: counted with its remedy, and an answer says it is not
    // complete instead of finding nothing.
    std::fs::write(lib.join("new.go"), "func NewLibMarker() {}\n").unwrap();
    run(&["-C", lp, "add", "new.go"]);
    run(&["-C", lp, "commit", "-qm", "new"]);
    run(&[
        allow[0],
        allow[1],
        "-C",
        sp,
        "submodule",
        "update",
        "-q",
        "--remote",
        "lib",
    ]);
    run(&["-C", sp, "commit", "-qam", "bump"]);
    run(&["-C", &sup_s, "pull", "-q", "--no-rebase"]);
    run(&[
        allow[0],
        allow[1],
        "-C",
        &sup_s,
        "submodule",
        "update",
        "-q",
    ]);
    assert!(
        sup.join("lib/new.go").exists(),
        "the new code is checked out"
    );
    let u = up(&repos, &work, sidecar.port);
    let line = u
        .lines
        .iter()
        .find(|l| l.starts_with("skipped: super/lib (detached_head: "))
        .unwrap_or_else(|| panic!("the submodule is not counted: {:#?}", u.lines));
    assert!(
        u.lines.iter().any(|l| l.contains("not searched: 1;")),
        "{:#?}",
        u.lines
    );
    assert_eq!(u.cfg.quickstart.as_ref().map(|q| q.skipped), Some(1));
    let s = sync_index_search(&u.cfg, &markers);
    assert!(s.held.is_empty(), "held: {:?}", s.held);
    assert!(s.on_default(0, "local/super/lib"), "{:?}", s.hits);
    assert!(s.hits[1].is_empty(), "{:?}", s.hits);

    // 3. The printed remedy, run as printed, then up again: nothing is
    // counted, and the new code is found on the submodule's default branch.
    let cmd = line
        .split('`')
        .find(|c| c.contains(" branch -f "))
        .unwrap_or_else(|| panic!("no command in {line:?}"));
    let out = Command::new("sh").args(["-c", cmd]).output().unwrap();
    assert!(out.status.success(), "{cmd}: {out:?}");
    let u = up(&repos, &work, sidecar.port);
    assert!(
        u.lines.iter().any(|l| l.contains("not searched: 0;")),
        "{:#?}",
        u.lines
    );
    assert!(u.cfg.quickstart.is_none());
    let s = sync_index_search(&u.cfg, &markers);
    let branch = s.defaults["local/super/lib"].clone();
    assert_ne!(
        branch, "refs/heads/main",
        "the default moved to the remedy's branch"
    );
    assert!(s.on_default(1, "local/super/lib"), "{:?}", s.hits);
    assert!(s.on_default(0, "local/super/lib"), "{:?}", s.hits);

    // 4. The user switches the submodule to a branch of their own and runs
    // up again: no default is written, and the checked-out branch (the
    // sidecar's HEAD) becomes the default, not the one written before.
    run(&[
        "-C",
        &sup.join("lib").to_string_lossy(),
        "switch",
        "-q",
        "-c",
        "work",
    ]);
    let u = up(&repos, &work, sidecar.port);
    assert!(u.lines.iter().any(|l| l.contains("not searched: 0;")));
    let s = sync_index_search(&u.cfg, &markers);
    assert_eq!(
        s.defaults.get("local/super/lib").map(String::as_str),
        Some("refs/heads/work")
    );
    assert!(s.on_default(1, "local/super/lib"), "{:?}", s.hits);

    // 5. Detached again (`git submodule update` leaves a checkout already
    // at the recorded commit alone, so detach it as a later update would):
    // a branch at the commit is written as the default again, by name
    // order the remedy's, and the defaults written before leave nothing
    // stale.
    run(&[
        "-C",
        &sup.join("lib").to_string_lossy(),
        "checkout",
        "-q",
        "--detach",
    ]);
    let u = up(&repos, &work, sidecar.port);
    assert!(u.lines.iter().any(|l| l.contains("not searched: 0;")));
    let s = sync_index_search(&u.cfg, &markers);
    assert_eq!(s.defaults.get("local/super/lib"), Some(&branch));
    assert!(s.on_default(1, "local/super/lib"), "{:?}", s.hits);
}

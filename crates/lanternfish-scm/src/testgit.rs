//! Test-only fixture remotes: bare repos built with plumbing (no worktree,
//! no push), a fixed synthetic identity at `@example.test`, and fixed
//! dates, through the hardened git helpers.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::gitx::GitOptions;

pub fn opts(scratch: &Path) -> GitOptions {
    let mut o = GitOptions::new(scratch);
    o.extra_config.push("protocol.file.allow=always".into());
    o
}

/// The fixed synthetic identity (and, unless the caller dated the command,
/// fixed dates): a fixture never depends on the machine's git configuration
/// or host name (git refuses to guess an identity on a host without a
/// domain).
pub(crate) fn ident(cmd: &mut Command) -> &mut Command {
    let dated = cmd
        .get_envs()
        .any(|(k, _)| k == std::ffi::OsStr::new("GIT_COMMITTER_DATE"));
    if dated {
        return cmd
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.test");
    }
    cmd.env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
}

fn run(mut cmd: Command, stdin: Option<&[u8]>) -> String {
    ident(&mut cmd)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn git");
    if let Some(b) = stdin {
        child.stdin.take().unwrap().write_all(b).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{:?}: {}",
        cmd.get_args().collect::<Vec<_>>(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A bare fixture remote.
#[derive(Debug, Clone)]
pub struct Remote {
    pub dir: PathBuf,
    counter: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Remote {
    pub fn init(dir: &Path) -> Self {
        Self::init_with(dir, &[])
    }

    /// A bare fixture remote whose refs live in reftable, not in files:
    /// ref names are not file paths there, so a name near git's limits
    /// fits whatever the platform's `PATH_MAX` (1,024 bytes on macOS).
    /// Use it in place of [`Remote::init`], never after it: `git init` on
    /// an existing repo rewrites `config` without `extensions.refStorage`,
    /// which turns it back into a files-backend repo.
    pub fn init_reftable(dir: &Path) -> Self {
        let r = Self::init_with(dir, &["--ref-format=reftable"]);
        let mut c = r.git();
        c.args(["rev-parse", "--show-ref-format"]);
        assert_eq!(run(c, None), "reftable", "{}", dir.display());
        r
    }

    fn init_with(dir: &Path, extra: &[&str]) -> Self {
        std::fs::create_dir_all(dir).unwrap();
        let mut cmd = lanternfish_core::git::hardened_git();
        cmd.args(["init", "-q", "--bare", "-b", "main"])
            .args(extra)
            .arg(dir);
        run(cmd, None);
        Self {
            dir: dir.to_path_buf(),
            counter: Default::default(),
        }
    }

    pub fn url(&self) -> String {
        format!("file://{}", self.dir.display())
    }

    fn git(&self) -> Command {
        lanternfish_core::git::git_cmd(&self.dir)
    }

    /// A new commit (unique content) on top of `parent`.
    pub fn commit(&self, parent: Option<&str>) -> String {
        let n = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut h = self.git();
        h.args(["hash-object", "-w", "--stdin"]);
        let blob = run(
            h,
            Some(format!("content {n} {}\n", self.dir.display()).as_bytes()),
        );
        let mut t = self.git();
        t.arg("mktree");
        let tree = run(
            t,
            Some(format!("100644 blob {blob}\tf{n}.txt\n").as_bytes()),
        );
        let mut c = self.git();
        c.args(["commit-tree", &tree, "-m", &format!("c{n}")]);
        if let Some(p) = parent {
            c.args(["-p", p]);
        }
        run(c, None)
    }

    /// A new root commit with committer (and author) date `unix` seconds.
    pub fn commit_dated(&self, unix: i64) -> String {
        let n = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut h = self.git();
        h.args(["hash-object", "-w", "--stdin"]);
        let blob = run(h, Some(format!("dated {n} {unix}\n").as_bytes()));
        let mut t = self.git();
        t.arg("mktree");
        let tree = run(
            t,
            Some(format!("100644 blob {blob}\td{n}.txt\n").as_bytes()),
        );
        let mut c = self.git();
        c.args(["commit-tree", &tree, "-m", &format!("d{n}")])
            .env("GIT_COMMITTER_DATE", format!("{unix} +0000"))
            .env("GIT_AUTHOR_DATE", format!("{unix} +0000"));
        run(c, None)
    }

    pub fn set(&self, name: &str, oid: &str) {
        let mut c = self.git();
        c.args(["update-ref", name, oid]);
        run(c, None);
    }

    pub fn delete(&self, name: &str) {
        let mut c = self.git();
        c.args(["update-ref", "-d", name]);
        run(c, None);
    }

    /// Advance `name` by one commit (creating it from nothing if absent).
    pub fn advance(&self, name: &str) -> String {
        let parent = self.tip(name);
        let c = self.commit(parent.as_deref());
        self.set(name, &c);
        c
    }

    /// Annotated tag object `name` pointing at `target` (returns the tag oid).
    pub fn annotated_tag(&self, name: &str, target: &str) -> String {
        let short = name.strip_prefix("refs/tags/").unwrap();
        let mut c = self.git();
        c.args(["tag", "-f", "-a", "-m", "t", short, target]);
        run(c, None);
        self.tip(name).unwrap()
    }

    pub fn tip(&self, name: &str) -> Option<String> {
        let mut c = self.git();
        c.args(["rev-parse", "-q", "--verify", name]);
        let out = c.stderr(Stdio::null()).output().unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim().to_string())
    }

    /// Every head and tag with its (unpeeled) oid.
    pub fn refs(&self) -> BTreeMap<String, String> {
        let mut c = self.git();
        c.args([
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads/",
            "refs/tags/",
        ]);
        run(c, None)
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| {
                let (n, o) = l.split_once(' ').unwrap();
                (n.to_string(), o.to_string())
            })
            .collect()
    }
}

/// Whether `oid` and everything it reaches is present in `dir`.
pub fn connected(dir: &Path, oid: &str) -> bool {
    let mut c = lanternfish_core::git::git_cmd(dir);
    c.args(["rev-list", "--objects", "--quiet", oid])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c.status().map(|s| s.success()).unwrap_or(false)
}

/// A localhost TCP listener that accepts connections and never answers
/// (a stalled or hostile `git://` server). Connections are held until the
/// returned guard drops.
pub struct StalledServer {
    pub port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl StalledServer {
    pub fn start() -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let port = l.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut held = Vec::new();
            while !s2.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((c, _)) => held.push(c),
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
                }
            }
        });
        Self {
            port,
            stop,
            thread: Some(thread),
        }
    }

    pub fn url(&self) -> String {
        format!("git://127.0.0.1:{}/stalled.git", self.port)
    }
}

impl Drop for StalledServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

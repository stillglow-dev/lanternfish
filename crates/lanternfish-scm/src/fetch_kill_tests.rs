//! What a git we killed leaves in a mirror, and what is done about it.
//!
//! No test here depends on the moment of a kill. Git is stopped with its
//! ref locks taken and not yet renamed: the `reference-transaction` hook
//! runs at exactly that point ("prepared"), and [`Stop`] installs one that
//! sleeps there. The hook is a member of git's process group, as every
//! helper is.
//!
//! Whether a killed git's ref locks go depends on its version: from 2.54 on
//! it writes its process id beside each ([`Stop::named`]), before that nothing
//! shows whose they are, and they stay until they are stale. The tests pass
//! on both.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::HostError;
use crate::fetch::{
    FetchOutcome, FetcherConfig, HardenedFetcher, MirrorHandle, RefFetcher, mirror_dir,
};
use crate::gitx::GitCred;
use crate::model::{HostId, HostRepoId, RepoKey};
use crate::testgit::{Remote, opts};

/// Over this, the mirror is over its cap; the fixture's objects are far
/// below it, what [`Stop::OVER_CAP`] writes is far above.
pub(crate) const CAP: u64 = 1 << 20;

/// What a git from 2.54 on has on disk for `refs/heads/main` in the three
/// moments when its lock does not say whose it is, as scripts for
/// [`Stop::arm`]: git is stopped with both files written, and they are put
/// back to that moment.
pub(crate) const MOMENTS_WITHOUT_PID: [(&str, &str); 3] = [
    (
        "the lock is made, its pid file is not",
        r#": >"$M/refs/heads/main.lock"; rm -f "$M/refs/heads/main~pid.lock""#,
    ),
    (
        "the pid file is made and still empty",
        r#": >"$M/refs/heads/main.lock"; : >"$M/refs/heads/main~pid.lock""#,
    ),
    (
        "the pid file is removed, the lock is not yet renamed",
        r#"rm -f "$M/refs/heads/main~pid.lock""#,
    ),
];

/// `name` is locked in `mirror` and nothing says by whom: there is no pid
/// file, or an empty one. The only locks of its own that a fetch may leave
/// when it is killed. One with any text in its pid file is not such a lock.
pub(crate) fn locked_without_pid(mirror: &Path, name: &str) -> bool {
    let [lock, by] = super::lock_and_pid(mirror, name);
    lock.exists()
        && match std::fs::read(by) {
            Ok(text) => text.is_empty(),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
}

/// A hook that stops git with its ref locks taken, once per [`Stop::arm`].
pub(crate) struct Stop {
    dir: PathBuf,
    mirror: PathBuf,
}

impl Stop {
    /// Puts the mirror over [`CAP`], so the watchdog kills git only after
    /// the hook was reached. The file is a temporary object file too.
    pub(crate) const OVER_CAP: &str =
        r#"head -c 4194304 /dev/zero >"$M/objects/pack/tmp_idx_Hook01""#;

    /// Starts a helper that a kill of git's process group does not reach: it
    /// has a session of its own before the script goes on. It ends with the
    /// test's directory, or after a minute.
    const OUTSIDE: &str = r#"perl -MPOSIX -e 'my $f = shift; POSIX::setsid(); open F, ">$f"; close F;
        for (1..3000) { last unless -e $f; select undef, undef, undef, 0.02 }' "$H/outside" &
        until [ -e "$H/outside" ]; do sleep 0.01; done"#;

    pub(crate) fn new(root: &Path, mirror: &Path) -> Self {
        let dir = root.join("hooks");
        std::fs::create_dir_all(&dir).unwrap();
        let hook = dir.join("reference-transaction");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nH='{}'\nM='{}'\n\
                 [ \"$1\" = aborted ] && [ -e \"$H/aborted\" ] && . \"$H/aborted\"\n\
                 [ \"$1\" = prepared ] && [ -e \"$H/armed\" ] || exit 0\n\
                 mv \"$H/armed\" \"$H/run\"\n: >\"$H/reached\"\n\
                 find \"$M\" -name '*~pid.lock' -exec grep -qx \"pid $PPID\" {{}} \\; -print | grep -q . && : >\"$H/named\"\n\
                 . \"$H/run\"\nexec sleep 60\n",
                dir.display(),
                mirror.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            dir,
            mirror: mirror.to_path_buf(),
        }
    }

    /// The setting that installs the hook (the last `core.hooksPath` wins).
    pub(crate) fn config(&self) -> String {
        format!("core.hooksPath={}", self.dir.display())
    }

    /// The next ref transaction stops, after running `script` (`$M`: the
    /// mirror, `$H`: a directory of the test, `$PPID`: git, the leader). A
    /// script it writes to `$H/aborted` runs when git has given the
    /// transaction up and let its locks go.
    pub(crate) fn arm(&self, script: &str) {
        for old in ["reached", "named"] {
            let _ = std::fs::remove_file(self.dir.join(old));
        }
        std::fs::write(self.dir.join("armed.new"), format!("{script}\n")).unwrap();
        std::fs::rename(self.dir.join("armed.new"), self.dir.join("armed")).unwrap();
    }

    /// Git was stopped with its locks taken since the last [`Stop::arm`].
    pub(crate) fn reached(&self) -> bool {
        self.dir.join("reached").exists()
    }

    /// The stopped git had written its process id beside its locks.
    pub(crate) fn named(&self) -> bool {
        self.dir.join("named").exists()
    }

    /// Of git's own ref locks, those that stay after a kill.
    pub(crate) fn kept<'a>(&self, own: &[&'a str]) -> Vec<&'a str> {
        if self.named() { vec![] } else { own.to_vec() }
    }

    /// Lock and temporary object files in the mirror, by relative path. A
    /// pid file is listed only where the lock it belongs to is not there.
    pub(crate) fn left(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![self.mirror.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else if name.ends_with(".lock") || name.starts_with("tmp_") {
                    let p = e.path();
                    let p = p.strip_prefix(&self.mirror).unwrap();
                    out.push(p.to_string_lossy().into_owned());
                }
            }
        }
        out.sort();
        let all = out.clone();
        out.retain(|p| {
            p.strip_suffix("~pid.lock")
                .is_none_or(|p| !all.contains(&format!("{p}.lock")))
        });
        out
    }
}

struct Fix {
    d: tempfile::TempDir,
    r: Remote,
    f: HardenedFetcher,
    m: MirrorHandle,
    stop: Stop,
}

impl Fix {
    /// A mirror, and a fetcher with the product's lock age (120 s).
    fn new() -> Self {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        let key = RepoKey::new(HostId::new("plain").unwrap(), HostRepoId::new("k").unwrap());
        let root = d.path().join("mirrors");
        let stop = Stop::new(d.path(), &mirror_dir(&root, &key));
        let mut cfg = FetcherConfig::new(root, opts(&d.path().join("tmp")));
        cfg.git.extra_config.push(stop.config());
        cfg.poll_interval = Duration::from_millis(5);
        let f = HardenedFetcher::new(cfg);
        let m = f.ensure_mirror(&key).unwrap();
        Self { d, r, f, m, stop }
    }

    fn fetch(&self, refs: &[&str]) -> Result<FetchOutcome, HostError> {
        let refs: Vec<String> = refs.iter().map(|s| s.to_string()).collect();
        self.f
            .fetch_refs(&self.m, &self.r.url(), &refs, &GitCred::none(), CAP)
    }

    /// A run that is killed over the cap while git holds its ref locks.
    fn killed_over_cap(&self, refs: &[&str], script: &str) {
        self.stop.arm(&format!("{script}\n{}", Stop::OVER_CAP));
        let got = self.fetch(refs).unwrap();
        assert!(self.stop.reached());
        assert!(
            matches!(&got, FetchOutcome::OverCap(r) if r.contains("during fetch")),
            "{got:?}"
        );
    }

    /// Every scratch file is gone.
    fn no_scratch_left(&self) {
        let left: Vec<_> = std::fs::read_dir(self.d.path().join("tmp"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// The next run: takes the mirror and fetches `refs`. Where the killed
    /// git did not name itself it waits, as for a live writer's lock.
    fn next_run(&self, refs: &[&str]) {
        if !self.stop.named() {
            assert_eq!(fresh_lock(&self.f, &self.m), "mirror has a fresh lock file");
            return;
        }
        let _l = self.f.lock(&self.m).unwrap();
        assert_eq!(self.fetch(refs).unwrap(), FetchOutcome::Done);
        let tips = self.f.local_tips(&self.m).unwrap();
        for r in refs {
            assert!(tips.contains_key(*r));
        }
    }
}

const MAIN: &str = "refs/heads/main";
const MAIN_LOCK: &str = "refs/heads/main.lock";

/// Git from 2.54 on says which locks it took. So the setting reaches it, and
/// the tests below are not passing by the older versions' rule.
#[test]
fn git_names_itself_beside_its_locks_from_2_54_on() {
    let x = Fix::new();
    x.r.advance(MAIN);
    let _l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(&[MAIN], "");
    let mut git = lanternfish_core::git::hardened_git();
    let text = git.arg("--version").output().unwrap().stdout;
    let version = lanternfish_core::git::parse_git_version(&String::from_utf8_lossy(&text));
    assert_eq!(x.stop.named(), version.unwrap() >= (2, 54));
}

/// A git that does not write its process id (here a new one that is told not
/// to): nothing shows whose the lock is. It stays, and the next run waits.
#[test]
fn a_lock_with_no_process_id_beside_it_stays() {
    let mut x = Fix::new();
    x.f.cfg
        .git
        .extra_config
        .push("core.lockfilePid=false".into());
    x.r.advance(MAIN);
    let l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(&[MAIN], "");
    assert!(!x.stop.named());
    assert_eq!(x.stop.left(), [MAIN_LOCK]);
    drop(l);
    x.next_run(&[MAIN]);
}

/// Another process locks one of the refs before git comes to it. Git leaves
/// that ref out and goes on (2.51 gives up), so it is killed holding the
/// others: the foreign lock stays, with a pid file of its own or without.
#[test]
fn a_lock_that_git_passed_over_stays() {
    const REFS: [&str; 3] = ["refs/heads/z0", "refs/heads/z1", "refs/heads/z2"];
    for by in [None, Some("pid 1\n")] {
        let mut x = Fix::new();
        REFS.iter().for_each(|r| drop(x.r.advance(r)));
        let mut others = vec![("refs/heads/z1.lock".to_owned(), String::new())];
        others.extend(by.map(|t| ("refs/heads/z1~pid.lock".to_owned(), t.to_owned())));
        x.f.faults.locks_of_others = others.clone();
        let _l = x.f.lock(&x.m).unwrap();
        x.stop.arm(Stop::OVER_CAP);
        let got = x.fetch(&REFS);
        assert!(x.stop.reached() || got.is_err(), "{got:?}");
        for (name, text) in &others {
            let now = std::fs::read_to_string(x.m.dir.join(name));
            assert_eq!(now.ok().as_ref(), Some(text), "{name}");
        }
        if x.stop.named() {
            assert_eq!(x.stop.left(), ["refs/heads/z1.lock"]);
        }
    }
}

/// The fault: a fetch killed between taking a ref's lock and the rename
/// left `<ref>.lock`, and the next run refused the mirror for 120 s.
#[test]
fn a_fetch_killed_with_its_ref_locks_leaves_nothing_behind() {
    let x = Fix::new();
    x.r.advance(MAIN);
    let l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(&[MAIN], "");
    assert_eq!(x.stop.left(), x.stop.kept(&[MAIN_LOCK]));
    drop(l);
    x.next_run(&[MAIN]);
}

/// The same at the stall limit and at the deadline.
#[test]
fn a_fetch_killed_at_the_stall_limit_or_the_deadline_leaves_nothing_behind() {
    for stall in [true, false] {
        let mut x = Fix::new();
        x.r.advance(MAIN);
        let limit = Duration::from_secs(5);
        if stall {
            x.f.cfg.git.fetch_stall = limit;
        } else {
            x.f.cfg.git.fetch_deadline = limit;
        }
        let l = x.f.lock(&x.m).unwrap();
        x.stop.arm("");
        let e = x.fetch(&[MAIN]).unwrap_err();
        assert!(x.stop.reached(), "{e}");
        let want = if stall { "no object data" } else { "deadline" };
        assert!(
            matches!(&e, HostError::Transient { detail }
                if detail.starts_with("git fetch killed: ") && detail.contains(want)),
            "{e}"
        );
        assert_eq!(x.stop.left(), x.stop.kept(&[MAIN_LOCK]), "stall {stall}");
        drop(l);
        x.next_run(&[MAIN]);
    }
}

/// The same in a reftable mirror, where one lock covers the whole stack.
#[test]
fn a_killed_fetch_into_a_reftable_mirror_leaves_nothing_behind() {
    let x = Fix::new();
    x.r.advance(MAIN);
    let mut mig = lanternfish_core::git::git_cmd(&x.m.dir);
    mig.args(["refs", "migrate", "--ref-format=reftable"]);
    assert!(mig.status().unwrap().success());
    let l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(
        &[MAIN],
        r#"[ -e "$M/reftable/tables.list.lock" ] || rm "$H/reached""#,
    );
    assert_eq!(x.stop.left(), x.stop.kept(&["reftable/tables.list.lock"]));
    drop(l);
    x.next_run(&[MAIN]);
}

/// Only this fetch's locks go: one that was there before stays, and so does
/// one with another name that came during the fetch.
#[test]
fn locks_of_others_stay() {
    const SIDE: &str = "refs/heads/side";
    let x = Fix::new();
    x.r.advance(SIDE);
    let l = x.f.lock(&x.m).unwrap();
    // HEAD names another branch, so this fetch does not need HEAD's lock.
    std::fs::write(x.m.dir.join("HEAD.lock"), "").unwrap();
    std::fs::create_dir_all(x.m.dir.join("refs/heads")).unwrap();
    std::fs::write(x.m.dir.join("refs/heads/before.lock"), "").unwrap();
    x.killed_over_cap(&[SIDE], r#": >"$M/refs/heads/secret-name.lock""#);
    let mut want = vec![
        "HEAD.lock",
        "refs/heads/before.lock",
        "refs/heads/secret-name.lock",
    ];
    want.extend(x.stop.kept(&["refs/heads/side.lock"]));
    assert_eq!(x.stop.left(), want);
    drop(l);
    // They are fresh and not ours: the age rule, with no name in its text.
    assert_eq!(fresh_lock(&x.f, &x.m), "mirror has a fresh lock file");
    assert_eq!(x.stop.left(), want);
}

/// Only locks that were absent before go, only those with exactly git's
/// process id beside them, only regular files, and never through a link, be
/// it a directory of refs or the reftable itself.
#[test]
fn only_new_locks_of_that_git_are_removed_and_no_link_is_followed() {
    use super::{absent_locks, lock_and_pid, remove_locks};
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("m");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(dir.join("refs/heads")).unwrap();
    std::fs::create_dir(&outside).unwrap();
    symlink(&outside, dir.join("refs/heads/link")).unwrap();
    symlink(&outside, dir.join("reftable")).unwrap();
    std::fs::write(dir.join("HEAD"), "ref: refs/heads/new\n").unwrap();
    // A lock and what is in the pid file beside it.
    let lock = |name: &str, by: &str| {
        let [lock, pid] = lock_and_pid(&dir, name);
        std::fs::write(lock, "x").unwrap();
        std::fs::write(pid, by).unwrap();
    };
    let there = |name: &str| lock_and_pid(&dir, name).map(|p| p.symlink_metadata().is_ok());
    const OURS: &str = "pid 1234\n";
    lock("refs/heads/old", OURS);
    std::fs::write(dir.join("refs/heads/oldpid~pid.lock"), OURS).unwrap();
    // Another git's; and files cut short, as by a full disk.
    let others = ["pid 123\n", "pid 12345\n", "pid 1234", "pid 12", ""];
    let others: Vec<_> = (0..).zip(others).collect();
    let mut names = ["new", "old", "oldpid", "dir", "to", "nopid", "link/x"]
        .map(|n| format!("refs/heads/{n}"))
        .to_vec();
    names.extend(others.iter().map(|(i, _)| format!("refs/heads/other{i}")));
    let locks = absent_locks(&dir, &names);

    for name in ["refs/heads/new", "HEAD"] {
        lock(name, OURS);
    }
    let stay = [
        "refs/heads/link/x",
        "reftable/tables.list",
        "refs/heads/dir",
    ];
    lock(stay[0], OURS);
    lock(stay[1], OURS);
    let [d, pid] = lock_and_pid(&dir, stay[2]);
    std::fs::create_dir(d).unwrap();
    std::fs::write(pid, OURS).unwrap();
    let [to, pid] = lock_and_pid(&dir, "refs/heads/to");
    symlink(outside.join("x.lock"), &to).unwrap();
    std::fs::write(pid, OURS).unwrap();
    std::fs::write(dir.join("refs/heads/oldpid.lock"), "x").unwrap();
    std::fs::write(dir.join("refs/heads/nopid.lock"), "x").unwrap();
    for (i, by) in &others {
        lock(&format!("refs/heads/other{i}"), by);
    }
    remove_locks(&dir, &locks, 1234);
    for name in ["refs/heads/new", "HEAD"] {
        assert_eq!(there(name), [false; 2], "{name}");
    }
    let kept = names.iter().map(String::as_str).chain(stay);
    for name in kept.filter(|n| !["refs/heads/new", "refs/heads/nopid"].contains(n)) {
        assert_eq!(there(name), [true; 2], "{name}");
    }
    assert_eq!(there("refs/heads/nopid"), [true, false]);
}

fn fresh_lock(f: &HardenedFetcher, m: &MirrorHandle) -> String {
    match f.lock(m) {
        Err(HostError::Transient { detail }) => detail,
        other => panic!("{other:?}"),
    }
}

/// Another process takes a lock that this fetch never needs while git is
/// stopped at its refs: `packed-refs` always, `HEAD` when it names a branch
/// that is not fetched. Both stay.
#[test]
fn a_lock_this_fetch_cannot_have_taken_stays() {
    const SIDE: &str = "refs/heads/side";
    let x = Fix::new();
    x.r.advance(SIDE);
    let _l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(&[SIDE], r#": >"$M/packed-refs.lock"; : >"$M/HEAD.lock""#);
    let mut want = vec!["HEAD.lock", "packed-refs.lock"];
    want.extend(x.stop.kept(&["refs/heads/side.lock"]));
    assert_eq!(x.stop.left(), want);
}

/// Something else kills git (not its helpers) while it holds its ref locks.
/// It is treated like a git we killed: its helpers are ended, and then what
/// the fetch left goes, ref lock and object file alike.
#[test]
fn a_git_killed_by_something_else_leaves_nothing_behind() {
    let x = Fix::new();
    x.r.advance(MAIN);
    let l = x.f.lock(&x.m).unwrap();
    x.stop.arm(KILL_GIT);
    let e = x.fetch(&[MAIN]).unwrap_err();
    assert!(x.stop.reached(), "{e}");
    assert_eq!(x.stop.left(), x.stop.kept(&[MAIN_LOCK]));
    drop(l);
    x.next_run(&[MAIN]);
}

const KILL_GIT: &str = r#": >"$M/objects/pack/tmp_pack_Hook01"; kill -9 $PPID"#;

/// The same with a helper that lives on: nothing is removed.
#[test]
fn a_live_helper_of_a_git_killed_by_something_else_keeps_its_files() {
    let x = Fix::new();
    x.r.advance(MAIN);
    let _l = x.f.lock(&x.m).unwrap();
    x.stop.arm(&format!("{}\n{KILL_GIT}", Stop::OUTSIDE));
    let e = x.fetch(&[MAIN]).unwrap_err();
    assert!(x.stop.reached(), "{e}");
    assert_eq!(
        x.stop.left(),
        ["objects/pack/tmp_pack_Hook01", "refs/heads/main.lock"]
    );
}

/// Git gives up by itself and lets its lock go; another process takes it
/// before our cleanup. It stays, but the fetch's object files go.
#[test]
fn a_git_that_failed_by_itself_left_no_lock_of_its_own() {
    let x = Fix::new();
    x.r.advance(MAIN);
    let _l = x.f.lock(&x.m).unwrap();
    x.stop.arm(
        r#": >"$M/objects/pack/tmp_pack_Hook01"
        echo 'set -C; : >"$M/refs/heads/main.lock"' >"$H/aborted"; exit 1"#,
    );
    let e = x.fetch(&[MAIN]).unwrap_err();
    assert!(x.stop.reached(), "{e}");
    assert_eq!(x.stop.left(), ["refs/heads/main.lock"]);
}

/// A second process (the git of an earlier run that crashed) locks the very
/// ref we ask for while our fetch still waits for the server. We kill ours,
/// which never came to its refs: the lock is not its own, and stays.
#[test]
fn a_second_process_keeps_its_lock_on_the_same_ref() {
    let mut x = Fix::new();
    let srv = crate::testgit::StalledServer::start();
    x.f.cfg.git.allow_git_protocol = true;
    x.f.cfg.git.fetch_stall = Duration::from_secs(3);
    let _l = x.f.lock(&x.m).unwrap();
    let lock = x.m.dir.join("refs/heads/main.lock");
    let scratch = x.d.path().join("tmp");
    let mut other = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            // Once our git is about to run (its log is there): take the lock, hold it.
            r#"until ls "$1" | grep -q fetch-log; do sleep 0.01; done; : >"$2"; exec sleep 60"#,
            "sh",
        ])
        .args([&scratch, &lock])
        .spawn()
        .unwrap();
    let e =
        x.f.fetch_refs(&x.m, &srv.url(), &[MAIN.into()], &GitCred::none(), CAP)
            .unwrap_err();
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(
        matches!(&e, HostError::Transient { detail } if detail.contains("no object data")),
        "{e}"
    );
    assert_eq!(x.stop.left(), ["refs/heads/main.lock"]);
}

/// Something git started that does not end within the bound may still write:
/// nothing is removed, and the next run waits, as it always did. The
/// operator's log gets one line about the wait, with no name in it.
#[test]
fn nothing_is_removed_while_something_git_started_lives() {
    let mut x = Fix::new();
    let logged = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let to = logged.clone();
    x.f.cfg.on_slow_end = Some(super::RefFormatLog(std::sync::Arc::new(
        move |dir: &Path, step: &str, text: &str| {
            to.lock()
                .unwrap()
                .push((dir.to_path_buf(), step.to_owned(), text.to_owned()));
        },
    )));
    x.r.advance(MAIN);
    let l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(&[MAIN], Stop::OUTSIDE);
    assert_eq!(
        x.stop.left(),
        ["objects/pack/tmp_idx_Hook01", "refs/heads/main.lock"]
    );
    let logged = std::mem::take(&mut *logged.lock().unwrap());
    let [(dir, step, text)] = &logged[..] else {
        panic!("{logged:?}");
    };
    assert_eq!((dir, step.as_str()), (&x.m.dir, "fetch"));
    assert!(text.starts_with("waited 5."), "{text}");
    assert!(!text.contains("main"), "{text}");
    drop(l);
    assert_eq!(fresh_lock(&x.f, &x.m), "mirror has a fresh lock file");
}

/// Without the lease nothing is removed: never taken, released, or lost
/// because its lock file was replaced during the fetch.
#[test]
fn nothing_is_removed_without_the_lease() {
    for case in ["never", "released", "replaced"] {
        let x = Fix::new();
        x.r.advance(MAIN);
        let lease = lanternfish_core::lease::lock_path(&x.m.dir);
        let (_l, script) = match case {
            "never" => (None, String::new()),
            "released" => {
                drop(x.f.lock(&x.m).unwrap());
                (None, String::new())
            }
            _ => (
                Some(x.f.lock(&x.m).unwrap()),
                format!(r#": >"$H/new"; mv "$H/new" '{}'"#, lease.display()),
            ),
        };
        x.killed_over_cap(&[MAIN], &script);
        let left = x.stop.left();
        for name in ["refs/heads/main.lock", "objects/pack/tmp_idx_Hook01"] {
            assert!(left.contains(&name.into()), "{case}: {left:?}");
        }
    }
}

/// Ref names are the server's choice. Odd ones are cleaned like any other.
#[test]
fn locks_of_refs_with_odd_names_are_removed() {
    let x = Fix::new();
    let names = [
        "refs/heads/$(touch x);'\"&|<>",
        "refs/heads/-rf/--",
        "refs/heads/\u{202e}\u{e9}\u{1f980}",
        "refs/heads/%2e%2e%2f/a.lock.b",
        "refs/tags/HEAD",
    ];
    // Valid names only: git and the fetcher must both take them.
    let names: Vec<String> = names.iter().map(|n| n.replace(' ', "_")).collect();
    let tip = x.r.commit(None);
    for n in &names {
        x.r.set(n, &tip);
    }
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let l = x.f.lock(&x.m).unwrap();
    // Git locked at least one of them.
    x.killed_over_cap(
        &refs,
        r#"find "$M/refs" -name '*.lock' | grep -q . || rm "$H/reached""#,
    );
    assert_eq!(x.stop.left().is_empty(), x.stop.named());
    drop(l);
    x.next_run(&refs);
}

/// No scratch file is left behind.
#[test]
fn a_killed_fetch_leaves_no_scratch_file() {
    let x = Fix::new();
    x.r.advance(MAIN);
    let _l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(&[MAIN], "");
    x.no_scratch_left();
}

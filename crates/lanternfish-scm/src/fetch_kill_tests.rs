//! What a git we killed leaves in a mirror, and what is done about it.
//!
//! No test here depends on the moment of a kill. Git is stopped with its
//! ref locks taken and not yet renamed: the `reference-transaction` hook
//! runs at exactly that point ("prepared"), and [`Stop`] installs one that
//! sleeps there, or where the refs are in place and every lock is gone
//! ("committed"). The hook is a member of git's process group, as every
//! helper is.
//!
//! Whether a killed git's ref locks go depends on its version: from 2.54 on
//! it writes its process id beside each ([`Stop::named`]), before that nothing
//! shows whose they are, and they stay until they are stale. The tests pass
//! on both.
//!
//! Which lock that is depends on how the mirror stores its refs: one for each
//! ref ([`Refs::Files`]), or one for all ([`Refs::Table`]), which is what a
//! disk that ignores case gets, as on macOS. Each test says which it is
//! about, and gets it on every disk.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::HostError;
use crate::fetch::{
    Faults, FetchOutcome, FetcherConfig, HardenedFetcher, MirrorHandle, RefFetcher, mirror_dir,
};
use crate::gitx::GitCred;
use crate::model::{HostId, HostRepoId, RepoKey};
use crate::testgit::{Remote, opts};

/// Over this, the mirror is over its cap; the fixture's objects are far
/// below it, what [`Stop::OVER_CAP`] writes is far above.
pub(crate) const CAP: u64 = 1 << 20;

/// How a mirror stores its refs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Refs {
    /// A file, and so a lock, for each ref.
    Files,
    /// The reftable format: one stack of tables with one lock.
    Table,
}

impl Refs {
    pub(crate) const BOTH: [Self; 2] = [Self::Files, Self::Table];

    /// A fetcher with these makes its mirrors in this format, whatever the
    /// disk does with names, and leaves them in it.
    pub(crate) fn faults(self) -> Faults {
        Faults {
            fold_names: Some(self == Self::Files),
            ..Faults::default()
        }
    }

    /// What a change of `name` locks, without the `.lock`.
    pub(crate) fn locked(self, name: &str) -> &str {
        match self {
            Self::Files => name,
            Self::Table => "reftable/tables.list",
        }
    }

    /// The format of the mirror at `mirror`, whoever chose it.
    pub(crate) fn of(mirror: &Path) -> Self {
        if mirror.join("reftable").is_dir() {
            Self::Table
        } else {
            Self::Files
        }
    }
}

/// What a git from 2.54 on has on disk for `refs/heads/main` (`$L`) in the
/// three moments when its lock does not say whose it is, as scripts for
/// [`Stop::arm`]: git is stopped with both files written, and they are put
/// back to that moment.
pub(crate) const MOMENTS_WITHOUT_PID: [(&str, &str); 3] = [
    (
        "the lock is made, its pid file is not",
        r#": >"$L.lock"; rm -f "$L~pid.lock""#,
    ),
    (
        "the pid file is made and still empty",
        r#": >"$L.lock"; : >"$L~pid.lock""#,
    ),
    (
        "the pid file is removed, the lock is not yet renamed",
        r#"rm -f "$L~pid.lock""#,
    ),
];

/// What a change of the ref `name` locks in `mirror` is locked and nothing
/// says by whom: there is no pid file, or an empty one. The only locks of its
/// own that a fetch may leave when it is killed. One with any text in its pid
/// file is not such a lock.
pub(crate) fn locked_without_pid(mirror: &Path, name: &str) -> bool {
    let [lock, by] = super::lock_and_pid(mirror, Refs::of(mirror).locked(name));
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

    /// Git's own commands come first on a hook's `PATH`.
    const LIST_REFS: &str = r#"git --git-dir="$M" for-each-ref --format='%(refname)' >"$H/refs""#;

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
                 L=\"$M/refs/heads/main\"\n\
                 [ ! -d \"$M/reftable\" ] || L=\"$M/reftable/tables.list\"\n\
                 [ \"$1\" = aborted ] && [ -e \"$H/aborted\" ] && . \"$H/aborted\"\n\
                 [ -e \"$H/armed-$1\" ] || exit 0\n\
                 mv \"$H/armed-$1\" \"$H/run\"\n: >\"$H/reached\"\n\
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
    /// mirror, `$L`: what a change of `refs/heads/main` locks in it, less
    /// the `.lock`, `$H`: a directory of the test, `$PPID`: git, the leader). A
    /// script it writes to `$H/aborted` runs when git has given the
    /// transaction up and let its locks go.
    pub(crate) fn arm(&self, script: &str) {
        self.arm_at("prepared", script);
    }

    /// The same, but the transaction stops when it is through: the refs are
    /// in place and git holds no lock, whatever its version.
    pub(crate) fn arm_after_the_refs(&self, script: &str) {
        self.arm_at("committed", &format!("{}\n{script}", Self::LIST_REFS));
    }

    fn arm_at(&self, state: &str, script: &str) {
        for old in [
            "reached",
            "named",
            "refs",
            "armed-prepared",
            "armed-committed",
        ] {
            let _ = std::fs::remove_file(self.dir.join(old));
        }
        let armed = self.dir.join(format!("armed-{state}"));
        std::fs::write(self.dir.join("armed.new"), format!("{script}\n")).unwrap();
        std::fs::rename(self.dir.join("armed.new"), armed).unwrap();
    }

    /// The refs the mirror had when git was stopped behind them
    /// ([`Stop::arm_after_the_refs`]).
    pub(crate) fn refs(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.dir.join("refs")).unwrap();
        text.lines().map(str::to_owned).collect()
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
    refs: Refs,
}

impl Fix {
    /// A mirror that stores its refs as `refs` says, and a fetcher with the
    /// product's lock age (120 s).
    fn new(refs: Refs) -> Self {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&d.path().join("remote.git"));
        let key = RepoKey::new(HostId::new("plain").unwrap(), HostRepoId::new("k").unwrap());
        let root = d.path().join("mirrors");
        let stop = Stop::new(d.path(), &mirror_dir(&root, &key));
        let mut cfg = FetcherConfig::new(root, opts(&d.path().join("tmp")));
        cfg.git.extra_config.push(stop.config());
        cfg.poll_interval = Duration::from_millis(5);
        let mut f = HardenedFetcher::new(cfg);
        f.faults = refs.faults();
        let m = f.ensure_mirror(&key).unwrap();
        let x = Self {
            d,
            r,
            f,
            m,
            stop,
            refs,
        };
        x.check_format();
        x
    }

    /// The mirror still has the format the test is about.
    fn check_format(&self) {
        let want = match self.refs {
            Refs::Files => "files",
            Refs::Table => "reftable",
        };
        assert_eq!(self.f.ref_format(&self.m.dir).unwrap(), want);
        assert_eq!(Refs::of(&self.m.dir), self.refs);
    }

    /// The lock file that a change of `refs/heads/main` takes.
    fn main_lock(&self) -> String {
        format!("{}.lock", self.refs.locked(MAIN))
    }

    fn fetch(&self, refs: &[&str]) -> Result<FetchOutcome, HostError> {
        self.check_format();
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

/// The git of this run is at least 2.`minor`.
fn git_is_from(minor: u32) -> bool {
    let mut git = lanternfish_core::git::hardened_git();
    let text = git.arg("--version").output().unwrap().stdout;
    let version = lanternfish_core::git::parse_git_version(&String::from_utf8_lossy(&text));
    version.unwrap() >= (2, minor)
}

/// Git from 2.54 on says which locks it took. So the setting reaches it, and
/// the tests below are not passing by the older versions' rule.
#[test]
fn git_names_itself_beside_its_locks_from_2_54_on() {
    for refs in Refs::BOTH {
        let x = Fix::new(refs);
        x.r.advance(MAIN);
        let _l = x.f.lock(&x.m).unwrap();
        x.killed_over_cap(&[MAIN], "");
        assert_eq!(x.stop.named(), git_is_from(54), "{refs:?}");
    }
}

/// A git that does not write its process id (here a new one that is told not
/// to): nothing shows whose the lock is. It stays, and the next run waits.
#[test]
fn a_lock_with_no_process_id_beside_it_stays() {
    no_process_id(Refs::Files);
}

#[test]
fn a_reftable_lock_with_no_process_id_beside_it_stays() {
    no_process_id(Refs::Table);
}

fn no_process_id(refs: Refs) {
    let mut x = Fix::new(refs);
    x.f.cfg
        .git
        .extra_config
        .push("core.lockfilePid=false".into());
    x.r.advance(MAIN);
    let l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(&[MAIN], "");
    assert!(!x.stop.named());
    assert_eq!(x.stop.left(), [x.main_lock()]);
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
        let mut x = Fix::new(Refs::Files);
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
    let x = Fix::new(Refs::Files);
    x.r.advance(MAIN);
    let l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(&[MAIN], "");
    assert_eq!(x.stop.left(), x.stop.kept(&[&x.main_lock()]));
    drop(l);
    x.next_run(&[MAIN]);
}

/// The same at the stall limit and at the deadline.
#[test]
fn a_fetch_killed_at_the_stall_limit_or_the_deadline_leaves_nothing_behind() {
    killed_at_a_time_limit(Refs::Files);
}

#[test]
fn a_fetch_killed_at_the_stall_limit_or_the_deadline_leaves_nothing_in_a_reftable_mirror() {
    killed_at_a_time_limit(Refs::Table);
}

fn killed_at_a_time_limit(refs: Refs) {
    for stall in [true, false] {
        let mut x = Fix::new(refs);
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
        assert_eq!(
            x.stop.left(),
            x.stop.kept(&[&x.main_lock()]),
            "stall {stall}"
        );
        drop(l);
        x.next_run(&[MAIN]);
    }
}

/// The same in a reftable mirror, where one lock covers the whole stack. The
/// tables are those from before the fetch: no part of a new one is left.
#[test]
fn a_killed_fetch_into_a_reftable_mirror_leaves_nothing_behind() {
    let x = Fix::new(Refs::Table);
    x.r.advance(MAIN);
    let tables = || {
        let dir = std::fs::read_dir(x.m.dir.join("reftable")).unwrap();
        let mut names: Vec<_> = dir.map(|e| e.unwrap().file_name()).collect();
        names.retain(|n| !n.to_string_lossy().ends_with(".lock"));
        names.sort();
        names
    };
    let before = tables();
    let l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(&[MAIN], r#"[ -e "$L.lock" ] || rm "$H/reached""#);
    assert_eq!(x.stop.left(), x.stop.kept(&["reftable/tables.list.lock"]));
    assert_eq!(tables(), before);
    drop(l);
    x.next_run(&[MAIN]);
}

/// A mirror that began with files and was converted, by `git refs migrate`
/// or, where that fails, by a new mirror in its place: what a killed fetch
/// leaves goes there too. Each round says which of the two it took: only a
/// new mirror is another directory, and only it follows a reported failure.
#[test]
fn a_killed_fetch_into_a_converted_mirror_leaves_nothing_behind() {
    for fail_migrate in [false, true] {
        let mut x = Fix::new(Refs::Files);
        x.r.advance(MAIN);
        let l = x.f.lock(&x.m).unwrap();
        assert_eq!(x.fetch(&[MAIN]).unwrap(), FetchOutcome::Done);
        x.refs = Refs::Table;
        x.f.faults = x.refs.faults();
        x.f.faults.fail_migrate = fail_migrate;
        let failed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let to = failed.clone();
        x.f.cfg.on_ref_format_failure = Some(super::RefFormatLog(std::sync::Arc::new(
            move |_: &Path, step: &str, why: &str| {
                to.lock().unwrap().push((step.to_owned(), why.to_owned()));
            },
        )));
        let before = std::fs::metadata(&x.m.dir).unwrap().ino();
        assert!(x.f.ensure_lossless_refs(&x.m).unwrap());
        x.check_format();
        let failed = std::mem::take(&mut *failed.lock().unwrap());
        let steps: Vec<_> = failed.iter().map(|(step, _)| step.as_str()).collect();
        let want: &[&str] = if fail_migrate { &["migrate"] } else { &[] };
        assert_eq!(steps, want, "{failed:?}");
        let after = std::fs::metadata(&x.m.dir).unwrap().ino();
        assert_eq!(after != before, fail_migrate, "a new mirror");

        let old = x.f.local_tips(&x.m).unwrap();
        x.r.advance(MAIN);
        x.killed_over_cap(&[MAIN], r#"[ -e "$L.lock" ] || rm "$H/reached""#);
        assert_eq!(
            x.stop.left(),
            x.stop.kept(&[&x.main_lock()]),
            "fail_migrate {fail_migrate}"
        );
        assert_eq!(x.f.local_tips(&x.m).unwrap(), old);
        drop(l);
        x.next_run(&[MAIN]);
    }
}

/// Another process holds the lock of the whole stack. Git waits for it and is
/// killed waiting (before 2.47 it cannot be told to wait, and gives up). The
/// lock stays, with a pid file of its own or without.
#[test]
fn a_reftable_lock_that_git_waited_for_stays() {
    const LOCK: &str = "reftable/tables.list.lock";
    const PID: &str = "reftable/tables.list~pid.lock";
    for by in [None, Some("pid 1\n")] {
        let mut x = Fix::new(Refs::Table);
        x.r.advance(MAIN);
        let wait = "reftable.lockTimeout=-1";
        x.f.cfg.git.extra_config.push(wait.into());
        x.f.cfg.git.fetch_stall = Duration::from_secs(3);
        let mut others = vec![(LOCK.to_owned(), String::new())];
        others.extend(by.map(|t| (PID.to_owned(), t.to_owned())));
        x.f.faults.locks_of_others = others.clone();
        let _l = x.f.lock(&x.m).unwrap();
        let e = x.fetch(&[MAIN]).unwrap_err();
        let killed = matches!(&e, HostError::Transient { detail }
            if detail.starts_with("git fetch killed: "));
        assert!(killed || !git_is_from(47), "{e}");
        for (name, text) in &others {
            let now = std::fs::read_to_string(x.m.dir.join(name));
            assert_eq!(now.ok().as_ref(), Some(text), "{name}");
        }
        assert_eq!(x.stop.left(), [LOCK]);
    }
}

/// What git has on disk while it compacts the tables, which it does by itself
/// after it has added one: the lock of the stack is gone, or taken again, and
/// each table it compacts is locked. The names are git's, and that of the
/// table it has just added is new (`$NEW`, beside the `$OLD` one).
const COMPACTS: &str = r#"
    OLD=$(cd "$M/reftable" && ls *.ref | head -n 1); NEW=0x000000000002-0x000000000002-0badcafe.ref
    lock() { : >"$M/reftable/$1.lock"; printf 'pid %s\n' "$2" >"$M/reftable/$1~pid.lock"; }
"#;

/// The fault: a fetch killed while git compacted a reftable left the locks of
/// the tables, with its process id beside them, and the next run refused the
/// mirror for 120 s.
#[test]
fn a_fetch_killed_while_it_compacts_a_reftable_leaves_nothing_behind() {
    let x = Fix::new(Refs::Table);
    x.r.advance(MAIN);
    let l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(
        &[MAIN],
        &format!("{COMPACTS}\nlock \"$NEW\" $PPID; lock \"$OLD\" $PPID"),
    );
    assert_eq!(x.stop.left(), x.stop.kept(&[&x.main_lock()]));
    drop(l);
    x.next_run(&[MAIN]);
}

/// Of the locks of tables only those with exactly that git's process id go.
/// Another process's stays: one with another id beside it, with none, or with
/// an empty file; and one that was there before the fetch, whatever is beside
/// it, since that git did not take it.
#[test]
fn locks_of_tables_that_others_compact_stay() {
    let x = Fix::new(Refs::Table);
    x.r.advance(MAIN);
    let _l = x.f.lock(&x.m).unwrap();
    for name in ["before.ref.lock", "before-pid.ref~pid.lock"] {
        std::fs::write(x.m.dir.join("reftable").join(name), "").unwrap();
    }
    x.killed_over_cap(
        &[MAIN],
        &format!(
            r#"{COMPACTS}
            lock "$NEW" $PPID; lock "$OLD" 1; lock other.ref "${{PPID}}0"
            lock none.ref 1; rm "$M/reftable/none.ref~pid.lock"
            lock empty.ref 1; : >"$M/reftable/empty.ref~pid.lock"
            lock before.ref $PPID; lock before-pid.ref $PPID"#
        ),
    );
    let left = x.stop.left();
    let has = |name: &str| left.contains(&format!("reftable/{name}.ref.lock"));
    for name in ["other", "none", "empty", "before", "before-pid"] {
        assert!(has(name), "{name}: {left:?}");
    }
    let tables = left.iter().filter(|n| n.starts_with("reftable/0x"));
    assert_eq!(tables.count(), 1, "the old one, not the new: {left:?}");
    assert!(!left.iter().any(|n| n.contains("0badcafe")), "{left:?}");
}

/// In a reftable mirror too only this fetch's lock goes: another process's
/// lock of a table (it compacts them), of `HEAD` or of `packed-refs` stays.
#[test]
fn locks_of_others_in_a_reftable_mirror_stay() {
    let x = Fix::new(Refs::Table);
    x.r.advance(MAIN);
    let l = x.f.lock(&x.m).unwrap();
    std::fs::write(x.m.dir.join("reftable/before.ref.lock"), "").unwrap();
    x.killed_over_cap(
        &[MAIN],
        r#": >"$M/reftable/during.ref.lock"; : >"$M/HEAD.lock"; : >"$M/packed-refs.lock""#,
    );
    let mut want = vec![
        "HEAD.lock",
        "packed-refs.lock",
        "reftable/before.ref.lock",
        "reftable/during.ref.lock",
    ];
    want.extend(x.stop.kept(&["reftable/tables.list.lock"]));
    assert_eq!(x.stop.left(), want);
    drop(l);
    assert_eq!(fresh_lock(&x.f, &x.m), "mirror has a fresh lock file");
    assert_eq!(x.stop.left(), want);
}

/// Only this fetch's locks go: one that was there before stays, and so does
/// one with another name that came during the fetch.
#[test]
fn locks_of_others_stay() {
    const SIDE: &str = "refs/heads/side";
    let x = Fix::new(Refs::Files);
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
    let x = Fix::new(Refs::Files);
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
    killed_by_something_else(Refs::Files);
}

#[test]
fn a_git_killed_by_something_else_leaves_nothing_in_a_reftable_mirror() {
    killed_by_something_else(Refs::Table);
}

fn killed_by_something_else(refs: Refs) {
    let x = Fix::new(refs);
    x.r.advance(MAIN);
    let l = x.f.lock(&x.m).unwrap();
    x.stop.arm(KILL_GIT);
    let e = x.fetch(&[MAIN]).unwrap_err();
    assert!(x.stop.reached(), "{e}");
    assert_eq!(x.stop.left(), x.stop.kept(&[&x.main_lock()]));
    drop(l);
    x.next_run(&[MAIN]);
}

const KILL_GIT: &str = r#": >"$M/objects/pack/tmp_pack_Hook01"; kill -9 $PPID"#;

/// The same with a helper that lives on: nothing is removed.
#[test]
fn a_live_helper_of_a_git_killed_by_something_else_keeps_its_files() {
    live_helper(Refs::Files);
}

#[test]
fn a_live_helper_of_a_git_killed_by_something_else_keeps_its_files_in_a_reftable_mirror() {
    live_helper(Refs::Table);
}

fn live_helper(refs: Refs) {
    let x = Fix::new(refs);
    x.r.advance(MAIN);
    let _l = x.f.lock(&x.m).unwrap();
    x.stop.arm(&format!("{}\n{KILL_GIT}", Stop::OUTSIDE));
    let e = x.fetch(&[MAIN]).unwrap_err();
    assert!(x.stop.reached(), "{e}");
    let want = ["objects/pack/tmp_pack_Hook01", &x.main_lock()];
    assert_eq!(x.stop.left(), want);
}

/// Git gives up by itself and lets its lock go; another process takes it
/// before our cleanup. It stays, but the fetch's object files go.
#[test]
fn a_git_that_failed_by_itself_left_no_lock_of_its_own() {
    failed_by_itself(Refs::Files);
}

#[test]
fn a_git_that_failed_by_itself_left_no_reftable_lock_of_its_own() {
    failed_by_itself(Refs::Table);
}

fn failed_by_itself(refs: Refs) {
    let x = Fix::new(refs);
    x.r.advance(MAIN);
    let _l = x.f.lock(&x.m).unwrap();
    x.stop.arm(
        r#": >"$M/objects/pack/tmp_pack_Hook01"
        echo 'set -C; : >"$L.lock"' >"$H/aborted"; exit 1"#,
    );
    let e = x.fetch(&[MAIN]).unwrap_err();
    assert!(x.stop.reached(), "{e}");
    assert_eq!(x.stop.left(), [x.main_lock()]);
}

/// A second process (the git of an earlier run that crashed) locks the very
/// ref we ask for while our fetch still waits for the server. We kill ours,
/// which never came to its refs: the lock is not its own, and stays.
#[test]
fn a_second_process_keeps_its_lock_on_the_same_ref() {
    second_process(Refs::Files);
}

#[test]
fn a_second_process_keeps_its_lock_on_the_same_reftable() {
    second_process(Refs::Table);
}

fn second_process(refs: Refs) {
    let mut x = Fix::new(refs);
    let srv = crate::testgit::StalledServer::start();
    x.f.cfg.git.allow_git_protocol = true;
    x.f.cfg.git.fetch_stall = Duration::from_secs(3);
    let _l = x.f.lock(&x.m).unwrap();
    let lock = x.m.dir.join(x.main_lock());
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
    assert_eq!(x.stop.left(), [x.main_lock()]);
}

/// Something git started that does not end within the bound may still write:
/// nothing is removed, and the next run waits, as it always did. The
/// operator's log gets one line about the wait, with no name in it.
#[test]
fn nothing_is_removed_while_something_git_started_lives() {
    something_git_started_lives(Refs::Files);
}

#[test]
fn nothing_is_removed_from_a_reftable_mirror_while_something_git_started_lives() {
    something_git_started_lives(Refs::Table);
}

fn something_git_started_lives(refs: Refs) {
    let mut x = Fix::new(refs);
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
    let want = ["objects/pack/tmp_idx_Hook01", &x.main_lock()];
    assert_eq!(x.stop.left(), want);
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
/// because its lock file was replaced during the fetch. In a reftable mirror
/// that holds for the locks of the tables too, which the killed git left
/// with its process id beside them.
#[test]
fn nothing_is_removed_without_the_lease() {
    without_the_lease(Refs::Files);
}

#[test]
fn nothing_is_removed_from_a_reftable_mirror_without_the_lease() {
    without_the_lease(Refs::Table);
}

fn without_the_lease(refs: Refs) {
    for case in ["never", "released", "replaced"] {
        let x = Fix::new(refs);
        x.r.advance(MAIN);
        let lease = lanternfish_core::lease::lock_path(&x.m.dir);
        let (_l, mut script) = match case {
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
        if refs == Refs::Table {
            script = format!("{script}\n{COMPACTS}\nlock \"$NEW\" $PPID; lock \"$OLD\" $PPID");
        }
        x.killed_over_cap(&[MAIN], &script);
        let left = x.stop.left();
        for name in [&x.main_lock(), "objects/pack/tmp_idx_Hook01"] {
            assert!(left.contains(&name.into()), "{case}: {left:?}");
        }
        let tables = left.iter().filter(|n| n.starts_with("reftable/0x"));
        let tables: Vec<_> = tables.filter(|n| n.ends_with(".ref.lock")).collect();
        let new = tables.iter().filter(|n| n.contains("0badcafe")).count();
        let want = if refs == Refs::Table { (2, 1) } else { (0, 0) };
        assert_eq!((tables.len(), new), want, "{case}: {left:?}");
        // Each still has its pid file: `left` names one only without its lock.
        let alone = |n: &&String| n.starts_with("reftable/0x") && n.ends_with("~pid.lock");
        assert!(!left.iter().any(|n| alone(&n)), "{case}: {left:?}");
    }
}

/// No reftable: no lock of a table. Something else in its place cannot be
/// listed, which is not the same as nothing there.
#[test]
fn the_locks_of_tables_are_none_only_where_there_is_no_reftable() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(super::table_locks(d.path()), Some(Default::default()));
    std::fs::write(d.path().join("reftable"), "").unwrap();
    assert_eq!(super::table_locks(d.path()), None);
    std::fs::remove_file(d.path().join("reftable")).unwrap();
    std::fs::create_dir(d.path().join("reftable")).unwrap();
    for name in ["a.ref.lock", "b.ref~pid.lock", "tables.list.lock", "c.ref"] {
        std::fs::write(d.path().join("reftable").join(name), "").unwrap();
    }
    let want = ["reftable/a.ref", "reftable/b.ref"].map(String::from);
    assert_eq!(super::table_locks(d.path()), Some(want.into()));
}

/// Where the tables could not be listed before the fetch, or cannot be after
/// it, nothing says which locks of tables are this fetch's: none is removed.
/// The lock of the ref goes as ever. What is not a folder cannot be listed,
/// whoever asks.
#[test]
fn no_lock_of_a_table_is_removed_where_the_tables_cannot_be_listed() {
    const TABLE: &str = "reftable/0x000000000002-0x000000000002-0badcafe.ref";
    for before in [true, false] {
        let x = Fix::new(Refs::Files);
        x.r.advance(MAIN);
        let _l = x.f.lock(&x.m).unwrap();
        let in_place = x.m.dir.join("reftable");
        let script = if before {
            std::fs::write(&in_place, "").unwrap();
            r#"rm "$M/reftable"; mkdir "$M/reftable"
               : >"$M/$T.lock"; printf 'pid %s\n' "$PPID" >"$M/$T~pid.lock""#
        } else {
            r#": >"$M/reftable""#
        };
        x.killed_over_cap(&[MAIN], &format!("T={TABLE}\n{script}"));
        let main = x.main_lock();
        let mut want = x.stop.kept(&[&main]);
        if before {
            want.push("reftable/0x000000000002-0x000000000002-0badcafe.ref.lock");
            let by = std::fs::read_to_string(x.m.dir.join(format!("{TABLE}~pid.lock")));
            assert!(by.unwrap().starts_with("pid "));
        } else {
            assert!(in_place.is_file());
        }
        want.sort_unstable();
        assert_eq!(x.stop.left(), want, "before: {before}");
    }
}

/// Ref names are the server's choice. Odd ones are cleaned like any other.
#[test]
fn locks_of_refs_with_odd_names_are_removed() {
    let x = Fix::new(Refs::Files);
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
    let x = Fix::new(Refs::Files);
    x.r.advance(MAIN);
    let _l = x.f.lock(&x.m).unwrap();
    x.killed_over_cap(&[MAIN], "");
    x.no_scratch_left();
}

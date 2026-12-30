//! `backup`, `restore` and the `data_dir` lock (security-gaps §6,
//! `deploy.md` §7.1 and §7.2, threat model G5).
//!
//! - **Lock.** Every `run` holds a **shared** `flock` on `data_dir/.lock`
//!   for its whole life, so split roles run side by side. `restore` takes
//!   it **exclusive and non-blocking**: it refuses while any daemon process
//!   on that `data_dir` runs, and a `run` started during a restore refuses
//!   to start (the supervisor retries).
//! - **Role locks** (F3, perm-freshness). A process with the `sync` or
//!   `index` role also holds `data_dir/.lock-sync` / `.lock-index`
//!   **exclusive**: a second one refuses to start ([`lock_role`]).
//! - **`backup`** copies the live store online into a new `0600` file
//!   ([`lanternfish_scm::store::backup`]): the copy carries the
//!   `restore_pending` marker.
//! - **`restore`** checks the input, copies it next to the store, marks it,
//!   removes the old store's WAL files **before** the rename (a live WAL
//!   replayed onto another database corrupts it), renames it into place
//!   and opens it, which runs the permission reset. Nothing is visible
//!   until every host has resynced (`/readyz` says `restored` until then).
//!   Before the rename it also removes `data_dir/deps/`: the dependency
//!   graph can always be built again, and an old one must not outlive the
//!   state it was built from. Refused as well while a builder that
//!   outlived its daemon holds `deps/lock`.

use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail, ensure};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::model::UnixMillis;
use lanternfish_scm::store::{self, RestoreStatus, Store};
use serde_json::{Value, json};

use crate::config::{Config, LogLevel};
use crate::log;

/// A held `data_dir/.lock` (released when dropped; the descriptor is
/// close-on-exec, so git children never inherit it).
#[derive(Debug)]
pub struct DataDirLock {
    _file: File,
    pub path: PathBuf,
}

/// Whether to share the lock (`run`) or hold it alone (`restore`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    Shared,
    Exclusive,
}

/// Take `data_dir/.lock` without waiting.
pub fn lock_data_dir(data_dir: &Path, mode: LockMode) -> Result<DataDirLock> {
    let path = data_dir.join(".lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let op = match mode {
        LockMode::Shared => libc::LOCK_SH,
        LockMode::Exclusive => libc::LOCK_EX,
    } | libc::LOCK_NB;
    // SAFETY: flock on a descriptor this function owns.
    #[allow(unsafe_code)]
    let r = unsafe { libc::flock(file.as_raw_fd(), op) };
    if r != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            match mode {
                LockMode::Shared => bail!(
                    "{} is held exclusively: an operator command (restore, \
                     reset-clock-mark or unquarantine) is running on this data_dir; start \
                     the daemon after it finishes",
                    path.display()
                ),
                LockMode::Exclusive => bail!(
                    "{} is held: a lanternfish-daemon process runs on this data_dir; \
                     stop every daemon process (all roles) on it first",
                    path.display()
                ),
            }
        }
        return Err(e).with_context(|| format!("locking {}", path.display()));
    }
    Ok(DataDirLock { _file: file, path })
}

/// Take the exclusive lock of one writing role (`sync` or `index`),
/// `data_dir/.lock-<role>`, without waiting (F3, perm-freshness): at most
/// one process per `data_dir` runs each of these roles. Two sync processes
/// with different configs would keep re-asserting links and grants the
/// other's operator removed (`identity::apply` runs every round); two index
/// processes would race on the generations. Separate files per role keep
/// the split layouts (sync + index | serve, or sync | index | serve) and
/// any number of serve-only processes working.
pub fn lock_role(data_dir: &Path, role: &str) -> Result<DataDirLock> {
    ensure!(
        matches!(role, "sync" | "index"),
        "no role lock for {role:?}"
    );
    let path = data_dir.join(format!(".lock-{role}"));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: flock on a descriptor this function owns.
    #[allow(unsafe_code)]
    let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            bail!(
                "{} is held: another lanternfish-daemon process with the {role} role runs on \
                 this data_dir; run one {role} process per data_dir (several serve-only \
                 processes are fine)",
                path.display()
            );
        }
        return Err(e).with_context(|| format!("locking {}", path.display()));
    }
    Ok(DataDirLock { _file: file, path })
}

/// `lanternfish-daemon backup`: an online copy of the store into `out`
/// (a new file, mode 0600). Returns the summary printed as JSON.
pub fn backup(cfg: &Config, out: &Path) -> Result<Value> {
    let src = cfg.store_path();
    ensure!(
        src.is_file(),
        "no store at {} (nothing to back up)",
        src.display()
    );
    let info = store::backup(&src, out, UnixMillis::now())
        .with_context(|| format!("backing up {} to {}", src.display(), out.display()))?;
    Ok(json!({
        "backup": out.display().to_string(),
        "bytes": info.bytes,
        "schema_version": info.schema_version,
        "source_instance": info.marker.source_instance,
        "acl_epoch": info.marker.epoch,
        "note": "the backup holds source metadata and permission data: protect it like data_dir",
    }))
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("syncing {}", dir.display()))
}

fn remove_if_present(p: &Path) -> Result<()> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", p.display())),
    }
}

/// `lanternfish-daemon reset-clock-mark`: set the store's clock high-water
/// mark to this host's wall clock (review M-A), for a mark set by a clock
/// that ran fast. Refused while any daemon process holds the `data_dir`
/// lock. Run it only when the clock is known correct: it re-opens, once,
/// the window in which a clock stepped back can make stale evidence look
/// fresh.
pub fn reset_clock_mark(cfg: &Config) -> Result<Value> {
    // The same owner and mode check as `restore` and `unquarantine`;
    // creates nothing.
    crate::preflight::check_data_dir(
        &cfg.data_dir,
        false,
        lanternfish_scm::secfile::Ids::current(),
    )?;
    let _lock = lock_data_dir(&cfg.data_dir, LockMode::Exclusive)?;
    let path = cfg.store_path();
    anyhow::ensure!(path.exists(), "no store at {}", path.display());
    let mut st = store::Store::open(&path)?;
    let now = UnixMillis::now();
    let previous = st.reset_clock_high_water(now)?;
    log::event(
        LogLevel::Warn,
        "perms",
        "clock_mark_reset",
        &[
            ("previous_ms", Value::from(previous.map(|p| p.0))),
            ("mark_ms", Value::from(now.0)),
        ],
    );
    Ok(serde_json::json!({
        "previous_ms": previous.map(|p| p.0),
        "mark_ms": now.0,
    }))
}

/// `restore`'s advice on the restored store's clock high-water mark
/// (review L-i). A mark is as old as the backup. There is none in a backup
/// taken before any process set one; the store then starts like a new one,
/// whose first raise takes the wall clock. No access with an expiry comes
/// back with it: the reset drops every snapshot and IdP link, config grants
/// have no expiry, and each write that gives an enrolled principal one
/// raises the mark in the same transaction.
fn clock_note(mark: Option<UnixMillis>) -> &'static str {
    match mark {
        Some(_) => {
            "the store's clock high-water mark is as old as the backup, so a \
             clock stepped back by up to clock_mark_lag_s would go unseen; when \
             this host's clock is known correct, run reset-clock-mark before \
             starting the daemon"
        }
        None => {
            "the backup holds no clock high-water mark, so there is no lag to \
             report; the daemon's next start sets the mark from this host's clock, \
             and a clock stepped back before then would go unseen: make sure the \
             clock is correct, or run reset-clock-mark once it is, before starting \
             the daemon"
        }
    }
}

/// `lanternfish-daemon restore`: put the store backup `from` in place and
/// reset every permission (module docs). Refused while any daemon process
/// holds the `data_dir` lock.
pub fn restore(cfg: &Config, from: &Path) -> Result<Value> {
    crate::preflight::prepare(cfg)?;
    let _lock = lock_data_dir(&cfg.data_dir, LockMode::Exclusive)?;
    store::integrity_check(from)
        .with_context(|| format!("{} is not a sound store backup", from.display()))?;
    let dest = cfg.store_path();
    let dir = dest
        .parent()
        .context("store path has no parent")?
        .to_path_buf();
    std::fs::DirBuilder::new()
        .recursive(true)
        .create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!("state.sqlite.restore-{}", std::process::id()));
    remove_if_present(&tmp)?;
    for ext in ["-wal", "-shm", "-journal"] {
        remove_if_present(&PathBuf::from(format!("{}{ext}", tmp.display())))?;
    }
    let r = (|| -> Result<Value> {
        {
            let mut src =
                File::open(from).with_context(|| format!("opening {}", from.display()))?;
            let mut out = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp)
                .with_context(|| format!("creating {}", tmp.display()))?;
            std::io::copy(&mut src, &mut out).context("copying the backup")?;
            out.flush()?;
            out.sync_all()?;
        }
        let marker = store::mark_restore_pending(&tmp, UnixMillis::now())
            .context("marking the copy restore_pending")?;
        if dest.try_exists()? {
            store::carry_forward_idp_retirements(&dest, &tmp)
                .context("preserving live IdP link retirements before restore")?;
            // R124 §3.2: reserved ids, tombstones, the key id, and the
            // states of principals whose live row moved on.
            store::carry_forward_enrolled(&dest, &tmp, UnixMillis::now())
                .context("carrying the live enrolled principals' state before restore")?;
        }
        store::integrity_check(&tmp).context("checking the copy")?;
        for ext in ["-wal", "-shm", "-journal"] {
            remove_if_present(&PathBuf::from(format!("{}{ext}", tmp.display())))?;
        }
        // Durable before the store changes, and a failure leaves the old
        // store in place. What does not carry the program's mark stays: it is
        // somebody else's, and never read as a graph.
        crate::deps_build::remove_dir(&cfg.deps_dir(), &AtomicBool::new(false))
            .context("removing the dependency graph of the old state")?;
        // The old store's WAL must never meet the restored file.
        for ext in ["-wal", "-shm"] {
            remove_if_present(&PathBuf::from(format!("{}{ext}", dest.display())))?;
        }
        std::fs::rename(&tmp, &dest)
            .with_context(|| format!("moving the copy to {}", dest.display()))?;
        sync_dir(&dir)?;
        let s = Store::open(&dest).with_context(|| format!("opening {}", dest.display()))?;
        let reset = s
            .reset_on_open()
            .cloned()
            .context("the restored store was not reset (no restore marker?)")?;
        let mark = s.clock_high_water()?;
        Ok(json!({
            "restored": dest.display().to_string(),
            "from": from.display().to_string(),
            "source_instance": marker.source_instance,
            "instance": s.instance_id()?,
            "repos_reset": reset.repos,
            "snapshots_retired": reset.snapshots,
            "idp_links_deleted": reset.idp_links,
            "enrolled_suspended": reset.enrolled_suspended,
            "acl_epoch": reset.epoch,
            "note": "nothing is visible until every host has a repo sweep and a user round \
                     after the restore; /readyz answers 503 (perms: restored) until then",
            "clock_mark_lag_s": mark.map(|m| {
                (UnixMillis::now().0.saturating_sub(m.0).max(0) / 1000) as u64
            }),
            "clock_note": clock_note(mark),
        }))
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Host kinds whose sync runs a user round (user-centric snapshots).
pub fn has_user_round(kind: HostKind) -> bool {
    matches!(
        kind,
        HostKind::Gitea
            | HostKind::Forgejo
            | HostKind::Gerrit
            | HostKind::Bbc
            | HostKind::GitHub
            | HostKind::GitLab
    )
}

/// Whether the restored store has resynced: every configured host has a
/// repo sweep, and a user round where its kind runs one, started after the
/// reset. A host the config does not name any more is ignored.
pub fn resynced(st: &RestoreStatus, configured: &[String]) -> bool {
    st.hosts
        .iter()
        .filter(|h| configured.iter().any(|c| c == h.host.as_str()))
        .all(|h| h.repo_sweep && (h.user_round || !has_user_round(h.kind)))
}

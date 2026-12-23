//! Leases on shared data-root directories (strategy P0.4, p0-mac open issue
//! #11).
//!
//! Several lanes and verifiers share one data root. A writer that rebuilds
//! `indexes/<engine>/<tier>/` or fills a truth cache under
//! `truth/<tier>/<set>/<engine>/` must not run while another process writes
//! or reads the same directory. A [`Lease`] is an advisory `flock(2)` on a
//! sibling lock file, `<dir>.lock` (a sibling, not a file inside the
//! directory, so that clearing the directory never drops the lock):
//!
//! - [`Lease::exclusive`]: one writer, no readers. The holder's pid, start
//!   time and command line are written into the lock file, so a refused
//!   caller can say who holds it.
//! - [`Lease::shared`]: any number of readers, no writer (e.g. a bench run
//!   with `--reuse-index`).
//!
//! Acquisition never waits: a held lease is an immediate, descriptive error
//! ([`LeaseError::Held`]).
//!
//! **Stale leases.** The kernel releases a `flock` when its holder exits,
//! however it exits, so a lock file left behind by a crashed run is not
//! locked and is simply taken over; [`Lease::replaced_stale`] then reports
//! the holder recorded in it. Lock files are opened close-on-exec (Rust's
//! default), so child processes (rg, grep, zoekt-webserver) never keep a
//! lease alive after their parent dies. Lock files are never deleted: a
//! delete-on-release would let two processes lock two different inodes for
//! the same path.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Lease mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseMode {
    /// One holder (writers).
    Exclusive,
    /// Many holders, no exclusive holder (readers).
    Shared,
}

/// Why a lease could not be taken.
#[derive(Debug, thiserror::Error)]
pub enum LeaseError {
    /// Another process holds a conflicting lease.
    #[error(
        "{dir} is leased by another process ({holder}); wait for it to finish, or use a \
         private data root (--data). Lock file: {lock}"
    )]
    Held {
        /// The leased directory.
        dir: PathBuf,
        /// The lock file.
        lock: PathBuf,
        /// Holder description (from the lock file), or "shared readers".
        holder: String,
    },
    /// The lock file could not be created or locked.
    #[error("lease on {dir}: {source}")]
    Io {
        /// The directory.
        dir: PathBuf,
        /// The I/O error.
        #[source]
        source: std::io::Error,
    },
}

/// A held lease; released on drop.
#[derive(Debug)]
pub struct Lease {
    file: File,
    dir: PathBuf,
    lock: PathBuf,
    mode: LeaseMode,
    replaced_stale: Option<String>,
}

/// `<dir>.lock`: the lock file of `dir`.
pub fn lock_path(dir: &Path) -> PathBuf {
    let mut name = dir
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "root".into());
    name.push(".lock");
    dir.with_file_name(name)
}

impl Lease {
    /// Take the exclusive (writer) lease on `dir`. `purpose` is recorded
    /// for other callers' error messages.
    pub fn exclusive(dir: &Path, purpose: &str) -> Result<Lease, LeaseError> {
        Self::acquire(dir, LeaseMode::Exclusive, purpose)
    }

    /// Take a shared (reader) lease on `dir`.
    pub fn shared(dir: &Path, purpose: &str) -> Result<Lease, LeaseError> {
        Self::acquire(dir, LeaseMode::Shared, purpose)
    }

    /// Take a lease on `dir` in `mode`.
    pub fn acquire(dir: &Path, mode: LeaseMode, purpose: &str) -> Result<Lease, LeaseError> {
        let io = |source| LeaseError::Io {
            dir: dir.to_path_buf(),
            source,
        };
        let lock = lock_path(dir);
        if let Some(parent) = lock.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock)
            .map_err(io)?;
        let got = match mode {
            LeaseMode::Exclusive => file.try_lock(),
            LeaseMode::Shared => file.try_lock_shared(),
        };
        match got {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let recorded = read_holder(&mut file);
                let holder = if recorded.is_empty() {
                    "shared readers".to_owned()
                } else {
                    recorded
                };
                return Err(LeaseError::Held {
                    dir: dir.to_path_buf(),
                    lock,
                    holder,
                });
            }
            Err(TryLockError::Error(e)) => return Err(io(e)),
        }
        let previous = read_holder(&mut file);
        let mut replaced_stale = None;
        if mode == LeaseMode::Exclusive {
            // Content left by an exclusive holder that is gone (we hold the
            // lock, so nobody else does): a stale lease.
            if !previous.is_empty() {
                replaced_stale = Some(previous);
            }
            let info = holder_info(purpose);
            file.set_len(0).map_err(io)?;
            file.seek(SeekFrom::Start(0)).map_err(io)?;
            file.write_all(info.as_bytes()).map_err(io)?;
            file.flush().map_err(io)?;
        } else if !previous.is_empty() {
            // A shared holder may not rewrite the file (other readers may
            // hold it too), but recorded content means a dead writer.
            replaced_stale = Some(previous);
        }
        Ok(Lease {
            file,
            dir: dir.to_path_buf(),
            lock,
            mode,
            replaced_stale,
        })
    }

    /// The leased directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The lock file.
    pub fn lock_file(&self) -> &Path {
        &self.lock
    }

    /// Whether the lock file is still the one that was locked. Once it is
    /// removed or replaced, another process can take a lease on the new one.
    pub fn in_place(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        let ours = self.file.metadata();
        let there = self.lock.symlink_metadata();
        matches!((ours, there), (Ok(a), Ok(b)) if (a.dev(), a.ino()) == (b.dev(), b.ino()))
    }

    /// The mode.
    pub fn mode(&self) -> LeaseMode {
        self.mode
    }

    /// The holder recorded by a previous exclusive holder that died without
    /// releasing (its lease was taken over).
    pub fn replaced_stale(&self) -> Option<&str> {
        self.replaced_stale.as_deref()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.mode == LeaseMode::Exclusive {
            // Clear the holder record while still holding the lock; the
            // unlock happens when the file is closed.
            let _ = self.file.set_len(0);
        }
        let _ = self.file.unlock();
    }
}

fn read_holder(file: &mut File) -> String {
    let mut s = String::new();
    if file.seek(SeekFrom::Start(0)).is_ok() {
        let _ = file.take(4096).read_to_string(&mut s);
    }
    s.trim().to_owned()
}

fn holder_info(purpose: &str) -> String {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let cmd: Vec<String> = std::env::args().collect();
    format!(
        "pid {} since unix {since}: {purpose}; command: {}\n",
        std::process::id(),
        cmd.join(" ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_path_is_a_sibling() {
        assert_eq!(
            lock_path(Path::new("/d/indexes/lanternfish/T1")),
            Path::new("/d/indexes/lanternfish/T1.lock")
        );
    }

    #[test]
    fn exclusive_excludes_everything_and_names_the_holder() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("indexes/lanternfish/T1");
        let a = Lease::exclusive(&dir, "building the T1 index").unwrap();
        assert!(a.replaced_stale().is_none());
        for mode in [LeaseMode::Exclusive, LeaseMode::Shared] {
            let e = Lease::acquire(&dir, mode, "second").unwrap_err();
            let msg = e.to_string();
            assert!(matches!(e, LeaseError::Held { .. }), "{msg}");
            assert!(msg.contains("building the T1 index"), "{msg}");
            assert!(
                msg.contains(&format!("pid {}", std::process::id())),
                "{msg}"
            );
            assert!(msg.contains("T1.lock"), "{msg}");
        }
        drop(a);
        // Released: free for the next writer, with no stale record.
        let b = Lease::exclusive(&dir, "again").unwrap();
        assert!(b.replaced_stale().is_none());
    }

    #[test]
    fn shared_admits_readers_and_refuses_writers() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("truth/T1/T0/rg");
        let r1 = Lease::shared(&dir, "reader 1").unwrap();
        let r2 = Lease::shared(&dir, "reader 2").unwrap();
        let e = Lease::exclusive(&dir, "writer").unwrap_err();
        assert!(e.to_string().contains("shared readers"), "{e}");
        drop(r1);
        assert!(Lease::exclusive(&dir, "writer").is_err());
        drop(r2);
        assert!(Lease::exclusive(&dir, "writer").is_ok());
    }

    #[test]
    fn stale_lock_file_is_taken_over() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("indexes/rg/T1");
        // A crashed writer: its record is in the file, but nobody holds the
        // lock (the kernel released it when the process died).
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(lock_path(&dir), "pid 999999 since unix 1: dead run\n").unwrap();
        let l = Lease::exclusive(&dir, "new run").unwrap();
        assert_eq!(
            l.replaced_stale(),
            Some("pid 999999 since unix 1: dead run")
        );
        let rec = std::fs::read_to_string(lock_path(&dir)).unwrap();
        assert!(rec.contains("new run"), "{rec}");
        drop(l);
        assert_eq!(std::fs::read_to_string(lock_path(&dir)).unwrap(), "");
    }

    #[test]
    fn a_lease_whose_lock_file_was_removed_or_replaced_is_not_in_place() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("m");
        let a = Lease::exclusive(&dir, "first").unwrap();
        assert!(a.in_place());
        std::fs::remove_file(a.lock_file()).unwrap();
        assert!(!a.in_place());
        let b = Lease::exclusive(&dir, "second").unwrap();
        assert!(b.in_place() && !a.in_place());
    }

    #[test]
    fn lease_survives_clearing_the_directory() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("indexes/lanternfish/T0");
        std::fs::create_dir_all(&dir).unwrap();
        let _a = Lease::exclusive(&dir, "builder").unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(Lease::exclusive(&dir, "intruder").is_err());
    }
}

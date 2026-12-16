//! A fixture directory that is removed when the test process exits (R41).
//!
//! A fixture kept in a `static` is never dropped, so a `TempDir` in it is
//! never removed; under nextest every test is a process of its own and
//! leaves one directory. [`fixture_dir`] records the directory it makes and
//! removes it from an `atexit(3)` handler: on a normal exit and after a
//! failed test (libtest exits through `exit`). A killed or timed-out test
//! still leaves its directory; the gate empties its own `target/tmp` (D72).
//!
//! Set `LANTERNFISH_KEEP_FIXTURES` to keep the directories for debugging.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};

/// Directories this process made with [`fixture_dir`].
static MADE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static REGISTER: Once = Once::new();

// atexit(3), declared here as `e2e_generations.rs` declares kill(2).
#[allow(unsafe_code)]
unsafe extern "C" {
    fn atexit(cb: extern "C" fn()) -> i32;
}

/// A new directory under the cargo target's tmp directory, removed when the
/// process exits.
pub fn fixture_dir() -> PathBuf {
    static_tempdir().keep()
}

/// For fixtures stored in a static OnceLock. Keep the TempDir API so callers
/// can use the same fixture builders as tests with scoped directories.
/// Ordinary local fixtures should use tempfile directly and drop normally.
pub fn static_tempdir() -> tempfile::TempDir {
    REGISTER.call_once(|| {
        // SAFETY: `remove_made` takes no arguments, returns nothing and
        // does not unwind (its body runs under `catch_unwind`).
        #[allow(unsafe_code)]
        let rc = unsafe { atexit(remove_made) };
        assert_eq!(rc, 0, "atexit");
    });
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    MADE.lock().unwrap().push(dir.path().to_owned());
    dir
}

/// `dir` lies strictly inside the cargo target's tmp directory, the only
/// place [`fixture_dir`] makes directories.
fn removable(dir: &Path) -> bool {
    let (Ok(dir), Ok(root)) = (
        dir.canonicalize(),
        Path::new(env!("CARGO_TARGET_TMPDIR")).canonicalize(),
    ) else {
        return false;
    };
    dir != root && dir.starts_with(&root)
}

extern "C" fn remove_made() {
    // Nothing may unwind out of an `extern "C"` function (that aborts the
    // process, failing a green run): a panic here is caught and dropped.
    let _ = std::panic::catch_unwind(|| {
        if std::env::var_os("LANTERNFISH_KEEP_FIXTURES").is_some() {
            return;
        }
        // Never wait at exit: a thread that held the lock is gone or stuck.
        let Ok(made) = MADE.try_lock() else {
            return;
        };
        for dir in made.iter() {
            if removable(dir) {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    });
}

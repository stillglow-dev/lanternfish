//! Run the drop-and-retake assertion in its own test process. A sibling
//! test that spawns a child can temporarily keep a copy of a locked file
//! descriptor until exec, even after this test drops its own copy.

use lanternfish_daemon::restore::{LockMode, lock_data_dir, lock_role};

/// F3: each writing role's lock is exclusive and independent of the
/// other role's and of the shared `data_dir` lock; dropping it frees it.
#[test]
fn role_locks_are_exclusive_per_role() {
    let d = tempfile::tempdir().unwrap();
    let _shared = lock_data_dir(d.path(), LockMode::Shared).unwrap();
    let _shared2 = lock_data_dir(d.path(), LockMode::Shared).unwrap();
    let sync = lock_role(d.path(), "sync").unwrap();
    let e = lock_role(d.path(), "sync").unwrap_err().to_string();
    assert!(
        e.contains(".lock-sync is held") && e.contains("sync role"),
        "{e}"
    );
    let _index = lock_role(d.path(), "index").unwrap();
    assert!(lock_role(d.path(), "index").is_err());
    assert!(lock_role(d.path(), "serve").is_err(), "serve has no lock");
    drop(sync);
    assert!(lock_role(d.path(), "sync").is_ok());
}

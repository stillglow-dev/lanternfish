//! The daemon's log is one per process: `log::hold` keeps the events of
//! every thread, and stderr is the process's. Under `cargo test` (the
//! Linux tier) a binary's tests are threads of one process, while nextest
//! gives each test a process of its own. So a test that reads the log
//! takes it alone, and every other test of the binary, any of which may
//! log, shares it: no test's events reach another test's reading. Under
//! nextest the lock is never contended. `log_sink_rule.rs` checks that
//! every test of a binary that reads the log takes it first.

use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

static SINK: RwLock<()> = RwLock::new(());

/// For a test that may write log events but does not read them.
pub fn shared() -> RwLockReadGuard<'static, ()> {
    SINK.read().unwrap_or_else(|e| e.into_inner())
}

/// For a test that reads the log (`log::hold`, a moved stderr, an
/// `oplog` sink).
pub fn alone() -> RwLockWriteGuard<'static, ()> {
    SINK.write().unwrap_or_else(|e| e.into_inner())
}

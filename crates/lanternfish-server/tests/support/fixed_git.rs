//! The git that fixtures are made with: the first on `PATH`, in an
//! environment that is always the same.
//!
//! Nothing a user or a machine sets reaches it: no variable but `PATH` and
//! `TMPDIR`, no system, global or `HOME` configuration, and so no file that
//! an `include.path` in one would name, no system or user attributes. What a
//! fixture holds then depends on git itself and on the arguments alone.
//!
//! Include it as `mod fixed_git;`.

#![allow(dead_code)]

use std::process::Command;

/// Set for every fixture's git, after all else is cleared. `HOME` can never
/// exist: nothing is read from it, and nothing is written to it.
const FIXED: [(&str, &str); 8] = [
    ("HOME", "/dev/null/no-home"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_SYSTEM", "/dev/null"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_ATTR_NOSYSTEM", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("LC_ALL", "C"),
    ("TZ", "UTC"),
];

/// A git command in the fixed environment. A variable set on it afterwards
/// still applies.
pub fn git() -> Command {
    let mut c = Command::new("git");
    fix(&mut c);
    c
}

/// Give `c`, git or a script that runs it, the fixed environment.
pub fn fix(c: &mut Command) -> &mut Command {
    c.env_clear();
    for k in ["PATH", "TMPDIR"] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    c.envs(FIXED)
}

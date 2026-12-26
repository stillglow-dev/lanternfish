//! Bound the graph preflight and every class walk over immutable indexed ids.
use super::acl::{BranchGroups, Reached};
use super::{DeriveError, StructureHold};
use crate::gitx::GitOptions;
use crate::model::{Oid, RefTip};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub(super) const CHUNK: usize = 1000;
pub(super) const MAX_WORK: u64 = 1_000_000;
pub(super) const MAX_BYTES: u64 = 32 * 1024 * 1024;
pub(super) const TIMEOUT: Duration = Duration::from_secs(120);

pub(super) fn unavailable() -> DeriveError {
    DeriveError::Reach("reachability temporarily unavailable".into())
}

#[cfg(test)]
thread_local! {
    static LAST_CHILD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

struct Budget {
    start: Instant,
    walks: u64,
    work: u64,
}

impl Budget {
    fn over(&self) -> DeriveError {
        DeriveError::Held(StructureHold::ReachBudget {
            walks: self.walks,
            work: self.work,
        })
    }

    fn timeout(&self) -> DeriveError {
        DeriveError::Held(StructureHold::ReachTimeout {
            walks: self.walks,
            work: self.work,
            elapsed_ms: self.start.elapsed().as_millis() as u64,
        })
    }

    fn remaining(&self) -> Result<Duration, DeriveError> {
        TIMEOUT
            .checked_sub(self.start.elapsed())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| self.timeout())
    }

    fn git(&self, mut cmd: Command, input: Vec<u8>, cap: u64) -> Result<String, DeriveError> {
        self.remaining()?;
        let mut child = cmd
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| unavailable())?;
        // Stopped by it, git fails, and the hold is `unavailable`.
        let _ = lanternfish_core::git::child::limit_memory(
            &child,
            lanternfish_core::git::child::ChildLimits::INDEX.memory,
        );
        #[cfg(test)]
        LAST_CHILD.with(|pid| pid.set(child.id()));
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        std::thread::scope(|scope| {
            let writer = scope.spawn(move || stdin.write_all(&input));
            let (tx, rx) = mpsc::channel();
            scope.spawn(move || {
                let mut bytes = Vec::new();
                let read = stdout.take(cap + 1).read_to_end(&mut bytes);
                let _ = tx.send(read.map(|_| bytes));
            });
            let result = (|| {
                let bytes = rx
                    .recv_timeout(self.remaining()?)
                    .map_err(|_| self.timeout())?
                    .map_err(|_| unavailable())?;
                if bytes.len() as u64 > cap {
                    return Err(self.over());
                }
                loop {
                    if let Some(status) = child.try_wait().map_err(|_| unavailable())? {
                        if !status.success() {
                            return Err(unavailable());
                        }
                        break;
                    }
                    self.remaining()?;
                    std::thread::sleep(Duration::from_millis(1));
                }
                String::from_utf8(bytes).map_err(|_| unavailable())
            })();
            if result.is_err() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let written = writer.join().map_err(|_| unavailable())?;
            let output = result?;
            written.map_err(|_| unavailable())?;
            Ok(output)
        })
    }

    fn lines<'a>(&self, values: impl IntoIterator<Item = &'a str>) -> Result<Vec<u8>, DeriveError> {
        let mut input = Vec::new();
        for value in values {
            if (input.len() + value.len() + 1) as u64 > MAX_BYTES {
                return Err(self.over());
            }
            input.extend_from_slice(value.as_bytes());
            input.push(b'\n');
        }
        Ok(input)
    }
}

pub(super) fn planned_walks(groups: &BranchGroups) -> u64 {
    groups
        .values()
        .map(|heads| heads.len().div_ceil(CHUNK) as u64)
        .sum::<u64>()
}

pub(super) fn check_history(
    opts: &GitOptions,
    dir: &Path,
    start: Instant,
) -> Result<(), DeriveError> {
    let budget = Budget {
        start,
        walks: 0,
        work: 0,
    };
    let mut cmd = opts.git_in(dir);
    cmd.args([
        "rev-parse",
        "--is-bare-repository",
        "--is-shallow-repository",
    ]);
    if budget.git(cmd, Vec::new(), 32)? != "true\nfalse\n" {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn mirror(
    opts: &GitOptions,
    dir: &Path,
    groups: &BranchGroups,
    tags: &[&RefTip],
    actual_walks: &mut u64,
    max_work: u64,
    start: Instant,
) -> Result<Reached, DeriveError> {
    let walks = planned_walks(groups);
    let mut budget = Budget {
        start,
        walks,
        work: 0,
    };
    // The count walk consumes a share too. Clamp to the byte bound so that
    // every successful per-class stream fits, including SHA-256 plus LF.
    let per_walk = (max_work / (walks + 1)).min(MAX_BYTES / 65 - 1);
    let mut roots = BTreeSet::new();
    for oid in groups
        .values()
        .flatten()
        .chain(tags.iter().map(|t| t.commit()))
    {
        roots.insert(oid);
        if roots.len() as u64 > per_walk {
            budget.work = (walks + 1).saturating_mul(roots.len() as u64);
            return Err(budget.over());
        }
    }
    budget.work = (walks + 1).saturating_mul(roots.len() as u64);
    check_history(opts, dir, start)?;
    let mut count = opts.git_in(dir);
    count.env("GIT_SHALLOW_FILE", "/dev/null");
    count.args([
        "rev-list",
        "--count",
        &format!("--max-count={}", per_walk + 1),
        "--stdin",
        "--end-of-options",
    ]);
    let number = budget.git(count, budget.lines(roots.iter().map(|id| id.as_str()))?, 32)?;
    let history: u64 = number.trim_end().parse().map_err(|_| unavailable())?;
    budget.work = (walks + 1).saturating_mul(history);
    if history > per_walk {
        return Err(budget.over());
    }

    // A ref moved on disk while the store still supplies its old tip.
    // Retry without caching an incomplete structure for that input digest.
    // Look up only the requested names. Match their raw and fully peeled
    // identities, including nested annotated tags. Each pair must resolve
    // exactly once and the final object must be a commit.
    let mut input = Vec::new();
    for t in tags {
        if input.len() + 2 * t.name.len() + 5 > MAX_BYTES as usize {
            return Err(budget.over());
        }
        input.extend_from_slice(t.name.as_bytes());
        input.push(b'\n');
        input.extend_from_slice(t.name.as_bytes());
        input.extend_from_slice(b"^{}\n");
    }
    let mut verify = opts.git_in(dir);
    verify.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
    let verified = budget.git(verify, input, MAX_BYTES)?;
    let mut rows = verified.lines();
    for t in tags {
        let Some((oid, ty)) = rows.next().and_then(|r| r.split_once(' ')) else {
            return Err(unavailable());
        };
        if oid != t.oid.as_str() || !matches!(ty, "tag" | "commit") {
            return Err(unavailable());
        }
        if rows.next().and_then(|r| r.split_once(' ')) != Some((t.commit().as_str(), "commit")) {
            return Err(unavailable());
        }
    }
    if rows.next().is_some() {
        return Err(unavailable());
    }
    let targets: BTreeSet<_> = tags.iter().map(|t| t.commit()).collect();
    let mut reached = Reached::new();
    for (class, heads) in groups {
        let heads: Vec<_> = heads.iter().collect();
        for chunk in heads.chunks(CHUNK) {
            budget.remaining()?;
            let mut walk = opts.git_in(dir);
            walk.env("GIT_SHALLOW_FILE", "/dev/null");
            walk.args([
                "rev-list",
                &format!("--max-count={}", history + 1),
                "--stdin",
                "--end-of-options",
            ]);
            *actual_walks += 1;
            let commits = budget.git(
                walk,
                budget.lines(chunk.iter().map(|id| id.as_str()))?,
                65 * (history + 1),
            )?;
            if commits.lines().count() as u64 > history {
                return Err(budget.over());
            }
            for line in commits.lines() {
                let id = Oid::new(line.to_owned()).map_err(|_| unavailable())?;
                if targets.contains(&id) {
                    reached.entry(id).or_default().insert(class.clone());
                }
            }
        }
    }
    budget.remaining()?;
    Ok(reached)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn assert_reaped() {
        let pid = LAST_CHILD.with(|pid| pid.replace(0));
        assert_ne!(pid, 0, "child was started");
        // SAFETY: waitpid permits a null status pointer. Probe only the pid
        // just spawned on this thread. WNOHANG never blocks the test.
        #[allow(unsafe_code)]
        let result =
            unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(result, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn deadline_and_output_limits_reap_the_child() {
        let budget = Budget {
            start: Instant::now() - TIMEOUT + Duration::from_millis(300),
            walks: 1,
            work: 2,
        };
        let mut sleeper = Command::new("/bin/sleep");
        sleeper.arg("10");
        assert!(matches!(
            budget.git(sleeper, Vec::new(), 32),
            Err(DeriveError::Held(StructureHold::ReachTimeout { .. }))
        ));
        assert_reaped();
        let budget = Budget {
            start: Instant::now(),
            walks: 1,
            work: 2,
        };
        let mut cmd = lanternfish_core::git::hardened_git();
        cmd.arg("--version");
        assert!(matches!(
            budget.git(cmd, Vec::new(), 2),
            Err(DeriveError::Held(StructureHold::ReachBudget { .. }))
        ));
        assert_reaped();
    }
}

//! What one index run takes from repositories, whose content is untrusted.
//!
//! - **A repository** is measured over all its indexed refs before anything
//!   of it is read ([`check_repo`]): past [`IndexLimits::repo`] the run fails
//!   with [`lanternfish_core::Error::GitLimit`], which names it.
//! - **An overlay** holds the changed paths of every ref, one by one: refs
//!   share nothing there, as they do in a base. So it has a bound of its own
//!   ([`OverlayFull`]), which says nothing against the repository: a new one
//!   with many refs passes it. Its content goes into a new base instead.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;
use lanternfish_core::git::child::LimitKind;
use lanternfish_core::git::size::{Measured, RepoLimits};
use lanternfish_core::{Error, GitRepo, RepoEntry};

/// Entries of an overlay and the bytes of their paths **[T]**. An entry is
/// an added or a hidden path of one ref; it costs about 200 bytes and its
/// path while the overlay is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayRoom {
    /// Entries.
    pub entries: u64,
    /// Path bytes.
    pub path_bytes: u64,
}

/// Bounds of an index run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexLimits {
    /// Of one repository, over all its refs.
    pub repo: RepoLimits,
    /// Of one repository's part of an overlay.
    pub overlay_repo: OverlayRoom,
    /// Of a whole overlay.
    pub overlay: OverlayRoom,
    /// How long a full build may work on one repository **[T]**: measuring
    /// it, listing its refs and reading its content. The others wait
    /// meanwhile. Looked at between two files, so one call of git can take
    /// it further.
    pub build_time: Duration,
}

impl Default for IndexLimits {
    fn default() -> Self {
        IndexLimits {
            repo: RepoLimits::INDEX,
            overlay_repo: OverlayRoom {
                entries: 1_000_000,
                path_bytes: 128 << 20,
            },
            overlay: OverlayRoom {
                entries: 4_000_000,
                path_bytes: 512 << 20,
            },
            build_time: Duration::from_secs(15 * 60),
        }
    }
}

/// How long a full build has worked on each repository, by id.
#[derive(Debug, Default)]
pub(crate) struct BuildClock {
    spent: BTreeMap<String, Duration>,
}

/// Test only (`test-seams`), as [`TEST_BUILD_TIME`] for a binary: an id,
/// `=` and seconds.
pub const TEST_BUILD_TIME_ENV: &str = "LANTERNFISH_TEST_BUILD_TIME";

/// Test only (`test-seams`): time a build is taken to need for the
/// repository of an id, on top of what it does need.
#[cfg(feature = "test-seams")]
pub static TEST_BUILD_TIME: Mutex<BTreeMap<String, Duration>> = Mutex::new(BTreeMap::new());

fn test_build_time(_repo_id: &str) -> Duration {
    #[cfg(feature = "test-seams")]
    {
        if let Ok(v) = std::env::var(TEST_BUILD_TIME_ENV)
            && let Some((id, s)) = v.split_once('=')
            && id == _repo_id
        {
            return Duration::from_secs(s.parse().unwrap_or_default());
        }
        let t = TEST_BUILD_TIME.lock().unwrap_or_else(|e| e.into_inner());
        t.get(_repo_id).copied().unwrap_or_default()
    }
    #[cfg(not(feature = "test-seams"))]
    Duration::ZERO
}

impl BuildClock {
    /// [`check_repo`], and what that took.
    pub(crate) fn check_repo(
        &mut self,
        git: &GitRepo,
        repo: &RepoEntry,
        limits: &IndexLimits,
    ) -> Result<()> {
        let start = Instant::now();
        check_repo(git, repo, limits)?;
        self.spent.insert(repo.repo_id.clone(), start.elapsed());
        Ok(())
    }

    /// When the time for `repo` ends if work on it goes on now.
    pub(crate) fn until(&self, repo: &RepoEntry, limits: &IndexLimits) -> Instant {
        let spent = self.spent.get(&repo.repo_id).copied().unwrap_or_default();
        let spent = spent.saturating_add(test_build_time(&repo.repo_id));
        Instant::now() + limits.build_time.saturating_sub(spent)
    }
}

/// The error for a repository that takes too long.
pub(crate) fn too_long(repo: &RepoEntry) -> Error {
    Error::GitLimit {
        git_dir: Some(repo.mirror_path.clone()),
        kind: LimitKind::BuildTime,
    }
}

/// Memory and size bounds of a build or an update.
#[derive(Debug, Clone, Copy, Default)]
pub struct BuildOpts {
    /// Postings held in RAM ([`crate::IndexBuilder::set_memory_budget`]).
    pub memory_budget: Option<usize>,
    /// What is taken from repositories.
    pub limits: IndexLimits,
}

impl BuildOpts {
    pub(crate) fn budget(memory_budget: Option<usize>) -> Self {
        BuildOpts {
            memory_budget,
            ..Default::default()
        }
    }
}

/// An update stopped because its overlay would pass its bound: the manifest
/// needs a new base. Nothing was published.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the changes do not fit an overlay ({repo_id} has the most); a new base takes them")]
pub struct OverlayFull {
    /// The repository whose changes are too many, or, when all of them
    /// together are, the one with the most.
    pub repo_id: String,
}

/// The [`OverlayFull`] behind `e`, if that stopped the update.
pub fn overlay_full(e: &anyhow::Error) -> Option<&OverlayFull> {
    e.chain().find_map(|c| c.downcast_ref())
}

/// Repositories measured in this process, by mirror. Trees are named by
/// their content, so a measure of them stays true.
static MEASURED: Mutex<BTreeMap<PathBuf, Measured>> = Mutex::new(BTreeMap::new());

/// An error unless all of `repo`'s refs together are within `limits`.
/// Measuring takes at most the time a build has for the repository.
pub(crate) fn check_repo(git: &GitRepo, repo: &RepoEntry, limits: &IndexLimits) -> Result<()> {
    let lock = || MEASURED.lock().unwrap_or_else(|e| e.into_inner());
    let refs: Vec<(&str, &str)> = repo
        .refs
        .iter()
        .map(|r| (r.name.as_str(), r.root_tree.as_str()))
        .collect();
    let last = lock().get(&repo.mirror_path).cloned();
    let within = RepoLimits {
        time: limits.repo.time.min(limits.build_time),
        ..limits.repo
    };
    let m = Measured::of(git, &refs, &within, last).map_err(|e| match e {
        Error::GitLimit {
            kind: LimitKind::Time,
            ..
        } => too_long(repo),
        e => e,
    })?;
    lock().insert(repo.mirror_path.clone(), m);
    Ok(())
}

/// The room taken in an overlay while it is made.
///
/// Only a change is ever refused. What the served overlay holds already is
/// counted, and never stops an update by itself: leaving it out is no way
/// to make room, and an overlay from before these bounds can be over them.
/// Such a repository, over its own bound and not changed, takes nothing
/// from the room of the others.
#[derive(Debug)]
pub(crate) struct OverlayUse {
    limits: IndexLimits,
    /// Taken by the repositories before the current one.
    before: OverlayRoom,
    /// The current repository's part, and the changed entries in it.
    repo: OverlayRoom,
    fresh: OverlayRoom,
    repo_id: String,
    /// The repositories with the most changed entries, and with the most
    /// bytes of changed paths.
    most_entries: Option<(u64, String)>,
    most_bytes: Option<(u64, String)>,
}

const NONE: OverlayRoom = OverlayRoom {
    entries: 0,
    path_bytes: 0,
};

impl OverlayRoom {
    fn plus(self, o: OverlayRoom) -> OverlayRoom {
        OverlayRoom {
            entries: self.entries.saturating_add(o.entries),
            path_bytes: self.path_bytes.saturating_add(o.path_bytes),
        }
    }

    fn within(self, limit: OverlayRoom) -> bool {
        self.entries <= limit.entries && self.path_bytes <= limit.path_bytes
    }
}

impl OverlayUse {
    pub(crate) fn new(limits: IndexLimits) -> Self {
        OverlayUse {
            limits,
            before: NONE,
            repo: NONE,
            fresh: NONE,
            repo_id: String::new(),
            most_entries: None,
            most_bytes: None,
        }
    }

    pub(crate) fn begin_repo(&mut self, repo_id: &str) {
        self.before = self.all();
        self.repo = NONE;
        self.fresh = NONE;
        repo_id.clone_into(&mut self.repo_id);
    }

    /// What counts against the bound of the whole overlay.
    fn all(&self) -> OverlayRoom {
        if self.fresh.entries == 0 && !self.repo.within(self.limits.overlay_repo) {
            return self.before;
        }
        self.before.plus(self.repo)
    }

    /// Entries the current repository may still change.
    pub(crate) fn room(&self) -> u64 {
        let all = self.before.plus(self.repo).entries;
        let own = self.limits.overlay_repo.entries;
        let left = own.saturating_sub(self.repo.entries);
        left.min(self.limits.overlay.entries.saturating_sub(all))
    }

    /// Most bytes a comparison of two trees that still fits can take: a
    /// record is the path, two modes, two ids and a few separators.
    pub(crate) fn diff_bytes(&self) -> u64 {
        self.limits.overlay_repo.path_bytes + 160 * self.limits.overlay_repo.entries
    }

    /// Take room for entries of the current repository. `changed`: they are
    /// not as the served overlay has them. An error names a repository with
    /// such entries.
    pub(crate) fn take(
        &mut self,
        entries: u64,
        path_bytes: u64,
        changed: bool,
    ) -> Result<(), OverlayFull> {
        let more = OverlayRoom {
            entries,
            path_bytes,
        };
        self.repo = self.repo.plus(more);
        if changed && entries > 0 {
            self.fresh = self.fresh.plus(more);
            for (most, n) in [
                (&mut self.most_entries, self.fresh.entries),
                (&mut self.most_bytes, self.fresh.path_bytes),
            ] {
                if most.as_ref().is_none_or(|m| m.0 < n) {
                    *most = Some((n, self.repo_id.clone()));
                }
            }
        }
        if self.fresh.entries > 0 && !self.repo.within(self.limits.overlay_repo) {
            return Err(self.this_repo());
        }
        let (all, limit) = (self.all(), self.limits.overlay);
        let most = if all.entries > limit.entries {
            &self.most_entries
        } else if all.path_bytes > limit.path_bytes {
            &self.most_bytes
        } else {
            &None
        };
        match most {
            Some((_, repo_id)) => Err(OverlayFull {
                repo_id: repo_id.clone(),
            }),
            None => Ok(()),
        }
    }

    /// The error for a change of the current repository with more entries
    /// than [`OverlayUse::room`].
    pub(crate) fn over_room(&mut self) -> OverlayFull {
        let more = self.room().saturating_add(1);
        match self.take(more, 0, true) {
            Err(e) => e,
            Ok(()) => self.this_repo(),
        }
    }

    /// The error for a change too large by itself.
    pub(crate) fn this_repo(&self) -> OverlayFull {
        OverlayFull {
            repo_id: self.repo_id.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The time to measure a repository is taken from its time in a build.
    #[test]
    fn measuring_counts_as_building() {
        let d = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(d.path())
            .status();
        assert!(init.unwrap().success());
        let git = GitRepo::open(d.path()).unwrap();
        let repo = RepoEntry {
            repo_id: "r".into(),
            mirror_path: d.path().into(),
            clone_url: String::new(),
            host: String::new(),
            hash_algo: git.hash_algo(),
            default_branch: "refs/heads/main".into(),
            refs: Vec::new(),
        };
        let limits = IndexLimits::default();
        let mut clock = BuildClock::default();
        clock.check_repo(&git, &repo, &limits).unwrap();
        assert!(clock.spent["r"] > Duration::ZERO);
        clock.spent.insert("r".into(), limits.build_time / 2);
        let left = clock.until(&repo, &limits) - Instant::now();
        assert!(left <= limits.build_time / 2);
    }

    fn room(entries: u64, path_bytes: u64) -> OverlayRoom {
        OverlayRoom {
            entries,
            path_bytes,
        }
    }

    /// Takes `(repository, entries, path bytes, changed)` in order, with
    /// bounds of 10 entries and 100 bytes for one and 25 and 250 for all:
    /// the repository an error names.
    fn take(parts: &[(&str, u64, u64, bool)]) -> Option<String> {
        let mut u = OverlayUse::new(IndexLimits {
            overlay_repo: room(10, 100),
            overlay: room(25, 250),
            ..Default::default()
        });
        let mut last = "";
        for (repo, entries, bytes, changed) in parts {
            if *repo != last {
                u.begin_repo(repo);
                last = repo;
            }
            if let Err(e) = u.take(*entries, *bytes, *changed) {
                return Some(e.repo_id);
            }
        }
        None
    }

    #[test]
    fn each_bound_of_an_overlay_holds_by_itself() {
        assert_eq!(take(&[("a", 10, 100, true)]), None);
        assert_eq!(take(&[("a", 11, 0, true)]).as_deref(), Some("a"));
        assert_eq!(take(&[("a", 1, 101, true)]).as_deref(), Some("a"));
        let two = [("a", 10, 100, true), ("b", 10, 100, true)];
        assert_eq!(take(&[&two[..], &[("c", 5, 50, true)]].concat()), None);
        // Over the bound of all: the one with the most of what is over.
        let c = [("c", 6, 0, true)];
        assert_eq!(take(&[&two[..], &c].concat()).as_deref(), Some("a"));
        let bytes = [("a", 9, 80, true), ("b", 8, 95, true), ("c", 1, 76, true)];
        assert_eq!(take(&bytes).as_deref(), Some("b"));
        // Its own bound, although another one has more entries.
        let own = [("a", 10, 0, true), ("b", 1, 101, true)];
        assert_eq!(take(&own).as_deref(), Some("b"));
    }

    /// Entries that are served already count, and only a changed one is
    /// named, whichever comes first.
    #[test]
    fn only_a_change_is_refused() {
        assert_eq!(take(&[("a", 99, 9999, false)]), None);
        let many = [
            ("a", 10, 1, false),
            ("b", 10, 1, false),
            ("c", 10, 1, false),
        ];
        assert_eq!(take(&many), None);
        for at in 0..=many.len() {
            let mut parts = many.to_vec();
            parts.insert(at, ("new", 1, 1, true));
            assert_eq!(take(&parts).as_deref(), Some("new"), "{at}");
            // Nothing in it: no reason to refuse it.
            parts[at] = ("new", 0, 0, true);
            assert_eq!(take(&parts), None, "{at}");
        }
        // Over its own bound as it is served, it takes no room from others,
        // and may not grow.
        let one = [("a", 11, 1, false), ("b", 10, 1, true), ("c", 10, 1, true)];
        assert_eq!(take(&one), None);
        for a in [
            [("a", 11, 1, false), ("a", 1, 1, true)],
            [("a", 1, 1, true), ("a", 11, 1, false)],
        ] {
            assert_eq!(take(&a).as_deref(), Some("a"));
        }
        // The one whose change is the largest, not the one that has the most.
        let fresh = [
            ("a", 9, 1, false),
            ("a", 1, 1, true),
            ("b", 5, 1, true),
            ("c", 10, 1, false),
            ("d", 1, 1, true),
        ];
        assert_eq!(take(&fresh).as_deref(), Some("b"));
    }

    #[test]
    fn the_room_left_is_what_can_be_taken() {
        let limits = IndexLimits {
            overlay_repo: room(10, 100),
            overlay: room(25, 250),
            ..Default::default()
        };
        let mut u = OverlayUse::new(limits);
        for (repo, had, left) in [("a", 3, 7), ("b", 10, 0), ("c", 9, 1), ("d", 1, 2)] {
            u.begin_repo(repo);
            assert!(u.take(had, 0, true).is_ok());
            assert_eq!(u.room(), left, "{repo}");
        }
        assert_eq!(u.over_room().repo_id, "b");
        // Over it already.
        let mut u = OverlayUse::new(limits);
        u.begin_repo("a");
        u.take(40, 0, false).unwrap();
        assert_eq!(u.room(), 0);
        assert_eq!(u.over_room().repo_id, "a");
    }
}

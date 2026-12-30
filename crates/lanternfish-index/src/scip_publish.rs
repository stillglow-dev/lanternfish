//! Putting prepared files and the table in place with a segment.
//!
//! [`Publisher::start`] finds out once whether the index directory can hold
//! precise data. [`Publisher::stage`] writes what
//! [`prepare`](super::Preparer::prepare) gave for a commit into the
//! [`STAGING_DIR`]. A build or an update that is given a [`Request`] then
//! links the files that its segment's commits need into the segment and writes
//! the segment's [`table`]. No byte of a prepared file is copied: a file is
//! written once, when it is staged.
//!
//! ```text
//! <index dir>/scip-staging/<name-hash>.lfprep               staged
//! <index dir>/scip-staging/.lanternfish-tmp-lfprep-<16 hex> being written
//! ```
//!
//! # What holds
//!
//! - **The request is the whole truth.** It names every commit that is to have
//!   precise data, and of each the prepared file by its content hash and what
//!   the store has for the commit now. A commit that is not in it has no row in
//!   the generation that is published, whatever the one before had: if nothing
//!   else changed since the base, an overlay is written for that alone.
//!   Without a request there is no commit.
//! - **A request that is older than one that was published is refused.** The
//!   newer may have withdrawn what it asks for, and has rows that it lacks. The
//!   segment is published with the rows of the newer one, nothing is given up or
//!   swept, and the operator is told ([`LogKind::LeftOut`]).
//! - **An update for another reason carries the rows over**
//!   ([`Publisher::carry_over`]). They are those of the newest request that was
//!   published, else, in a process that has published none yet, those of the
//!   serving table, read under the writer lock. The store is not asked: what it
//!   has now is for the next request. It is no newer request than those that
//!   were made, so one that waits is not refused for it.
//! - **A request counts as published once `CURRENT` names its generation**, also
//!   when the publish fails after that.
//! - **The caller makes the request anew from the store for each publish.** A
//!   [`Staged`] value is good for one, which takes it. After that the commit is
//!   asked for by its [`Expected`] file, and only as that of what the store has
//!   now: a file that was made from anything else gives no row.
//! - **A file is verified in full before it is linked or a row names it**,
//!   unless this publisher did so and its stamp is the same. One that fails
//!   costs its own commit the row; the operator is told and the rest is
//!   published.
//! - **A file comes from** the base, where it is named and stays; else, by one
//!   hard link, from the staging directory; else from a segment of the
//!   generation that is replaced, whose staged file is long gone.
//! - **A publish never fails because of any of this**, nor does opening an
//!   index. What went wrong is in [`Published`].
//! - Nothing here enters the statistics of a build.
//!
//! # What the caller must do
//!
//! **`now` is read from the store for every request.** It is what the store has
//! for the commit at this moment, and all that a publish compares a file with.
//! A [`Produced`] value that was kept from before can bring a withdrawn commit
//! back: it is equal to what the withdrawn file was made from, and nothing here
//! can tell. A commit for which the store has nothing is not to be in the
//! request.
//!
//! # After a restart
//!
//! A process that has just started has no [`Expected`] value. It takes them from
//! the table that serves the generation to be replaced ([`Recorded`],
//! [`Expected::recorded`]): the files that the commit's row names, and what the
//! table recorded of the store when they were made. The row is kept only when
//! `now` equals that in full, the manifest's hash and every index's. So a commit
//! whose store is unchanged is not prepared again, and one whose index was
//! changed or withdrawn is left out. A generation without a table has nothing to
//! carry over.
//!
//! # Off
//!
//! When a link or the table cannot be made, the segment is published **without
//! a table**. A reader looks for the table of the newest segment only
//! ([`Segment::serving`]), so it finds none and serves no precise data; the
//! table of the segment below is not asked. A table that says "off" would be
//! one more write, on a disk that has just refused one. The links that were
//! made stay: no table names them, they go with their segment, and the repair
//! takes them from there.
//!
//! # What is removed
//!
//! A publish removes a staged file in three cases only:
//!
//! - it linked the file into the segment, the segment's table names it and the
//!   generation is published;
//! - the request says that it is given up ([`Request::give_up`]), because its
//!   commit is no longer served or its index was withdrawn;
//! - the request says that leftovers are to be swept
//!   ([`Request::sweep_leftovers`]), the file is one, the request does not ask
//!   for it and the published table does not name it.
//!
//! In each only the very file that was linked or was there then: one that was
//! staged again under its name since stays. Any other staged file is left
//! alone, whatever its age, also one that the base has already: that is for
//! the caller to give up. A publish without a request touches nothing that is
//! staged.
//!
//! **Leftovers** are the staged files that were there when the publisher
//! started: regular files of the exact name, by name and stamp. The process that
//! staged them has ended, and no one holds a value to give them up by. The
//! directory is listed that once, so a file that this process staged is never
//! one. One stops being a leftover when this process stages its name again, and
//! when a request asks for it as that of what the store has now: from then on it
//! is as any other staged file. One that is asked for and is of something else
//! is spared by that publish and stays a leftover. What a sweep could not remove
//! because the staging directory was in use goes with the next publish, unless
//! that asks for it.
//!
//! What else removes from the staging directory cannot lose wanted work:
//!
//! - garbage collection, the cleanup before a build and the first build in a
//!   directory take what killed writers left, by its temporary name: no
//!   [`Staged`] value was given for it, and one who is writing holds the lock;
//! - `nav strip` takes that and the files that a live segment's table names
//!   and has whole: a publish that asks for one links it from there.
//!
//! Links go with their segment. All of it is regular files of the exact names
//! above, and the staging directory itself when it is empty.
//!
//! # Letter case
//!
//! On a file system that takes `AB` and `ab` for one name, a file that is
//! listed with uppercase hex answers to the lowercase name that is asked for.
//!
//! - **What is removed from the staging directory is decided by the name as
//!   the directory lists it**, also when it was found by asking for its name.
//!   One of another letter case is not ours and stays.
//! - **Nothing is staged under a name that the staging directory lists in
//!   another letter case**: a rename onto it would replace that file. The operator
//!   is told, and the commit has no row until the other file is gone. It is the
//!   same on a file system on which the two are different names.
//! - **What is opened by its name is safe whatever name it is listed by.** It is
//!   verified against the hash that the row has, before the row names it. The
//!   stamps of the files that need not be read again are in this process's
//!   memory only, and a file gets there only when this process has verified
//!   it. A stamp has the file's device, inode, size and times, so another file
//!   that answers to the name has another stamp and is verified itself. After
//!   links were made or removed a known stamp is renewed only for the same
//!   device, inode, size and time of the last write: see the cost, below.
//!
//! # The lock
//!
//! Staging holds a lock on the staging directory and not the writer lock, so
//! that it never turns a writer away. Whoever removes staged files takes it
//! too; when it is held for more than a moment, they are left to the next
//! publish. No one waits for it under the publish lock, which readers need:
//! there it is tried once. The directory is removed under it only, and one who
//! waited sees that it is another by then.
//!
//! # Cost
//!
//! A file is read when it is staged and when it is first linked, and only its
//! directory: `d` bytes, never its records. After that a [`Publisher`] knows it
//! by its stamp, the one that a table knows its files by, and a publish that
//! finds the stamp and the size as they were does not open it. For `C` commits
//! with `F` files, of which `L` are not in the base and `U` were not yet
//! verified by this publisher where they are, and with `I` indexes in all, a
//! publish takes under the writer lock
//!
//! ```text
//! calls          at most 8 * F lstat, L link, U open
//! bytes read     U * d + 2 * (the base's table, in an update)
//! bytes written  T = 128 + 76 * C + 48 * F + 64 * I, the new table
//! ```
//!
//! so that an update which adds one commit reads one file's directory. After a
//! start each file is read once more, as nothing is known of any. So is one that
//! was forgotten ([`Publisher::forget`]).
//!
//! The making and the removal of links change a file's `ctime`, which is in the
//! stamp. So what this publish linked is known by its stamp after the publish,
//! if device, inode, size and time of the last write are still those that were
//! verified. A write in place during the publish that puts that time back is
//! not seen here. It is when a table is asked for the file: that verifies by
//! itself before anything is served. The table is off for everyone then, and
//! each later one that names the file will be: whoever is told of it has the
//! publisher forget the file and publishes again.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;

use super::prepared::{
    EXTENSION, Stamp, Temp, WriteError, Written, is_file_name, temp_in, temp_name,
};
use super::preparer::Eligible;
use super::table::{
    self, Linked, LogKind, LogLine, OperatorOnly, Produced, Recorded, Row, Segment, TABLE_FILE,
    TableFile, told, told_lines, told_of_row,
};
use super::{Prepared, View};
use crate::locks::{PUBLISH_LOCK_PAUSE, PUBLISH_WAIT, PublishMode};
use crate::snapshot::{SnapshotRecord, fsync, read_record};
use crate::update::test_fault;

/// Where prepared files are staged, in the index directory.
pub const STAGING_DIR: &str = "scip-staging";

/// How long cleanup waits for the staging directory. A process that is being
/// started holds every lock of the one that starts it for a moment.
const A_MOMENT: Duration = Duration::from_secs(1);

const IN_USE: &str = "the staging directory is in use";

/// Makes the second path a hard link to the first.
type Link = fn(&Path, &Path) -> io::Result<()>;

fn hard_link(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)
}

fn not_written(why: impl fmt::Display) -> OperatorOnly {
    told(LogKind::ScipNotWritten, why)
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(feature = "test-seams")]
thread_local! {
    static PAUSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static AT_BEGIN: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// How often this thread has waited for the staging directory (tests).
#[cfg(feature = "test-seams")]
pub fn pauses_for_test() -> u64 {
    PAUSES.with(std::cell::Cell::get)
}

/// Run `what` once, in this thread's next publish, after its request was made
/// and before the publish looks at anything of it (tests).
#[cfg(feature = "test-seams")]
pub fn at_begin_for_test(what: impl FnOnce() + 'static) {
    AT_BEGIN.with(|at| at.set(Some(Box::new(what))));
}

/// Wait a little for the staging directory.
fn pause() {
    #[cfg(feature = "test-seams")]
    PAUSES.with(|n| n.set(n.get() + 1));
    std::thread::sleep(PUBLISH_LOCK_PAUSE);
}

// ----------------------------------------------------------------- staging

/// Whether files can be hard-linked in the index directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Links {
    /// Another had the staging directory, so it was not tried.
    Unknown,
    On,
    /// It was tried and failed: until the next start.
    Off,
}

/// Stages prepared files in one index directory and publishes them. There is
/// one for a process and an index directory: it knows which files were
/// verified. `Debug` shows only whether links work.
pub struct Publisher {
    dir: PathBuf,
    link: Link,
    links: Mutex<Links>,
    /// The files that were verified where a table names them, by name: the
    /// binding, and the stamp that each had.
    verified: Mutex<HashMap<String, ([u8; 32], Stamp)>>,
    /// The staged files, by name, that a publish was done with and could not
    /// remove.
    pending: Mutex<HashMap<String, Stamp>>,
    /// The staged files, by name, that were there at the start and that nobody
    /// has asked for since.
    leftovers: Mutex<HashMap<String, Stamp>>,
    /// How many requests were made.
    made: AtomicU64,
    /// The newest request that was published: its number, and what it asked for,
    /// which is none until this process has published something.
    newest: Mutex<(u64, Option<Vec<Asked>>)>,
}

impl fmt::Debug for Publisher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Publisher")
            .field("links", &*lock(&self.links))
            .finish_non_exhaustive()
    }
}

impl Publisher {
    /// Try once whether files can be hard-linked in the index directory `dir`,
    /// which is made if it is not there. When they cannot, precise data is off
    /// until the next start: [`stage`](Self::stage) refuses, whatever is
    /// published has no table, and no repair is asked for. The operator is told
    /// here and not again.
    ///
    /// When another holds the staging directory for too long, nothing is known
    /// yet. The operator is told, and each publish tries again until one could:
    /// those that could not have no table and ask for a repair.
    ///
    /// What is staged already is remembered as left by a process that has
    /// ended: see [`Request::sweep_leftovers`].
    pub fn start(dir: &Path) -> (Publisher, Option<OperatorOnly>) {
        Publisher::start_with(dir, hard_link, PUBLISH_WAIT)
    }

    /// As [`start`](Self::start), with `link` in the place of the system's
    /// (tests).
    #[cfg(feature = "test-seams")]
    pub fn start_linking_with_for_test(
        dir: &Path,
        link: fn(&Path, &Path) -> io::Result<()>,
    ) -> (Publisher, Option<OperatorOnly>) {
        Publisher::start_with(dir, link, PUBLISH_WAIT)
    }

    /// As [`start_linking_with_for_test`](Self::start_linking_with_for_test),
    /// without waiting for the staging directory (tests).
    #[cfg(feature = "test-seams")]
    pub fn start_at_once_for_test(
        dir: &Path,
        link: fn(&Path, &Path) -> io::Result<()>,
    ) -> (Publisher, Option<OperatorOnly>) {
        Publisher::start_with(dir, link, Duration::ZERO)
    }

    fn start_with(dir: &Path, link: Link, wait: Duration) -> (Publisher, Option<OperatorOnly>) {
        let publisher = Publisher {
            dir: dir.to_path_buf(),
            link,
            links: Mutex::new(Links::Unknown),
            verified: Mutex::default(),
            pending: Mutex::default(),
            leftovers: Mutex::default(),
            made: AtomicU64::new(0),
            newest: Mutex::default(),
        };
        // Before anything can be staged by this publisher.
        let unlisted = match leftovers_in(dir) {
            Ok(found) => {
                *lock(&publisher.leftovers) = found;
                None
            }
            Err(e) => Some(told(LogKind::Staging, format!("{e:#}"))),
        };
        let (_, event) = publisher.probed(wait);
        // A directory that cannot be listed can seldom be used: that is told
        // first.
        (publisher, event.or(unlisted))
    }

    /// Whether files can be linked, tried now if it is not known; and what the
    /// operator is told of that.
    ///
    /// The wait is for the staging directory: another process, or a thread of
    /// this one, stages or cleans up there. `links` is not locked meanwhile: a
    /// publish asks for it too, under the locks that writers and readers need,
    /// and has a shorter wait of its own.
    fn probed(&self, wait: Duration) -> (Links, Option<OperatorOnly>) {
        let known = *lock(&self.links);
        if known != Links::Unknown {
            return (known, None);
        }
        let tried = probe(&self.dir, self.link, wait);
        let mut links = lock(&self.links);
        if *links != Links::Unknown {
            // Another found it out meanwhile, and told of it.
            return (*links, None);
        }
        let event = match tried {
            Ok(true) => {
                *links = Links::On;
                None
            }
            Ok(false) => Some(not_written(
                "the staging directory is in use: whether a file can be hard-linked is not known",
            )),
            Err(e) => {
                *links = Links::Off;
                let e = e.context("a file cannot be hard-linked");
                Some(not_written(format!("{e:#}")))
            }
        };
        (*links, event)
    }

    /// Whether it is known that files can be hard-linked: without that nothing is
    /// staged and no table is written.
    pub fn can_link(&self) -> bool {
        *lock(&self.links) == Links::On
    }

    /// The index directory.
    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Write `prepared` into the staging directory, synced and under its name,
    /// and verify it there. `produced` is what it was made from. It waits for
    /// others that stage or clean up.
    pub fn stage(&self, prepared: &Prepared, produced: Produced) -> Result<Staged, StageError> {
        if *lock(&self.links) == Links::Off {
            return Err(StageError::Off);
        }
        let staging = Staging::make(&self.dir, PUBLISH_WAIT)
            .map_err(|e| StageError::Write(not_staged(prepared, format!("{e:#}"))))?
            .ok_or_else(|| StageError::Write(not_staged(prepared, IN_USE)))?;
        self.stage_in(&staging, prepared, produced, &mut |_| true)
    }

    /// Hold the staging directory, to stage several commits. None when nothing
    /// can be staged now, and what the operator is told of that: nothing when
    /// links are off, which was told at the start.
    pub(super) fn stager(&self) -> (Option<Stager<'_>>, Option<OperatorOnly>) {
        // Known before the directory is held: whoever publishes meanwhile could
        // not find it out.
        let (links, event) = self.probed(PUBLISH_WAIT);
        if links != Links::On {
            return (None, event);
        }
        match Staging::make(&self.dir, PUBLISH_WAIT) {
            Ok(Some(staging)) => {
                let publisher = self;
                (Some(Stager { publisher, staging }), None)
            }
            Ok(None) => (None, Some(told(LogKind::Staged, IN_USE))),
            Err(e) => (None, Some(told(LogKind::Staged, format!("{e:#}")))),
        }
    }

    fn stage_in(
        &self,
        staging: &Staging,
        prepared: &Prepared,
        produced: Produced,
        has_room: &mut dyn FnMut(u64) -> bool,
    ) -> Result<Staged, StageError> {
        let failed = |why: &dyn fmt::Display| not_staged(prepared, why);
        let written = prepared
            .write_if(&staging.path, has_room)
            .map_err(|e| match &e {
                WriteError::TooLarge => StageError::TooLarge(failed(&e)),
                WriteError::NoRoom => StageError::NoRoom,
                WriteError::NameTaken => StageError::NameTaken(failed(&e)),
                WriteError::Io(_) => StageError::Write(failed(&e)),
            })?;
        let row = Row::of(prepared, &written, produced);
        for file in row.distinct_files() {
            // It has replaced what an ended process left under the name.
            lock(&self.leftovers).remove(&file.file_name());
        }
        let there = Segment::base(&staging.path);
        for file in row.distinct_files() {
            table::verify(&there, &row, &file).map_err(|e| StageError::Write(failed(&e)))?;
        }
        test_fault("scip_staged");
        Ok(Staged {
            expected: Expected { row },
            written,
        })
    }

    /// What a build or an update is to publish, to be filled with every commit
    /// that is to have precise data. It is made anew from the store for each
    /// publish. Once it is published, one that was made before it is refused:
    /// the operator is told, and what is published has the rows of the newer.
    pub fn request(&self) -> Request<'_> {
        Request {
            publisher: self,
            number: self.made.fetch_add(1, Ordering::Relaxed) + 1,
            asked: Vec::new(),
            given_up: HashMap::new(),
            sweep: false,
            carries: false,
            gone: HashSet::new(),
            unadded: HashSet::new(),
        }
    }

    /// For an update or a build that is made for another reason than precise
    /// data, which without a request would drop every row: the rows as they are,
    /// but for what is [`without`](Request::without). It waits for no one, and
    /// what cannot be carried over is told and asks for a repair. No request is
    /// refused because of it.
    pub fn carry_over(&self) -> Request<'_> {
        Request {
            publisher: self,
            number: 0,
            asked: Vec::new(),
            given_up: HashMap::new(),
            sweep: false,
            carries: true,
            gone: HashSet::new(),
            unadded: HashSet::new(),
        }
    }

    /// Forget that a file was verified: a table found it bad later
    /// ([`LogKind::File`]). `file` is its name, which is the hash of its
    /// content, as [`LogRecord::file`](table::LogRecord::file) gives it. It is
    /// verified in full before the next publish names it, and left out if it is
    /// bad. A publish that runs meanwhile may still name it.
    pub fn forget(&self, file: &str) {
        lock(&self.verified).remove(file);
    }

    /// The stamp of `file` of `row`, where it is linked for `segment`. It is
    /// verified in full unless it is, by its stamp, the one that was.
    fn check(&self, segment: &Segment, row: &Row, file: &TableFile) -> Result<Stamp, String> {
        let there = table::stamp_of(segment, file);
        if let Some(stamp) = there.filter(|stamp| self.is_verified(row, file, stamp)) {
            return Ok(stamp);
        }
        match table::verify(segment, row, file) {
            Ok(stamp) => {
                self.set_verified(row, file, stamp);
                Ok(stamp)
            }
            Err(e) => {
                // One that is not there says nothing of the file elsewhere.
                if there.is_some() {
                    self.forget(&file.file_name());
                }
                Err(e)
            }
        }
    }

    fn is_verified(&self, row: &Row, file: &TableFile, stamp: &Stamp) -> bool {
        lock(&self.verified).get(&file.file_name()) == Some(&(row.binding(), *stamp))
    }

    fn set_verified(&self, row: &Row, file: &TableFile, stamp: Stamp) {
        lock(&self.verified).insert(file.file_name(), (row.binding(), stamp));
    }

    /// The verified file `name` has another stamp since a link was made or
    /// removed. One that was forgotten meanwhile stays so.
    fn renew(&self, name: &str, stamp: Stamp) {
        if let Some((_, known)) = lock(&self.verified).get_mut(name) {
            *known = stamp;
        }
    }
}

/// What the operator is told of a commit that was not staged.
fn not_staged(prepared: &Prepared, why: impl fmt::Display) -> OperatorOnly {
    let line = LogLine::new(&prepared.repo, &prepared.commit, why);
    told_lines(LogKind::Staged, vec![line])
}

/// The staging directory, held until this is dropped. Whoever publishes
/// meanwhile leaves the staged files that it is done with to the next publish.
pub(super) struct Stager<'p> {
    publisher: &'p Publisher,
    staging: Staging,
}

impl Stager<'_> {
    /// As [`Publisher::stage`], if there `has_room` for a file of the size that
    /// it is given: else [`StageError::NoRoom`], and nothing was written.
    pub(super) fn stage(
        &self,
        prepared: &Prepared,
        produced: Produced,
        has_room: &mut dyn FnMut(u64) -> bool,
    ) -> Result<Staged, StageError> {
        let publisher = self.publisher;
        publisher.stage_in(&self.staging, prepared, produced, has_room)
    }
}

/// Why nothing was staged. What is to be said of it is for the operator, so it
/// has no `Display` and is no `Error`, and `Debug` shows nothing:
///
/// ```compile_fail,E0277
/// use lanternfish_index::scip::publish::StageError;
/// fn told(e: StageError) -> String {
///     format!("{e}")
/// }
/// ```
pub enum StageError {
    /// Precise data is off until the next start: see [`Publisher::start`].
    Off,
    /// The prepared file would be too large: another try is of no use.
    TooLarge(OperatorOnly),
    /// The caller had no room for it: only the [`preparer`](super::preparer)
    /// sets a floor.
    NoRoom,
    /// The staging directory lists its name in another letter case. That file is
    /// not ours, and where letter case does not count this one would replace it.
    NameTaken(OperatorOnly),
    /// It could not be written.
    Write(OperatorOnly),
}

impl fmt::Debug for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StageError(..)")
    }
}

/// A commit whose prepared file was staged, for one publish: a [`Request`]
/// takes it. It cannot be copied, so that it is not at hand once its index was
/// withdrawn:
///
/// ```compile_fail,E0599
/// use lanternfish_index::scip::publish::Staged;
/// fn twice(staged: &Staged) -> Staged {
///     staged.clone()
/// }
/// ```
///
/// `Debug` shows nothing of it.
pub struct Staged {
    expected: Expected,
    written: Written,
}

impl Staged {
    /// Which file it is, for the request after the one that takes this.
    pub fn expected(&self) -> Expected {
        Expected {
            row: self.expected.row.clone(),
        }
    }

    /// What was written.
    pub fn written(&self) -> OperatorOnly {
        let w = &self.written;
        let text = format!(
            "{} bytes, {} files without labels, {} steps",
            w.bytes, w.not_stored, w.steps
        );
        told_of_row(LogKind::Staged, &w.name, &self.expected.row, text)
    }
}

impl fmt::Debug for Staged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Staged").finish_non_exhaustive()
    }
}

/// The identity of a commit's prepared file: the hash of its content, and what
/// it was made from. It says nothing of whether the commit is still to have
/// it: that is for the store, each time ([`Request::again`]). `Debug` shows
/// nothing of it.
///
/// **It is valid for one request.** The next one takes it anew from the table
/// that serves by then ([`recorded`](Self::recorded)), or from what was staged
/// since. So it cannot be copied:
///
/// ```compile_fail,E0599
/// use lanternfish_index::scip::publish::Expected;
/// fn twice(expected: Expected) -> (Expected, Expected) {
///     (expected.clone(), expected)
/// }
/// ```
#[derive(PartialEq, Eq)]
pub struct Expected {
    row: Row,
}

impl Expected {
    /// The files that the commit of `view` has in the generation that is to be
    /// replaced, and what they were made from, as its serving table recorded
    /// both; none when the commit has no row there. An error is of the table,
    /// for the operator.
    ///
    /// It is no word of the store: [`Request::again`] takes it with what the
    /// store has now.
    pub fn recorded(of: &Recorded, view: View<'_>) -> Result<Option<Expected>, OperatorOnly> {
        Ok(of.row(view)?.map(|row| Expected { row }))
    }

    /// As [`recorded`](Self::recorded), of a listing with this identity.
    pub(super) fn recorded_of(
        of: &Recorded,
        repo: &str,
        commit: &str,
        listing: &[u8; 32],
    ) -> Result<Option<Expected>, OperatorOnly> {
        let row = of.row_of(repo, commit, listing)?;
        Ok(row.map(|row| Expected { row }))
    }

    /// Whether the file was made from what the store has `now`.
    pub(super) fn is_made_from(&self, now: &Produced) -> bool {
        self.row.is_made_from(now)
    }

    /// The names of its files. Two that were made from different indexes can
    /// have one: the name is the hash of the content.
    pub(super) fn file_names(&self) -> impl Iterator<Item = String> {
        let files = self.row.distinct_files().into_iter();
        files.map(|file| file.file_name())
    }
}

impl fmt::Debug for Expected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Expected").finish_non_exhaustive()
    }
}

/// What a build or an update is to publish, which takes it: see
/// [`Publisher::request`].
///
/// **The caller makes it anew from the store for each publish.** With each
/// commit it says what the store has for it `now`, which it reads for this
/// request: a file that was made from something else is left out, and the
/// commit is to be prepared again. A commit for which the store has nothing any
/// more has no `now`, and is not to be in the request.
///
/// A publish that fails has taken it too. The files are still staged then, and
/// the next request asks for them by what is [`Expected`].
///
/// `Debug` shows only whether links work.
#[must_use = "it is to be published"]
pub struct Request<'a> {
    publisher: &'a Publisher,
    /// Of the publisher's requests, in the order in which they were made.
    number: u64,
    asked: Vec<Asked>,
    /// The staged files that are given up, by name, as they were then.
    given_up: HashMap<String, Stamp>,
    /// Leftovers are to be removed.
    sweep: bool,
    /// The rows are those that are there, and `asked` is empty.
    carries: bool,
    /// The bindings of the commits that get no row, whatever is asked.
    gone: HashSet<[u8; 32]>,
    /// The bindings of those that get none for want of room. Their files stay.
    unadded: HashSet<[u8; 32]>,
}

/// What a publish of a [`Request`] would change now ([`Request::wants`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wants {
    /// Nothing: it is to be dropped.
    Nothing,
    /// Only staged files would go.
    Cleanup,
    /// There would be rows that are not there, and none would go.
    Rows,
    /// A row would go. It is of something that is no longer to be served, so it
    /// is not to wait.
    Removal,
}

impl fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("links", &*lock(&self.publisher.links))
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct Asked {
    row: Row,
    /// It was made from what the store has now.
    is_current: bool,
}

impl Request<'_> {
    /// Ask for a commit that was staged for this publish.
    pub fn staged(self, staged: Staged, now: &Produced) -> Self {
        self.again(&staged.expected, now)
    }

    /// Ask for a commit whose file was staged before, by this process or by one
    /// that has ended: it is linked from where it is, in the staging directory
    /// or in a segment of the generation that is replaced. `now` is read from
    /// the store for this request.
    pub fn again(mut self, expected: &Expected, now: &Produced) -> Self {
        self.asked.push(Asked {
            row: expected.row.clone(),
            is_current: expected.row.is_made_from(now),
        });
        self
    }

    /// Ask for a commit that is served, as it is, when it is not known what the
    /// store has now: an outage withdraws nothing. `expected` is what the serving
    /// table [recorded](Expected::recorded), and nothing else.
    pub(super) fn keep(mut self, expected: &Expected) -> Self {
        self.asked.push(Asked {
            row: expected.row.clone(),
            is_current: true,
        });
        self
    }

    /// The staged file is no longer wanted: its commit is not served any more,
    /// its index was withdrawn, or the generation that is live has the file. It
    /// is removed once this is published, unless this asks for it too and it
    /// could not be published. One that is staged after this call stays.
    pub fn give_up(mut self, expected: &Expected) -> Self {
        let staging = self.publisher.dir.join(STAGING_DIR);
        for file in expected.row.distinct_files() {
            let name = file.file_name();
            if is_dir(&staging)
                && let Some(stamp) = stamp_at(&staging.join(&name))
            {
                self.given_up.insert(name, stamp);
            }
        }
        self
    }

    /// These commits get no row, whatever is asked: they are not eligible any
    /// more since the request was made. Their numbers in the request stay.
    pub fn without<'e>(mut self, gone: impl IntoIterator<Item = &'e Eligible>) -> Self {
        self.gone.extend(gone.into_iter().map(Eligible::binding));
        self
    }

    /// What its publish would change, by the table that serves now. A publish
    /// writes a generation, so one that changes nothing is not to be made. Of a
    /// table that cannot be read it is not known: [`Wants::Rows`].
    pub fn wants(&self) -> Wants {
        let publisher = self.publisher;
        match self.changes() {
            None => return Wants::Rows,
            Some((true, _)) => return Wants::Removal,
            Some((false, true)) => return Wants::Rows,
            Some((false, false)) => {}
        }
        let sweeps = self.sweep && !lock(&publisher.leftovers).is_empty();
        match sweeps || !self.given_up.is_empty() || !lock(&publisher.pending).is_empty() {
            true => Wants::Cleanup,
            false => Wants::Nothing,
        }
    }

    /// For a publish without room: leave out each row that the table which serves
    /// now does not have as it is asked for. What is left only takes away. Of a
    /// commit whose row would change the old one goes, as it is of something that
    /// the store no longer has. The files of what is left out stay staged,
    /// whatever is given up or swept, the operator is told of each such commit,
    /// and a repair is asked for: the next request asks for them again. False when
    /// the table cannot be read: then it is not known what would be added, and the
    /// request is as it was.
    pub fn leave_out_additions(&mut self) -> bool {
        let Some(recorded) = self.recorded() else {
            return false;
        };
        let recorded: HashMap<_, _> = recorded.iter().map(|r| (r.binding(), r)).collect();
        let is_there = |row: &Row| recorded.get(&row.binding()).is_some_and(|r| r.is_as(row));
        let current = self.asked.iter().filter(|a| a.is_current);
        for Asked { row, .. } in current.filter(|a| !is_there(&a.row)) {
            self.unadded.insert(row.binding());
            for file in row.distinct_files() {
                self.given_up.remove(&file.file_name());
            }
        }
        true
    }

    /// Whether there would be anything to publish of this if its additions were
    /// [left out](Self::leave_out_additions); not when that is not known. The
    /// request stays as it is: it may be published when there is room after all.
    pub fn takes_away(&self) -> bool {
        let mut without = Request {
            publisher: self.publisher,
            number: self.number,
            asked: self.asked.clone(),
            given_up: self.given_up.clone(),
            sweep: self.sweep,
            carries: self.carries,
            gone: self.gone.clone(),
            unadded: self.unadded.clone(),
        };
        without.leave_out_additions() && without.wants() != Wants::Nothing
    }

    /// Whether [`leave_out_additions`](Self::leave_out_additions) has left
    /// something out.
    pub fn leaves_out(&self) -> bool {
        !self.unadded.is_empty()
    }

    /// The rows of the table that serves now; none when it cannot be read.
    fn recorded(&self) -> Option<Vec<Row>> {
        let publisher = self.publisher;
        let Some(rec) = read_record(&publisher.dir).ok()? else {
            return Some(Vec::new());
        };
        let recorded = Recorded::serving(&publisher.dir, &rec);
        match recorded.and_then(|recorded| recorded.rows()) {
            Err(why) if !why.is_unread() => Some(Vec::new()),
            rows => rows.ok(),
        }
    }

    /// Whether a row would go, and whether one would be added or changed, by the
    /// table that serves now; none when that cannot be read.
    fn changes(&self) -> Option<(bool, bool)> {
        let recorded = self.recorded()?;
        let all: Vec<Row> = self.asked.iter().map(|a| a.row.clone()).collect();
        let (fit, _) = table::fit(&all);
        let kept = fit.into_iter().map(|(n, _)| n);
        let kept = kept.filter(|n| self.asked[*n].is_current && !self.is_left_out(&all[*n]));
        let kept: HashMap<_, _> = kept.map(|n| (all[n].binding(), &all[n])).collect();
        let recorded: HashMap<_, _> = recorded.iter().map(|r| (r.binding(), r)).collect();
        let goes = recorded.keys().any(|binding| !kept.contains_key(binding));
        let is_there = |(of, row): (_, &&Row)| recorded.get(of).is_some_and(|r| r.is_as(row));
        // Without links no row can be added.
        let is_off = *lock(&self.publisher.links) == Links::Off;
        Some((goes, !is_off && !kept.iter().all(is_there)))
    }

    fn is_gone(&self, row: &Row) -> bool {
        self.gone.contains(&row.binding())
    }

    fn is_left_out(&self, row: &Row) -> bool {
        self.is_gone(row) || self.unadded.contains(&row.binding())
    }

    /// What is asked for but for the commits that get no row.
    fn without_left_out(&self) -> Vec<Asked> {
        let asked = self.asked.iter().filter(|a| !self.is_left_out(&a.row));
        asked.cloned().collect()
    }

    /// Once this is published, remove what ended processes left in the staging
    /// directory, but for what this asks for and what the published table names.
    /// Whoever says so has asked for every commit that is to have precise data,
    /// as in any request. Nothing that this process staged is touched. A process
    /// other than this one that stages in the same directory and is still
    /// running is not told from one that has ended.
    pub fn sweep_leftovers(mut self) -> Self {
        self.sweep = true;
        self
    }
}

/// What became of a [`Request`] in a generation that was published. It is for
/// whoever publishes, the operator's log and counters included, and no answer
/// may depend on it: it has no `Display` and no `Serialize`, and `Debug` shows nothing.
///
/// ```compile_fail,E0277
/// use lanternfish_index::scip::publish::Published;
/// fn told(published: Published) -> String {
///     serde_json::to_string(&published).unwrap()
/// }
/// ```
#[derive(Default)]
#[must_use = "an operator is to be told"]
pub struct Published {
    /// For the operator's log.
    pub events: Vec<OperatorOnly>,
    /// Whether another publish could do better.
    pub repair: Option<Repair>,
    /// What the request gave up and had swept is gone from the staging
    /// directory. Else the next publish tries again.
    pub(super) is_cleared: bool,
    /// The request was older than one that was published before. This is of the
    /// rows of that one.
    pub(super) is_refused: bool,
    wrote: Wrote,
    /// The bindings of the commits that have a row in the generation.
    rows: HashSet<[u8; 32]>,
}

/// What a publish came to, for a counter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Wrote {
    /// The generation has the table that was asked for, less what was left out,
    /// or no commit was to have a row.
    #[default]
    Written,
    /// There were commits to have a row, and there is no table.
    NotWritten,
    /// The request was older than one that was published before: the generation
    /// has the rows of that one.
    RefusedOlder,
}

impl Published {
    pub fn wrote(&self) -> Wrote {
        self.wrote
    }

    /// Whether the commit with this binding has a row now.
    pub(super) fn has_row(&self, binding: &[u8; 32]) -> bool {
        self.rows.contains(binding)
    }
}

impl fmt::Debug for Published {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Published").finish_non_exhaustive()
    }
}

/// That another publish of the same commits is wanted. `Debug` does not show
/// which.
#[derive(Clone, PartialEq, Eq)]
pub struct Repair {
    stage_again: Vec<usize>,
}

impl Repair {
    /// The commits of the request, by the order in which they were asked for,
    /// whose file is bad, gone or not of what the store has: a repair has
    /// nothing to link for them until they are prepared and staged again. When
    /// the generation has no table every commit has lost its row, and the files
    /// of those that are not named here are where a repair finds them.
    pub fn stage_again(&self) -> &[usize] {
        &self.stage_again
    }
}

impl fmt::Debug for Repair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Repair").finish_non_exhaustive()
    }
}

/// The stamp of the regular file at `path`; none when there is none.
fn stamp_at(path: &Path) -> Option<Stamp> {
    let about = fs::symlink_metadata(path).ok()?;
    about.is_file().then(|| Stamp::of(&about))
}

/// Whether there is a directory at `path`, and not a link to one.
fn is_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// The staging directory, locked. It is removed when this is dropped, if it is
/// empty by then.
struct Staging {
    path: PathBuf,
    /// The lock is on it.
    held: File,
}

impl Staging {
    /// That of `dir`, made if it is not there. None when another has it for
    /// longer than `wait`.
    fn make(dir: &Path, wait: Duration) -> anyhow::Result<Option<Staging>> {
        let path = dir.join(STAGING_DIR);
        let until = Instant::now() + wait;
        loop {
            match fs::create_dir(&path) {
                Ok(()) => fsync(dir)?,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            }
            if let Some(staging) = Staging::take(&path)? {
                return Ok(Some(staging));
            }
            if Instant::now() >= until {
                return Ok(None);
            }
            pause();
        }
    }

    /// The directory at `path`; none when another has it or it is gone. A link
    /// is not followed.
    fn take(path: &Path) -> anyhow::Result<Option<Staging>> {
        let open = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path);
        let held = match open {
            Ok(dir) => dir,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
        };
        match held.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
        // Whoever had it may have removed it, and another made the next one.
        let id = |m: fs::Metadata| (m.dev(), m.ino());
        let is_there = fs::symlink_metadata(path).map(id).ok() == Some(id(held.metadata()?));
        Ok(is_there.then(|| Staging {
            path: path.to_path_buf(),
            held,
        }))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // It is ours by its name. One with anything in it stays.
        let _ = fs::remove_dir(&self.path);
        // Not left to the closing: a child that is being started has a copy of
        // the descriptor until it runs its own program.
        let _ = self.held.unlock();
    }
}

/// Link one scratch file in the staging directory of `dir` and remove both.
/// What a kill leaves has a name that cleanup knows. False when another has the
/// directory for longer than `wait`, and nothing was tried.
fn probe(dir: &Path, link: Link, wait: Duration) -> anyhow::Result<bool> {
    fs::create_dir_all(dir)?;
    let Some(staging) = Staging::make(dir, wait)? else {
        return Ok(false);
    };
    probe_in(&staging.path, link)?;
    Ok(true)
}

fn probe_in(staging: &Path, link: Link) -> io::Result<()> {
    let (file, scratch) = temp_in(staging, EXTENSION)?;
    let to = temp_name(staging, EXTENSION);
    link(scratch.path(), &to)?;
    let to = Temp::of(to);
    match fs::symlink_metadata(to.path())?.ino() == file.metadata()?.ino() {
        true => Ok(()),
        // Every link would cost as much as the file.
        false => Err(io::Error::other("a hard link is a copy")),
    }
}

// ----------------------------------------------------------------- cleanup

/// The staged files of `dir`, or only what killed writers left of them.
fn staged_in(dir: &Path, temporary: bool) -> anyhow::Result<Vec<PathBuf>> {
    let staging = dir.join(STAGING_DIR);
    match is_dir(&staging) {
        // The table's own name is none of a staged file.
        true => Ok(table::files_in(&staging, temporary)?
            .into_iter()
            .filter(|p| !p.ends_with(TABLE_FILE))
            .collect()),
        false => Ok(Vec::new()),
    }
}

/// The files that are staged in `dir`, by name.
fn leftovers_in(dir: &Path) -> anyhow::Result<HashMap<String, Stamp>> {
    let staged = staged_in(dir, false)?.into_iter();
    let staged = staged.filter_map(|path| Some((name_of(&path), stamp_at(&path)?)));
    Ok(staged.filter(|(name, _)| is_file_name(name)).collect())
}

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// Remove `files` and what killed writers left from the staging directory of
/// `dir`, and the directory if nothing is left. Only what the directory lists
/// by the very name: where letter case does not count, a path also finds a file
/// of another name, and that is not ours. Of a file that comes with a
/// stamp only the very one: another may have been staged under its name since.
/// Those that were removed; none when another has the directory for longer than
/// `wait`, and nothing was.
fn remove_staged(
    dir: &Path,
    files: Vec<(PathBuf, Option<Stamp>)>,
    wait: Duration,
) -> anyhow::Result<Option<Vec<PathBuf>>> {
    let mut removed = Vec::new();
    let path = dir.join(STAGING_DIR);
    let until = Instant::now() + wait;
    let _staging = loop {
        if !is_dir(&path) {
            return Ok(Some(removed));
        }
        match Staging::take(&path)? {
            Some(staging) => break staging,
            None if Instant::now() < until => pause(),
            None => return Ok(None),
        }
    };
    let left = staged_in(dir, true)?.into_iter().map(|path| (path, None));
    let listed: HashSet<PathBuf> = staged_in(dir, false)?.into_iter().collect();
    let files = files.into_iter().filter(|(path, _)| listed.contains(path));
    for (path, stamp) in left.chain(files) {
        let is_it = |stamp: Stamp| stamp_at(&path).is_some_and(|s| s.is_but_for_links(&stamp));
        if !stamp.is_none_or(is_it) {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
        }
        test_fault("scip_staged_removed");
    }
    Ok(Some(removed))
}

/// Remove what killed writers left in the staging directory, and nothing that
/// was staged: that is work which someone may want. What is left has a
/// temporary name, and no one is writing it, as that takes the lock. Garbage
/// that cannot be removed is no reason to stop a writer: the next one tries
/// again. It does not wait: the caller holds the publish lock.
pub(crate) fn clean_staging(dir: &Path) {
    let _ = remove_staged(dir, Vec::new(), Duration::ZERO);
}

/// As [`clean_staging`], and every staged file that a live segment of `rec`
/// names and has whole. No work is lost with it: the caller holds the writer
/// lock, so the segment stays, and a publish finds the file there. The names of
/// those removed.
pub(crate) fn strip_staging(
    dir: &Path,
    rec: Option<&SnapshotRecord>,
) -> anyhow::Result<Vec<String>> {
    let mut staged = staged_in(dir, false)?;
    let names: HashSet<String> = staged.iter().map(|p| name_of(p)).collect();
    let done = match rec {
        Some(rec) if !names.is_empty() => table::good_in_live(dir, rec, &names),
        _ => HashSet::new(),
    };
    staged.retain(|p| done.contains(&name_of(p)));
    let staged = staged.into_iter().map(|path| (path, None)).collect();
    let removed = remove_staged(dir, staged, A_MOMENT)?.unwrap_or_default();
    Ok(removed.iter().map(|p| name_of(p)).collect())
}

// -------------------------------------------------------------- publishing

/// The part of one publish that is precise data's. Nothing in it is an error
/// of the publish.
pub(crate) struct Run<'a> {
    dir: &'a Path,
    /// Who asks; none without a request, and then nothing is done.
    publisher: Option<&'a Publisher>,
    /// How long it may wait for the staging directory.
    wait: Duration,
    /// The rows that a table can have, each with its place in the request.
    rows: Vec<(usize, Row)>,
    /// The rows that have none because it is not known whether links work.
    waiting: Vec<(usize, Row)>,
    /// The names of the files that the request asks for.
    asked: HashSet<String>,
    /// The names of those that it asks for and that are not of what the store
    /// has.
    outdated: HashSet<String>,
    given_up: HashMap<String, Stamp>,
    /// Leftovers are to be removed.
    sweep: bool,
    /// The staged files that were linked into the segment, by name.
    linked: HashMap<String, Stamp>,
    /// Where each file that was found good is, and what it was then.
    good: Vec<(PathBuf, String, Stamp)>,
    /// The names of the files that the new generation's table names.
    named: HashSet<String>,
    /// The bindings of the commits that have a row in that table.
    has_row: HashSet<[u8; 32]>,
    /// Some commit was to have a row, or it is not known whether.
    is_wanted: bool,
    events: Vec<OperatorOnly>,
    /// Another publish could do better.
    repair: bool,
    /// The commits that are to be staged again for that.
    stage_again: Vec<usize>,
    /// The request's number and what it asks for, until it is published; none
    /// when it was refused.
    newest: Option<(u64, Vec<Asked>)>,
    /// The rows were those that are there: no one knows them by a number.
    carries: bool,
}

/// Why a file is not where a table could name it.
struct Miss {
    why: String,
    /// It could not be linked, and is where it was.
    link: bool,
    /// It is to be staged again.
    is_gone: bool,
}

impl<'a> Run<'a> {
    /// The caller holds the writer lock of `dir`, and the publish lock too when
    /// `mode` says so: then nothing here waits.
    pub(crate) fn begin(dir: &'a Path, request: Option<Request<'a>>, mode: PublishMode) -> Run<'a> {
        #[cfg(feature = "test-seams")]
        if let Some(what) = AT_BEGIN.with(std::cell::Cell::take) {
            what();
        }
        let mut run = Run {
            dir,
            publisher: None,
            wait: match mode {
                PublishMode::Acquire => A_MOMENT,
                PublishMode::CallerHeld => Duration::ZERO,
            },
            rows: Vec::new(),
            waiting: Vec::new(),
            asked: HashSet::new(),
            outdated: HashSet::new(),
            given_up: HashMap::new(),
            sweep: false,
            linked: HashMap::new(),
            good: Vec::new(),
            named: HashSet::new(),
            has_row: HashSet::new(),
            is_wanted: false,
            events: Vec::new(),
            repair: false,
            stage_again: Vec::new(),
            newest: None,
            carries: false,
        };
        let Some(mut request) = request else {
            return run;
        };
        // No other publish can come between: the writer lock is held.
        let (newest, asked) = lock(&request.publisher.newest).clone();
        if request.carries {
            // A pass may have the staging directory for as long as it likes.
            run.wait = Duration::ZERO;
            run.carries = true;
            request.asked = asked.unwrap_or_else(|| run.served());
            request.asked = request.without_left_out();
            run.newest = Some((newest, request.asked.clone()));
        } else if request.number < newest {
            let why = "a request older than the one that is published: its rows are kept";
            run.events.push(told(LogKind::LeftOut, why));
            request.asked = asked.unwrap_or_default();
            request.given_up.clear();
            request.sweep = false;
        } else {
            run.newest = Some((request.number, request.without_left_out()));
        }
        run.publisher = Some(request.publisher);
        run.given_up = std::mem::take(&mut request.given_up);
        run.sweep = request.sweep;
        run.is_wanted |= request.asked.iter().any(|a| !request.is_left_out(&a.row));
        for asked in request.asked.iter().filter(|a| !request.is_gone(&a.row)) {
            let names = match asked.is_current {
                true => &mut run.asked,
                false => &mut run.outdated,
            };
            names.extend(asked.row.distinct_files().iter().map(TableFile::file_name));
        }
        if !run.carries {
            lock(&request.publisher.leftovers).retain(|name, _| !run.asked.contains(name));
        }
        if request.asked.is_empty() {
            return run;
        }
        let (links, event) = request.publisher.probed(run.wait);
        run.events.extend(event);
        if links != Links::Off {
            run.ask(&request);
        }
        if links == Links::Unknown {
            run.repair = true;
            run.waiting = std::mem::take(&mut run.rows);
        }
        run
    }

    /// What the table that is replaced has. When that is not to be found out
    /// precise data is off, and a repair is asked for.
    fn served(&mut self) -> Vec<Asked> {
        let rows = match read_record(self.dir) {
            Ok(None) => return Vec::new(),
            Ok(Some(rec)) => Recorded::serving(self.dir, &rec).and_then(|recorded| recorded.rows()),
            Err(e) => Err(not_written(format!("{e:#}"))),
        };
        let as_it_is = |row| Asked {
            row,
            is_current: true,
        };
        match rows {
            Ok(rows) => rows.into_iter().map(as_it_is).collect(),
            Err(why) => {
                let why = why.for_log();
                if why.kind != LogKind::NoTable {
                    let why = format!("the rows are not carried over: {}", why.text());
                    self.events.push(not_written(why));
                    self.repair = true;
                    self.is_wanted = true;
                }
                Vec::new()
            }
        }
    }

    /// Take the rows that a table can have.
    fn ask(&mut self, request: &Request<'_>) {
        let asked = &request.asked;
        let all: Vec<Row> = asked.iter().map(|a| a.row.clone()).collect();
        let (fit, left_out) = table::fit(&all);
        self.events.extend(left_out);
        let mut lines = Vec::new();
        for (n, _) in fit.into_iter().filter(|(n, _)| !request.is_gone(&all[*n])) {
            if asked[n].is_current {
                match request.unadded.contains(&all[n].binding()) {
                    // Its files are staged still: it is only to be asked again.
                    true => {
                        lines.push(all[n].line("left out: the disk floor"));
                        self.repair = true;
                    }
                    false => self.rows.push((n, all[n].clone())),
                }
                continue;
            }
            lines.push(all[n].line("left out: the store has something else by now"));
            self.repair = true;
            self.stage_again.push(n);
        }
        self.events.extend(table::left_out(lines));
    }

    fn name(&mut self, rows: &[Row]) {
        let files = rows.iter().flat_map(Row::distinct_files);
        self.named = files.map(|f| f.file_name()).collect();
        self.has_row = rows.iter().map(Row::binding).collect();
    }

    /// Whether a generation that is `base` alone has the table that was asked
    /// for, and good files: then nothing is to be written.
    pub(crate) fn is_served_by(&mut self, base: &Segment) -> bool {
        let Some(publisher) = self.publisher.filter(|_| !self.rows.is_empty()) else {
            // Any table that is there, on or off, is not what was asked for.
            return match fs::symlink_metadata(base.dir().join(TABLE_FILE)) {
                Ok(about) => !about.is_file(),
                Err(e) => e.kind() == ErrorKind::NotFound,
            };
        };
        let rows: Vec<Row> = self.rows.iter().map(|(_, row)| row.clone()).collect();
        let good = |row: &Row| {
            let mut files = row.distinct_files().into_iter();
            files.all(|f| publisher.check(base, row, &f).is_ok())
        };
        let served = table::is_of(base, &rows) && rows.iter().all(good);
        if served {
            self.name(&rows);
        }
        served
    }

    /// Link the files that `segment` needs and write its table. The segment's
    /// index files are written and nothing names it yet. `replaced` is the
    /// generation before.
    pub(crate) fn put(&mut self, segment: &Segment, replaced: Option<&SnapshotRecord>) {
        let Some(publisher) = self.publisher.filter(|_| !self.rows.is_empty()) else {
            return;
        };
        let sources = self.sources(segment, replaced);
        let (mut kept, mut lines) = (Vec::new(), Vec::new());
        let mut failed = None;
        for (n, row) in std::mem::take(&mut self.rows) {
            let mut files = Vec::new();
            let mut miss = None;
            for file in row.distinct_files() {
                match self.place(publisher, segment, &sources, &row, &file) {
                    Ok(file) => files.push(file),
                    Err(why) => {
                        miss = Some(why);
                        break;
                    }
                }
            }
            let Some(miss) = miss else {
                kept.push(row.with_files(files));
                continue;
            };
            if miss.is_gone {
                self.repair = true;
                self.stage_again.push(n);
            }
            if miss.link {
                failed.get_or_insert(miss.why);
                continue;
            }
            lines.push(row.line(&format!("left out: {}", miss.why)));
            for file in files.iter().filter(|f| f.linked() == Linked::Here) {
                let _ = fs::remove_file(segment.dir().join(file.file_name()));
            }
        }
        self.events.extend(table::left_out(lines));
        if failed.is_none() && !kept.is_empty() {
            match table::write(segment, &kept) {
                Ok(event) => {
                    self.events.extend(event);
                    self.name(&kept);
                    test_fault("scip_table_written");
                }
                Err(e) => failed = Some(e.to_string()),
            }
        }
        if let Some(why) = failed {
            self.repair = true;
            // One that was renamed and could not be synced.
            let path = segment.dir().join(TABLE_FILE);
            if fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                let _ = fs::remove_file(&path);
            }
            self.events.push(not_written(why));
        }
    }

    /// Whether a repair finds `file` among the staged ones.
    fn is_staged(&self, file: &TableFile) -> bool {
        let staging = self.dir.join(STAGING_DIR);
        is_dir(&staging) && stamp_at(&staging.join(file.file_name())).is_some()
    }

    /// The directories that files are linked from.
    fn sources(&self, segment: &Segment, replaced: Option<&SnapshotRecord>) -> Vec<PathBuf> {
        let staging = self.dir.join(STAGING_DIR);
        let mut sources = Vec::new();
        if is_dir(&staging) {
            sources.push(staging);
        }
        let live = replaced.map_or(Vec::new(), |rec| Segment::live(self.dir, rec));
        // The overlay first. What the segment is over is no source: a file
        // that is good there is named there.
        for old in live.iter().rev() {
            if segment.dir_of(Linked::Base) != Some(old.dir()) {
                sources.push(old.dir().to_path_buf());
            }
        }
        sources
    }

    /// Have `file` of `row` where a table of `segment` can name it, verified
    /// there. Only a link that cannot be made of a regular file is of more
    /// than this commit.
    fn place(
        &mut self,
        publisher: &Publisher,
        segment: &Segment,
        sources: &[PathBuf],
        row: &Row,
        file: &TableFile,
    ) -> Result<TableFile, Miss> {
        let name = file.file_name();
        let mut why = "no file".to_string();
        if let Some(dir) = segment.dir_of(Linked::Base) {
            let below = file.at(Linked::Base);
            match publisher.check(segment, row, &below) {
                Ok(stamp) => {
                    self.good.push((dir.join(&name), name, stamp));
                    return Ok(below);
                }
                Err(e) => why = e,
            }
        }
        let here = file.at(Linked::Here);
        let to = segment.dir().join(&name);
        let staging = self.dir.join(STAGING_DIR);
        for source in sources {
            let from = source.join(&name);
            // Of the entry itself: a link to a file is none.
            let before = match fs::symlink_metadata(&from) {
                Ok(about) if about.is_file() => Stamp::of(&about),
                Ok(_) => {
                    why = "no regular file".into();
                    continue;
                }
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                    continue;
                }
                Err(e) => {
                    why = e.to_string();
                    continue;
                }
            };
            let is_known = publisher.is_verified(row, file, &before);
            let before = match is_known {
                true => before,
                false => match table::verify(&Segment::base(source), row, &here) {
                    Ok(stamp) => stamp,
                    Err(e) => {
                        publisher.forget(&name);
                        why = e;
                        continue;
                    }
                },
            };
            match (publisher.link)(&from, &to) {
                Ok(()) => test_fault("scip_linked"),
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    why = "something else has its name".into();
                    break;
                }
                Err(e) => {
                    return Err(Miss {
                        why: format!("linking a prepared file: {e}"),
                        link: true,
                        // Those of a segment go with it.
                        is_gone: !self.is_staged(file),
                    });
                }
            }
            // The link itself has changed the stamp. Anything else is another
            // file than the one that was verified.
            let after = table::stamp_of(segment, &here);
            let same = after.filter(|after| after.is_but_for_links(&before));
            let stamp = match same {
                Some(stamp) => Ok(stamp),
                None => table::verify(segment, row, &here),
            };
            match stamp {
                Ok(stamp) => {
                    match is_known && same.is_some() {
                        true => publisher.renew(&name, stamp),
                        false => publisher.set_verified(row, file, stamp),
                    }
                    if *source == staging {
                        self.linked.insert(name.clone(), stamp);
                    }
                    self.good.push((to, name, stamp));
                    return Ok(here);
                }
                Err(e) => {
                    publisher.forget(&name);
                    why = e;
                }
            }
            // This code's own link, just made.
            let _ = fs::remove_file(&to);
        }
        Err(Miss {
            why: format!("{name}: {why}"),
            link: false,
            is_gone: true,
        })
    }

    /// The generation is published: remove the staged files that are done
    /// with, and no other.
    pub(crate) fn finish(mut self) -> Published {
        self.seek_waiting();
        let mut is_cleared = false;
        if let Some(publisher) = self.publisher {
            match self.remove_done(publisher) {
                Ok(all) => is_cleared = all,
                Err(e) => self.events.push(told(LogKind::Staging, format!("{e:#}"))),
            }
            // Links were made and removed since, here and by the collection of
            // garbage.
            let mut verified = lock(&publisher.verified);
            verified.retain(|name, _| self.asked.contains(name));
            for (path, name, was) in &self.good {
                let now = stamp_at(path).filter(|now| now.is_but_for_links(was));
                if let (Some(now), Some((_, stamp))) = (now, verified.get_mut(name)) {
                    *stamp = now;
                }
            }
        }
        self.stage_again.sort_unstable();
        let is_refused = self.publisher.is_some() && self.newest.is_none();
        if is_refused || self.carries {
            // They are numbers of another request's commits.
            self.stage_again.clear();
        }
        self.is_published();
        let wrote = match (is_refused, self.is_wanted && self.has_row.is_empty()) {
            (true, _) => Wrote::RefusedOlder,
            (false, true) => Wrote::NotWritten,
            (false, false) => Wrote::Written,
        };
        Published {
            events: self.events,
            repair: self.repair.then_some(Repair {
                stage_again: self.stage_again,
            }),
            is_cleared,
            is_refused,
            wrote,
            rows: self.has_row,
        }
    }

    /// The publish has failed. If `CURRENT` names the generation `number` all the
    /// same, or cannot be read, the request is the newest that was published: an
    /// older one could bring back what it withdrew.
    pub(crate) fn failed(mut self, number: u64) {
        let is_before = matches!(read_record(self.dir), Ok(rec)
            if rec.as_ref().map(|rec| rec.generation) != Some(number));
        if !is_before {
            self.is_published();
        }
    }

    fn is_published(&mut self) {
        if let (Some(publisher), Some((number, asked))) = (self.publisher, self.newest.take()) {
            *lock(&publisher.newest) = (number, Some(asked));
        }
    }

    /// Of the rows that wait for links, those whose files a repair will not
    /// find are to be staged again. It looks among the staged files and in the
    /// segments of this generation: the ones before are gone.
    fn seek_waiting(&mut self) {
        if self.waiting.is_empty() {
            return;
        }
        // One that cannot be read has nothing for a repair either.
        let rec = read_record(self.dir).ok().flatten();
        let mut places = rec.map_or(Vec::new(), |rec| Segment::live(self.dir, &rec));
        let staging = self.dir.join(STAGING_DIR);
        if is_dir(&staging) {
            places.push(Segment::base(&staging));
        }
        let is_there = |file: &TableFile| {
            let here = file.at(Linked::Here);
            places.iter().any(|p| table::stamp_of(p, &here).is_some())
        };
        for (n, row) in std::mem::take(&mut self.waiting) {
            if !row.distinct_files().iter().all(is_there) {
                self.stage_again.push(n);
            }
        }
    }

    /// Whether nothing is left to be removed.
    fn remove_done(&mut self, publisher: &Publisher) -> anyhow::Result<bool> {
        let mut pending = lock(&publisher.pending);
        if self.sweep {
            // Not held for longer: whoever stages needs it.
            let mut leftovers = lock(&publisher.leftovers);
            let wanted = |name: &String| {
                [&self.asked, &self.outdated, &self.named]
                    .iter()
                    .any(|names| names.contains(name))
            };
            pending.extend(leftovers.extract_if(|name, _| !wanted(name)));
        }
        pending.extend(self.given_up.drain());
        let linked = self.linked.drain();
        pending.extend(linked.filter(|(name, _)| self.named.contains(name)));
        // What is asked for and could not be published is still wanted.
        pending.retain(|name, _| !self.asked.contains(name) || self.named.contains(name));
        if pending.is_empty() {
            return Ok(true);
        }
        let staging = self.dir.join(STAGING_DIR);
        let done = pending.iter();
        let done = done.map(|(name, stamp)| (staging.join(name), Some(*stamp)));
        if remove_staged(self.dir, done.collect(), self.wait)?.is_some() {
            pending.clear();
        }
        Ok(pending.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As a child process has one until it runs its own program.
    #[test]
    fn a_copy_of_the_descriptor_does_not_keep_the_staging_lock() {
        let dir = tempfile::tempdir().unwrap();
        let make = || Staging::make(dir.path(), Duration::ZERO).unwrap();
        let staging = make().unwrap();
        fs::write(staging.path.join("theirs"), b"").unwrap();
        let _copy = staging.held.try_clone().unwrap();
        assert!(make().is_none());
        drop(staging);
        assert!(make().is_some());
    }

    /// The probe is held in its link, with the staging directory. Whoever
    /// publishes meanwhile sees that nothing is known yet, at once.
    #[test]
    fn a_probe_does_not_hold_the_links() {
        static IN_LINK: Mutex<bool> = Mutex::new(false);
        static GO_ON: Mutex<()> = Mutex::new(());
        fn held(from: &Path, to: &Path) -> io::Result<()> {
            *lock(&IN_LINK) = true;
            drop(lock(&GO_ON));
            fs::hard_link(from, to)
        }
        let dir = tempfile::tempdir().unwrap();
        let staging = Staging::make(dir.path(), Duration::ZERO).unwrap().unwrap();
        let (publisher, event) = Publisher::start_with(dir.path(), held, Duration::ZERO);
        assert!(event.is_some());
        drop(staging);
        std::thread::scope(|scope| {
            let go_on = lock(&GO_ON);
            let probe = scope.spawn(|| publisher.probed(PUBLISH_WAIT).0);
            while !*lock(&IN_LINK) && !probe.is_finished() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let is_free = publisher.links.try_lock().is_ok();
            let other = is_free.then(|| publisher.probed(Duration::ZERO));
            drop(go_on);
            assert!(probe.join().unwrap() == Links::On);
            let (links, event) = other.expect("the links are held");
            assert!(links == Links::Unknown && event.is_some());
        });
        let (links, event) = publisher.probed(Duration::ZERO);
        assert!(links == Links::On && event.is_none());
    }
}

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
//!   precise data. A commit that is not in it has no row in the generation
//!   that is published, whatever the one before had: if nothing else changed
//!   since the base, an overlay is written for that alone. Without a request
//!   there is no commit.
//! - **A file is verified before a row names it**, where the table will look
//!   for it. One that fails costs its own commit the row; the operator is told
//!   and the rest is published.
//! - **A file comes from** the base, where it is named and stays; else, by one
//!   hard link, from the staging directory; else from a segment of the
//!   generation that is replaced, whose staged file is long gone.
//! - **A publish never fails because of any of this**, nor does opening an
//!   index. What went wrong is in [`Published`].
//! - Nothing here enters the statistics of a build.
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
//! A staged file goes once a generation that names it is published, or one
//! whose request does not have its commit; only files that were staged before
//! that publish began. Links go with their segment. All of it is regular files
//! of the exact names above, and the staging directory itself when it is
//! empty.
//!
//! # The lock
//!
//! Staging holds a lock on the staging directory and not the writer lock, so
//! that it never turns a writer away. Whoever removes staged files takes it
//! too; when it is held for more than a moment, they are left to the next
//! writer. No one waits for it under the publish lock, which readers need. The
//! directory is removed under it only, and one who waited sees that it is
//! another by then.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use super::Prepared;
use super::prepared::{EXTENSION, Temp, WriteError, Written, temp_in, temp_name};
use super::table::{
    self, Linked, LogKind, OperatorOnly, Produced, Row, Segment, TABLE_FILE, TableFile, told,
};
use crate::locks::{PUBLISH_LOCK_PAUSE, PUBLISH_WAIT};
use crate::snapshot::{SnapshotRecord, fsync};
use crate::update::test_fault;

/// Where prepared files are staged, in the index directory.
pub const STAGING_DIR: &str = "scip-staging";

/// How long cleanup waits for the staging directory. A process that is being
/// started holds every lock of the one that starts it for a moment.
const A_MOMENT: Duration = Duration::from_secs(1);

/// Makes the second path a hard link to the first.
type Link = fn(&Path, &Path) -> io::Result<()>;

fn hard_link(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)
}

fn not_written(why: impl fmt::Display) -> OperatorOnly {
    told(LogKind::ScipNotWritten, why)
}

// ----------------------------------------------------------------- staging

/// Stages prepared files in one index directory and publishes them.
#[derive(Debug)]
pub struct Publisher {
    dir: PathBuf,
    link: Link,
    is_on: bool,
}

impl Publisher {
    /// Try once whether files can be hard-linked in the index directory `dir`,
    /// which is made if it is not there. When they cannot, precise data is off
    /// until the next start: [`stage`](Self::stage) refuses, whatever is
    /// published has no table, and no repair is asked for. The operator is told
    /// here and not again.
    pub fn start(dir: &Path) -> (Publisher, Option<OperatorOnly>) {
        Publisher::start_with(dir, hard_link)
    }

    /// As [`start`](Self::start), with `link` in the place of the system's
    /// (tests).
    #[cfg(feature = "test-seams")]
    pub fn start_linking_with_for_test(
        dir: &Path,
        link: fn(&Path, &Path) -> io::Result<()>,
    ) -> (Publisher, Option<OperatorOnly>) {
        Publisher::start_with(dir, link)
    }

    fn start_with(dir: &Path, link: Link) -> (Publisher, Option<OperatorOnly>) {
        let probed = probe(dir, link).context("a file cannot be hard-linked");
        let publisher = Publisher {
            dir: dir.to_path_buf(),
            link,
            is_on: probed.is_ok(),
        };
        (
            publisher,
            probed.err().map(|e| not_written(format!("{e:#}"))),
        )
    }

    /// Write `prepared` into the staging directory, synced and under its name.
    /// `produced` is what it was made from, for operators. It waits for others
    /// that stage or clean up.
    pub fn stage(&self, prepared: &Prepared, produced: Produced) -> Result<Staged, StageError> {
        if !self.is_on {
            return Err(StageError::Off);
        }
        let staging = Staging::make(&self.dir).map_err(WriteError::Io)?;
        let written = prepared.write_file(&staging.path)?;
        test_fault("scip_staged");
        Ok(Staged {
            row: Row::of(prepared, &written, produced),
            written,
        })
    }

    /// `commits` are all that are to have precise data in the generation that
    /// is published with this, each once.
    pub fn request<'a>(&'a self, commits: &'a [Staged]) -> Request<'a> {
        Request {
            publisher: self,
            commits,
        }
    }
}

/// Why nothing was staged.
#[derive(Debug, thiserror::Error)]
pub enum StageError {
    /// Precise data is off since [`Publisher::start`].
    #[error("precise data is off until the next start")]
    Off,
    #[error(transparent)]
    Write(#[from] WriteError),
}

/// A commit whose prepared file was staged. It stays good after the staged
/// file is gone, for as long as every generation is published with it. `Debug`
/// shows nothing of it.
#[derive(Clone, PartialEq, Eq)]
pub struct Staged {
    row: Row,
    written: Written,
}

impl Staged {
    /// The file. For the operator's log only.
    pub fn written(&self) -> &Written {
        &self.written
    }
}

impl fmt::Debug for Staged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Staged").finish_non_exhaustive()
    }
}

/// What a build or an update is to publish: see [`Publisher::request`].
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    publisher: &'a Publisher,
    commits: &'a [Staged],
}

/// What became of a [`Request`] in a generation that was published. It is for
/// whoever publishes, and no answer may depend on it.
#[derive(Debug, Default)]
#[must_use = "an operator is to be told"]
pub struct Published {
    /// For the operator's log.
    pub events: Vec<OperatorOnly>,
    /// Whether another publish could do better.
    pub repair: Option<Repair>,
}

/// That another publish of the same commits is wanted. `Debug` does not show
/// which.
#[derive(Clone, PartialEq, Eq)]
pub struct Repair {
    stage_again: Vec<usize>,
}

impl Repair {
    /// The commits of the request, by their place in it, whose file is bad or
    /// gone: a repair has nothing to link for them until they are prepared and
    /// staged again.
    pub fn stage_again(&self) -> &[usize] {
        &self.stage_again
    }
}

impl fmt::Debug for Repair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Repair").finish_non_exhaustive()
    }
}

/// Whether there is a directory at `path`, and not a link to one.
fn is_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// The staging directory, locked. It is removed when this is dropped, if it is
/// empty by then.
struct Staging {
    path: PathBuf,
    /// The lock is on it, and goes with it.
    _held: File,
}

impl Staging {
    /// That of `dir`, made if it is not there. It waits for whoever has it.
    fn make(dir: &Path) -> anyhow::Result<Staging> {
        let path = dir.join(STAGING_DIR);
        let until = Instant::now() + PUBLISH_WAIT;
        while Instant::now() < until {
            match fs::create_dir(&path) {
                Ok(()) => fsync(dir)?,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            }
            if let Some(staging) = Staging::take(&path)? {
                return Ok(staging);
            }
            std::thread::sleep(PUBLISH_LOCK_PAUSE);
        }
        bail!("{} is in use", path.display())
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
            _held: held,
        }))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // It is ours by its name. One with anything in it stays.
        let _ = fs::remove_dir(&self.path);
    }
}

/// Link one scratch file in the staging directory of `dir` and remove both.
/// What a kill leaves has a name that cleanup knows.
fn probe(dir: &Path, link: Link) -> anyhow::Result<()> {
    fs::create_dir_all(dir)?;
    let staging = Staging::make(dir)?;
    Ok(probe_in(&staging.path, link)?)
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

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// Remove `files` and what killed writers left from the staging directory of
/// `dir`, and the directory if nothing is left. Those that were removed. When
/// another stages for longer than `wait`, nothing is.
fn remove_staged(dir: &Path, files: Vec<PathBuf>, wait: Duration) -> anyhow::Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    let path = dir.join(STAGING_DIR);
    let until = Instant::now() + wait;
    let _staging = loop {
        if !is_dir(&path) {
            return Ok(removed);
        }
        match Staging::take(&path)? {
            Some(staging) => break staging,
            None if Instant::now() < until => std::thread::sleep(PUBLISH_LOCK_PAUSE),
            None => return Ok(removed),
        }
    };
    for path in staged_in(dir, true)?.into_iter().chain(files) {
        match fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
        }
        test_fault("scip_staged_removed");
    }
    Ok(removed)
}

/// Remove what killed writers left in the staging directory. What is staged
/// may be for the publish that comes. Garbage that cannot be removed is no
/// reason to stop a writer: the next one tries again. It does not wait: the
/// caller holds the publish lock.
pub(crate) fn clean_staging(dir: &Path) {
    let _ = remove_staged(dir, Vec::new(), Duration::ZERO);
}

/// As [`clean_staging`], and every staged file that a live segment of `rec`
/// has whole and names. The names of those removed.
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
    let removed = remove_staged(dir, staged, A_MOMENT)?;
    Ok(removed.iter().map(|p| name_of(p)).collect())
}

// -------------------------------------------------------------- publishing

/// The part of one publish that is precise data's. Nothing in it is an error
/// of the publish.
pub(crate) struct Run<'a> {
    dir: &'a Path,
    link: Link,
    /// The rows that a table can have, each with its place in the request.
    rows: Vec<(usize, Row)>,
    /// The names of the files of every commit of the request.
    wanted: HashSet<String>,
    /// What was staged when the publish began.
    staged: Vec<PathBuf>,
    /// The names of the files that the new generation's table names.
    named: HashSet<String>,
    out: Published,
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
    /// The caller holds the writer lock of `dir`.
    pub(crate) fn begin(dir: &'a Path, request: Option<Request<'_>>) -> Run<'a> {
        let commits = request.map_or(&[][..], |r| r.commits);
        let files = |row: &Row| row.distinct_files().into_iter().map(|f| f.file_name());
        let mut run = Run {
            dir,
            link: request.map_or(hard_link, |r| r.publisher.link),
            rows: Vec::new(),
            wanted: commits.iter().flat_map(|c| files(&c.row)).collect(),
            // What cannot be listed is not removed.
            staged: staged_in(dir, false).unwrap_or_default(),
            named: HashSet::new(),
            out: Published::default(),
        };
        if request.is_some_and(|r| r.publisher.is_on) {
            let all: Vec<Row> = commits.iter().map(|c| c.row.clone()).collect();
            let (fit, left_out) = table::fit(&all);
            run.rows = fit.into_iter().map(|(n, _)| (n, all[n].clone())).collect();
            run.out.events.extend(left_out);
        }
        run
    }

    fn name(&mut self, rows: &[Row]) {
        let files = rows.iter().flat_map(Row::distinct_files);
        self.named = files.map(|f| f.file_name()).collect();
    }

    /// Whether a generation that is `base` alone has the table that was asked
    /// for, and good files: then nothing is to be written.
    pub(crate) fn is_served_by(&mut self, base: &Segment) -> bool {
        if self.rows.is_empty() {
            // Any table that is there, on or off, is not what was asked for.
            return match fs::symlink_metadata(base.dir().join(TABLE_FILE)) {
                Ok(about) => !about.is_file(),
                Err(e) => e.kind() == ErrorKind::NotFound,
            };
        }
        let rows: Vec<Row> = self.rows.iter().map(|(_, row)| row.clone()).collect();
        let good = |row: &Row| {
            let mut files = row.distinct_files().into_iter();
            files.all(|f| table::verify(base, row, &f).is_ok())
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
        if self.rows.is_empty() {
            return;
        }
        let sources = self.sources(segment, replaced);
        let (mut kept, mut lines, mut gone) = (Vec::new(), Vec::new(), Vec::new());
        let mut failed = None;
        for (n, row) in &self.rows {
            let mut files = Vec::new();
            let mut miss = None;
            for file in row.distinct_files() {
                match self.place(segment, &sources, row, &file) {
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
                gone.push(*n);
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
        self.out.events.extend(table::left_out(lines));
        if failed.is_none() && !kept.is_empty() {
            match table::write(segment, &kept) {
                Ok(event) => {
                    self.out.events.extend(event);
                    self.name(&kept);
                    test_fault("scip_table_written");
                }
                Err(e) => failed = Some(e.to_string()),
            }
        }
        if failed.is_some() || !gone.is_empty() {
            self.out.repair = Some(Repair { stage_again: gone });
        }
        if let Some(why) = failed {
            // One that was renamed and could not be synced.
            let path = segment.dir().join(TABLE_FILE);
            if fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                let _ = fs::remove_file(&path);
            }
            self.out.events.push(not_written(why));
        }
    }

    /// Whether a repair finds `file` among the staged ones.
    fn is_staged(&self, file: &TableFile) -> bool {
        let staging = self.dir.join(STAGING_DIR);
        let about = fs::symlink_metadata(staging.join(file.file_name()));
        is_dir(&staging) && about.is_ok_and(|m| m.is_file())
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
    /// there.
    fn place(
        &self,
        segment: &Segment,
        sources: &[PathBuf],
        row: &Row,
        file: &TableFile,
    ) -> Result<TableFile, Miss> {
        let mut why = "no file".to_string();
        if segment.dir_of(Linked::Base).is_some() {
            let below = file.at(Linked::Base);
            match table::verify(segment, row, &below) {
                Ok(()) => return Ok(below),
                Err(e) => why = e,
            }
        }
        let here = file.at(Linked::Here);
        let to = segment.dir().join(file.file_name());
        for source in sources {
            match (self.link)(&source.join(file.file_name()), &to) {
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
            match table::verify(segment, row, &here) {
                Ok(()) => return Ok(here),
                Err(e) => why = e,
            }
            // This code's own link, just made.
            let _ = fs::remove_file(&to);
        }
        Err(Miss {
            why: format!("{}: {why}", file.file_name()),
            link: false,
            is_gone: true,
        })
    }

    /// The generation is published: remove the staged files that are done
    /// with.
    pub(crate) fn finish(mut self) -> Published {
        let mut done = self.staged;
        done.retain(|path| {
            let name = name_of(path);
            !self.wanted.contains(&name) || self.named.contains(&name)
        });
        if let Err(e) = remove_staged(self.dir, done, A_MOMENT) {
            let event = told(LogKind::Staging, format!("{e:#}"));
            self.out.events.push(event);
        }
        self.out
    }
}

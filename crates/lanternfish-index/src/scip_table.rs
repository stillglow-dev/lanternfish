//! The table: which prepared files serve which commits, for one segment.
//!
//! [`write`] puts it into a segment's directory as `scip.lfscip`,
//! [`Table::serving`] opens and checks that of the segment that serves,
//! [`Table::commit`] checks and gives the files of one commit, and
//! [`lookup`] answers from them as [`super::lookup`] does from memory, by the
//! same deciding function.
//! [`publish`](super::publish) writes it when a segment is published.
//!
//! ```text
//! 0    magic            [u8; 8] = b"LNFSSCP1"
//! 8    format           u32     = 2
//! 12   rows             u32
//! 16   scheme           [u8; 32]
//! 48   segment          [u8; 32]
//! 80   files            u32     of all rows together
//! 84   prepared format  u32     that of the prepared files
//! 88   operator_at      u64     = 96 + 40 * rows + 48 * files
//! 96   rows             rows x { binding [u8; 32], first u32, count u32 }
//!      files            files x { name [u8; 32], bytes u64, in_base u8, zero [u8; 7] }
//! operator_at           the operator section, up to the checksum
//! file length - 32      checksum [u8; 32]  of every byte before it
//! ```
//!
//! All integers are little-endian.
//!
//! # The lookup section
//!
//! The bytes before `operator_at`, header included. A row is one served
//! commit that has prepared files; a commit without a row has none. `binding`
//! is the one in the header of the row's prepared files: one hash of the
//! repository, the commit and the listing, none of them as text. A row's files
//! are `count` from its `first`, which is where the row before ends. Rows are
//! strictly increasing by binding, and a row's files by name. `in_base` says
//! that the file is linked in the directory of the base segment, not in this
//! one's.
//!
//! # The operator section
//!
//! What each row was made from ([`Produced`]), in the rows' order: the hash of
//! the store's manifest, and each index's hash and a hash of its root. **It is
//! for operators only, and the lookup path never reads it:** opening a table
//! takes these bytes through the checksum and does not decode or keep them,
//! and nothing in the lookup section depends on them, not even its length.
//! Only [`produced`] decodes them, and [`Recorded`], by which a publish
//! compares them with what the store has. One row:
//!
//! ```text
//! manifest [u8; 32], indexes u32,
//! indexes x { sha256 [u8; 32], root [u8; 32] }
//! ```
//!
//! # Size
//!
//! Every limit is of one row, so no repository can take the room of another.
//! Nor does what is wrong with one row cost another its place: [`write`] says
//! which rows it leaves out. A row has at most [`MAX_ROW_FILES`] files and [`MAX_ROW_OPERATOR_BYTES`] of
//! operator data. One over either is left out of the table: its commit has no
//! precise data, [`write`] says so for the operator's log, and every other row
//! is written. A table of `R` rows is at most
//!
//! ```text
//! 96 + R * (40 + 48 * MAX_ROW_FILES + MAX_ROW_OPERATOR_BYTES) + 32
//!   = 128 + 7244 * R bytes
//! ```
//!
//! so 1.8 GB for 250,000 commits with 64 files and 64 indexes each, and 188
//! bytes for each more with one of both. [`MAX_ROWS`] is only where the
//! format's u32 counts end.
//!
//! # What holds
//!
//! - The bytes are a function of the segment and the set of rows: no order of
//!   arrival, no time and no name of a machine is in them.
//! - `segment` binds the table to the segment as `nav.lfnav` is bound, over the
//!   same bytes of the index files, in a domain of its own. It does not depend
//!   on `nav.lfnav`.
//! - **All or nothing.** When anything about the table or about a file it
//!   names is found not to be as it says, no row is served, whichever row the
//!   file is of. A table that is partly good must not serve, so that a
//!   withdrawn index never comes back.
//! - **A file is verified when it is first used, not when the table is
//!   opened.** Opening checks the whole table, and of each file only that a
//!   regular file of the right size is there. That keeps the rule above: no
//!   byte of a file is served before that file was verified, and a bad file
//!   that is found later turns every row off from then on, also for whoever
//!   holds a [`Commit`] already. Until then the other rows serve, each from
//!   files that were found good.
//! - **Off is for good, unless the failure is passing.** An error that says
//!   nothing about the file ([`PASSING`]) costs that one lookup its label and
//!   leaves the table on.
//! - **One table.** Nothing here looks at another segment's table. A commit
//!   without a row in this one has no precise data, whatever older tables say.
//! - What is for operators is [`OperatorOnly`]. It is returned beside an
//!   answer and never in one.
//!
//! # A record over the cap in one file
//!
//! A path whose record was over
//! [`MAX_RECORD_BYTES`](super::prepared::MAX_RECORD_BYTES) in one file of a
//! commit has no label from any file of that commit: what was lost may have
//! disagreed with the rest. The deciding function is the one that memory
//! answers through too, but memory has no such cap, so nothing is lost there
//! and it can give a label where the files give none, never another one: see
//! the test `a_record_over_the_cap_in_one_file_silences_the_path_in_all`,
//! which compares memory, one prepared file and a table. So one index of a
//! commit can silence another's labels for that path, within the same commit
//! only.
//!
//! # Memory
//!
//! **No row is kept in memory.** Opening checks the table through two buffers
//! of 64 KiB, and an open table looks a row up by reads at their place in the
//! file. A limit on rows in memory would have been one that all repositories
//! share, and one of them could then turn precise data off for the others. So
//! opening takes at most [`MAX_OPEN_HEAP`], 192 KiB, whatever the header says
//! and however long the file is, besides the segment's own `overlay.json`,
//! which is read for the binding. Counts that the file's real length has no
//! room for are refused before anything is read by them, and the first row
//! that is not one ends the reading.
//!
//! The price is that a row is read again after the checksum was. The file is
//! the one that was opened, whatever is renamed over it. A table that has
//! another length or time of its last write than when it was opened, a row
//! that is out of order where the search meets it, and one that no table can
//! have turn the table off. What is left is a write in place that keeps both,
//! or bytes that go bad on the disk by themselves, and then do not show in
//! any of that: a commit can lose its precise data so, or have that of files
//! which are bound to the same commit, as every file is verified by itself.
//! The writer never writes in place: it renames a whole file.
//!
//! # Cost
//!
//! Opening a table reads its lookup section twice and the rest once, reads the
//! names again and makes one `lstat` for each file it names. An open table
//! holds one file descriptor. A lookup of a row makes a read for each step of
//! a binary search, one for the row's files and one `fstat`. The first use of a
//! commit reads the header and directory of its files; what was found is kept
//! in memory, about 300 bytes a file. Each later use opens the file and makes
//! one `fstat`: a file that is the one which was verified, by its device,
//! inode, size and times, is not read again, and any other is verified anew. No
//! file stays open between uses, or the commits in use would take the process's
//! file descriptors. Two first uses at once may each verify.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use lanternfish_core::BlobKey;
use lanternfish_nav::scip_store::MAX_COMMIT_INDEXES;

use super::prepared::{
    self, BUFFER, Checked, MAX_FILE_BYTES, OpenError, PlaceList, PreparedFile, ReadError,
    RecordError, Side, Sized, Stamp, Stream, Written, file_name, hash_at, hash_fields, temp_in,
    u32_at, u64_at,
};
use super::{Label, Prepared, Said, Source, View, decide};
use crate::nav::index_header_bytes;
use crate::snapshot::{OVERLAY_FILE, SnapshotRecord, fsync};
use crate::update::{test_fault, test_io_fault};

/// The table of a segment directory.
pub const TABLE_FILE: &str = "scip.lfscip";
/// Most prepared files of one row.
pub const MAX_ROW_FILES: usize = 64;
/// Most bytes of the operator section that are of one row: what a commit at
/// the store's limit of indexes takes.
pub const MAX_ROW_OPERATOR_BYTES: usize = ROW_FIXED + MAX_COMMIT_INDEXES * INDEX_LEN;
/// Where the format ends, and no limit that is shared out: the files of so
/// many full rows are still counted by a u32.
pub const MAX_ROWS: usize = u32::MAX as usize / MAX_ROW_FILES;
const MAX_FILES: usize = MAX_ROWS * MAX_ROW_FILES;
/// The bytes of a table of [`MAX_ROWS`] full rows.
const MAX_TABLE_BYTES: u64 = (HEADER_LEN + SUM_LEN) as u64
    + MAX_ROWS as u64 * (ROW_LEN + MAX_ROW_FILES * FILE_LEN + MAX_ROW_OPERATOR_BYTES) as u64;

/// Most heap that opening a table takes, but for the segment's
/// `overlay.json`: two buffers, and as much as one for the paths and the
/// index's header.
pub const MAX_OPEN_HEAP: usize = 3 * BUFFER;

const MAGIC: [u8; 8] = *b"LNFSSCP1";
const FORMAT: u32 = 2;
const HEADER_LEN: usize = 96;
const ROW_LEN: usize = 40;
const FILE_LEN: usize = 48;
const SUM_LEN: usize = 32;
/// A row of the operator section besides its indexes, and one index.
const ROW_FIXED: usize = 36;
const INDEX_LEN: usize = 64;

// ----------------------------------------------------------- operator values

/// Something for the operator's log and never for an answer. It has no
/// `Display`, no `Serialize` and no conversion, and `Debug` does not show it.
/// The one way out is [`for_log`](Self::for_log), which gives a [`LogRecord`].
///
/// An answer has no place for one:
///
/// ```compile_fail,E0308
/// use lanternfish_index::scip::{Label, table::OperatorOnly};
/// fn told(event: OperatorOnly) -> Label {
///     Label::Places(vec![event])
/// }
/// ```
///
/// ```compile_fail,E0277
/// use lanternfish_index::scip::table::OperatorOnly;
/// fn told(event: OperatorOnly) -> String {
///     serde_json::to_string(&event).unwrap()
/// }
/// ```
///
/// ```compile_fail,E0277
/// use lanternfish_index::scip::table::OperatorOnly;
/// fn told(event: OperatorOnly) -> String {
///     format!("{event}")
/// }
/// ```
#[derive(Clone, PartialEq, Eq)]
#[must_use = "an operator is to be told"]
pub struct OperatorOnly(LogRecord, Unread);

/// Whether it is told because something could not be read, which says nothing
/// of what is there.
type Unread = bool;

impl OperatorOnly {
    /// Whether the table that this is about may be a good one: it could not be
    /// read, or was not the same from one read to the next. Else there is none,
    /// or it was read and is none that this build can use.
    pub(super) fn is_unread(&self) -> bool {
        self.1
    }

    /// The record to write to the operator's log.
    pub fn for_log(self) -> LogRecord {
        self.0
    }
}

impl fmt::Debug for OperatorOnly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OperatorOnly(..)")
    }
}

/// One record of the operator's log. It too has no `Display` and no
/// `Serialize`, and `Debug` shows its kind alone: the log's writer asks for
/// the rest. It comes from [`OperatorOnly::for_log`] and from nowhere else:
///
/// ```compile_fail,E0451
/// use lanternfish_index::scip::table::{LogKind, LogRecord};
/// let made = LogRecord { kind: LogKind::File, file: None, text: String::new(), lines: vec![] };
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct LogRecord {
    pub kind: LogKind,
    file: Option<String>,
    text: String,
    lines: Vec<LogLine>,
}

/// What a [`LogRecord`] says of one commit, in parts. Like the record it has no `Display` and no `Serialize`, and `Debug` shows
/// nothing.
#[derive(Clone, PartialEq, Eq)]
pub struct LogLine {
    pub repo: String,
    pub commit: String,
    /// The index files that the reason is about, by name; none when it is about
    /// all or no one of them.
    pub indexes: Vec<String>,
    pub why: String,
}

impl LogLine {
    pub(super) fn new(repo: &str, commit: &str, why: impl fmt::Display) -> LogLine {
        LogLine {
            repo: repo.to_string(),
            commit: commit.to_string(),
            indexes: Vec::new(),
            why: why.to_string(),
        }
    }

    /// Quoted: a name is no line of the log.
    fn text(&self) -> String {
        format!("{:?} at {:?}: {}", self.repo, self.commit, self.why)
    }
}

impl fmt::Debug for LogLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogLine").finish_non_exhaustive()
    }
}

impl LogRecord {
    /// The prepared file that it is about, by name.
    pub fn file(&self) -> Option<&str> {
        self.file.as_deref()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// What it says of each commit; empty when it is not about commits.
    pub fn lines(&self) -> &[LogLine] {
        &self.lines
    }
}

impl fmt::Debug for LogRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogRecord")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// What a [`LogRecord`] says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogKind {
    /// Off: the segment has no table. Nothing is wrong.
    NoTable,
    /// Off: the files that the segment's binding is made from could not be
    /// read.
    Segment,
    /// Off: the table could not be read, or is not one that this build wrote
    /// for this segment.
    Table,
    /// Off: a prepared file is not what the table says, or cannot be read.
    File,
    /// A record of the file could not be used: the range has no label. The
    /// table is still on.
    Record,
    /// The file could not be read just now ([`PASSING`]): the range has no
    /// label. The table is still on.
    Passing,
    /// What was given to be written and is not in the table: rows that no table
    /// can have, a file's second mention in its row, rows with a file that the
    /// publisher found bad or did not find, and all of a request that is older
    /// than the one that is published.
    LeftOut,
    /// What the rows were made from.
    Produced,
    /// Off, and to be told once: prepared files or a table could not be put
    /// in place ([`publish`](super::publish)).
    ScipNotWritten,
    /// Staged files that are done with could not be removed. The next publish
    /// tries again.
    Staging,
    /// A prepared file was staged, or why it was not.
    Staged,
    /// Commits that the [`preparer`](super::preparer) did not prepare, or not
    /// with all of their indexes, and why: a line for each.
    NotPrepared,
    /// The index store could not be looked at, or has nothing at all: what is
    /// served stays.
    StoreUnavailable,
    /// The [`preparer`](super::preparer) could not read what is served, and made
    /// no request: what is served stays.
    TableUnreadable,
}

impl LogKind {
    /// A fixed snake_case name, for the log.
    pub fn as_str(self) -> &'static str {
        match self {
            LogKind::NoTable => "scip_no_table",
            LogKind::Segment => "scip_segment",
            LogKind::Table => "scip_table",
            LogKind::File => "scip_file",
            LogKind::Record => "scip_record",
            LogKind::Passing => "scip_passing",
            LogKind::LeftOut => "scip_left_out",
            LogKind::Produced => "scip_produced",
            LogKind::ScipNotWritten => "scip_not_written",
            LogKind::Staging => "scip_staging",
            LogKind::Staged => "scip_staged",
            LogKind::NotPrepared => "scip_not_prepared",
            LogKind::StoreUnavailable => "scip_store_unavailable",
            LogKind::TableUnreadable => "scip_table_unreadable",
        }
    }
}

pub(super) fn told(kind: LogKind, text: impl fmt::Display) -> OperatorOnly {
    let record = LogRecord {
        kind,
        file: None,
        text: text.to_string(),
        lines: Vec::new(),
    };
    OperatorOnly(record, false)
}

/// Of commits, a line for each.
pub(super) fn told_lines(kind: LogKind, lines: Vec<LogLine>) -> OperatorOnly {
    let text: Vec<_> = lines.iter().map(LogLine::text).collect();
    let mut told = told(kind, text.join("\n"));
    told.0.lines = lines;
    told
}

pub(super) fn told_of(kind: LogKind, name: &[u8; 32], text: impl fmt::Display) -> OperatorOnly {
    let mut told = told(kind, text);
    told.0.file = Some(file_name(name));
    told
}

/// As [`told_of`], of the prepared file of `row`.
pub(super) fn told_of_row(
    kind: LogKind,
    name: &[u8; 32],
    row: &Row,
    text: impl fmt::Display,
) -> OperatorOnly {
    let mut told = told_of(kind, name, text);
    told.0.lines = vec![row.line(&told.0.text)];
    told
}

/// The I/O errors that say nothing about the file and pass by themselves, so
/// they do not turn a table off:
///
/// - `EMFILE`, `ENFILE`: the process or the system has too many open files;
/// - `ENOMEM`: the system had no memory for the call;
/// - `EINTR`: a signal came in between;
/// - `EAGAIN`: the file would have had to be waited for (it is opened without
///   waiting, and another process may hold a lease on it).
///
/// Every other one turns it off, also where that is not sure: `EIO` and
/// `ESTALE` may be of a disk or a server that comes back, but the bytes may as
/// well be gone; and `EACCES` is no reason to go on with the other rows.
pub const PASSING: [i32; 5] = [
    libc::EMFILE,
    libc::ENFILE,
    libc::ENOMEM,
    libc::EINTR,
    libc::EAGAIN,
];

fn is_passing(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|n| PASSING.contains(&n))
}

// ----------------------------------------------------------------- segment

/// The segment that a table belongs to, by its directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    dir: PathBuf,
    /// The base's directory and whether the segment has index files; none
    /// for a base.
    over: Option<(PathBuf, bool)>,
}

impl Segment {
    /// The base segment in `dir`.
    pub fn base(dir: &Path) -> Segment {
        Segment {
            dir: dir.to_path_buf(),
            over: None,
        }
    }

    /// The overlay in `dir` over the base in `base`. `has_index`: the overlay
    /// has index files (overlay docs).
    pub fn overlay(dir: &Path, base: &Path, has_index: bool) -> Segment {
        Segment {
            dir: dir.to_path_buf(),
            over: Some((base.to_path_buf(), has_index)),
        }
    }

    /// What binds a table to this segment: the inputs of the binding of
    /// `nav.lfnav`, under a key of its own.
    fn binding(&self) -> anyhow::Result<[u8; 32]> {
        const KEY: &str = "lanternfish scip table segment v1";
        let of_base = |dir: &Path| -> anyhow::Result<[u8; 32]> {
            Ok(hash_fields(KEY, &[b"base", &index_header_bytes(dir)?]))
        };
        let Some((base, has_index)) = &self.over else {
            return of_base(&self.dir);
        };
        let base = of_base(base)?;
        let json = fs::read(self.dir.join(OVERLAY_FILE))?;
        let (tag, header) = match has_index {
            true => (&b"overlay.index"[..], index_header_bytes(&self.dir)?),
            false => (&b"overlay.no_index"[..], Vec::new()),
        };
        Ok(hash_fields(
            KEY,
            &[b"overlay.base", &base, tag, &header, b"overlay.json", &json],
        ))
    }

    /// The segment whose table serves the generation that `rec` records in the
    /// index directory `dir`: the overlay if there is one, else the base. No
    /// other is asked, whatever this one's table says or if it has none.
    pub fn serving(dir: &Path, rec: &SnapshotRecord) -> Segment {
        let mut live = Segment::live(dir, rec);
        live.pop().expect("a generation has a base")
    }

    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The segments that `rec`, the record of the index directory `dir`,
    /// names: the base, then the overlay.
    pub(super) fn live(dir: &Path, rec: &SnapshotRecord) -> Vec<Segment> {
        let base = dir.join(&rec.base.dir);
        let overlay = rec.overlay.as_ref();
        let overlay = overlay.map(|o| Segment::overlay(&dir.join(&o.dir), &base, o.docs > 0));
        [Segment::base(&base)].into_iter().chain(overlay).collect()
    }

    /// The directory that a file is linked in; none for the base of a base.
    pub(super) fn dir_of(&self, linked: Linked) -> Option<&Path> {
        match linked {
            Linked::Here => Some(&self.dir),
            Linked::Base => self.over.as_ref().map(|(base, _)| &**base),
        }
    }
}

/// The regular files in `dir` that belong to this module and to [`prepared`]
/// by their exact names: the table, prepared files and what a killed writer of
/// either left. A directory, a link or another name is not ours, whatever it
/// looks like. The table is first, so that whoever removes them in this order
/// never leaves one that names files which are gone. Only `temporary`: only
/// what a writer left.
///
/// Remove them with `fs::remove_file`, which follows no link and takes no
/// directory.
pub(crate) fn files_in(dir: &Path, temporary: bool) -> anyhow::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // No segment there.
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(anyhow::Error::new(e).context(format!("listing {}", dir.display()))),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let ours = is_temp(name) || !temporary && is_segment_file(name);
        // The type of the entry itself: a link is none.
        if ours && entry.file_type()?.is_file() {
            found.push((name != TABLE_FILE, dir.join(name)));
        }
    }
    found.sort_unstable();
    Ok(found.into_iter().map(|(_, path)| path).collect())
}

fn is_temp(name: &str) -> bool {
    [TABLE_FILE, prepared::EXTENSION]
        .iter()
        .any(|target| prepared::is_temp(name, target))
}

/// Whether `name` is that of a table, of a prepared file, or of one that is
/// being written.
pub fn is_segment_file(name: &str) -> bool {
    name == TABLE_FILE || prepared::is_file_name(name) || is_temp(name)
}

/// [`files_in`] the index directory `dir`, once the base has left it for a
/// segment of its own: without the prepared files that a table of a segment
/// that `rec` names has too. When such a table is there and cannot be read,
/// without any prepared file: which ones it names is not known.
pub(crate) fn unnamed_files_in(dir: &Path, rec: &SnapshotRecord) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = files_in(dir, false)?;
    let name = |path: &Path| path.file_name().and_then(|n| n.to_str()).map(str::to_owned);
    let is_prepared = |path: &Path| name(path).is_some_and(|n| prepared::is_file_name(&n));
    if !files.iter().any(|p| is_prepared(p)) {
        return Ok(files);
    }
    // Of the names in the tables only those that are here are kept.
    let mut unnamed: HashSet<String> = files.iter().filter_map(|p| name(p)).collect();
    for segment in Segment::live(dir, rec) {
        let read = read(&segment).and_then(|lookup| {
            lookup.each_file(|f| {
                unnamed.remove(&file_name(&f.name));
                Ok(())
            })
        });
        match read {
            Ok(()) => {}
            Err(why) if why.0.kind == LogKind::NoTable => {}
            Err(_) => {
                files.retain(|p| !is_prepared(p));
                return Ok(files);
            }
        }
    }
    files.retain(|p| !is_prepared(p) || name(p).is_some_and(|n| unnamed.contains(&n)));
    Ok(files)
}

/// Those of `names` that a table of a segment of `rec` names and that are
/// there, whole.
pub(super) fn good_in_live(
    dir: &Path,
    rec: &SnapshotRecord,
    names: &HashSet<String>,
) -> HashSet<String> {
    let mut good = HashSet::new();
    for segment in Segment::live(dir, rec) {
        let Ok(lookup) = read(&segment) else { continue };
        // What was found before a table fails was found all the same.
        let _ = lookup.each_file(|file| {
            let name = file_name(&file.name);
            if names.contains(&name) && open_whole(&segment, file).is_ok() {
                good.insert(name);
            }
            Ok(())
        });
    }
    good
}

/// Remove the table and every prepared file from `dir`.
pub(crate) fn remove_files(dir: &Path) -> anyhow::Result<()> {
    for path in files_in(dir, false)? {
        fs::remove_file(&path)
            .map_err(|e| anyhow::Error::new(e).context(format!("removing {}", path.display())))?;
    }
    Ok(())
}

// -------------------------------------------------------------------- rows

/// Which directory a prepared file is linked in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Linked {
    /// The table's own segment.
    Here,
    /// The base that the table's segment is over.
    Base,
}

/// A prepared file as a table names it. `Debug` shows neither name nor size.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TableFile {
    name: [u8; 32],
    bytes: u64,
    linked: Linked,
}

impl TableFile {
    /// The file that was `written`.
    pub fn new(written: &Written, linked: Linked) -> TableFile {
        TableFile {
            name: written.name,
            bytes: written.bytes,
            linked,
        }
    }

    /// The name of the file.
    pub(super) fn file_name(&self) -> String {
        file_name(&self.name)
    }

    pub(super) fn linked(&self) -> Linked {
        self.linked
    }

    /// The same file in another place.
    pub(super) fn at(self, linked: Linked) -> TableFile {
        TableFile { linked, ..self }
    }
}

impl fmt::Debug for TableFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableFile").finish_non_exhaustive()
    }
}

/// What a row was made from: for operators only, so `Debug` shows a count.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Produced {
    manifest: [u8; 32],
    /// The SHA-256 and the [`root_hash`] of each index, sorted.
    indexes: Vec<([u8; 32], [u8; 32])>,
}

impl Produced {
    /// `manifest` is a hash of the store's manifest of the commit, and
    /// `indexes` the SHA-256 and the root of each index, in any order.
    pub fn new<'a>(
        manifest: [u8; 32],
        indexes: impl IntoIterator<Item = ([u8; 32], &'a str)>,
    ) -> Produced {
        let hashed = indexes
            .into_iter()
            .map(|(sha, root)| (sha, root_hash(root)));
        let mut indexes: Vec<_> = hashed.collect();
        indexes.sort_unstable();
        Produced { manifest, indexes }
    }

    /// The hash of the store's manifest.
    pub(super) fn manifest(&self) -> &[u8; 32] {
        &self.manifest
    }

    /// Its bytes in the operator section.
    fn len(&self) -> usize {
        ROW_FIXED + self.indexes.len() * INDEX_LEN
    }

    /// How many indexes the operator section has for the row that starts with
    /// `fixed`.
    fn indexes_in(fixed: &[u8]) -> Result<usize, OperatorOnly> {
        let indexes = u32_at(fixed, 32) as usize;
        match indexes <= MAX_COMMIT_INDEXES {
            true => Ok(indexes),
            false => Err(bad_operator_section()),
        }
    }
}

fn bad_operator_section() -> OperatorOnly {
    table_is("operator section")
}

impl fmt::Debug for Produced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Produced")
            .field("indexes", &self.indexes.len())
            .finish_non_exhaustive()
    }
}

/// What a table keeps of an index's root: as long for every root.
pub fn root_hash(root: &str) -> [u8; 32] {
    hash_fields("lanternfish scip table root v1", &[root.as_bytes()])
}

/// One served commit that has prepared files. `Debug` shows a count.
#[derive(Clone, PartialEq, Eq)]
pub struct Row {
    binding: [u8; 32],
    /// The repository and the commit, for the operator's log only.
    of: (String, String),
    files: Vec<TableFile>,
    produced: Produced,
}

impl Row {
    /// `files`, in any order, are the prepared files of `view`.
    pub fn new(view: View<'_>, files: Vec<TableFile>, produced: Produced) -> Row {
        Row {
            binding: binding_of(view),
            of: (view.repo.to_string(), view.commit.to_string()),
            files,
            produced,
        }
    }

    /// The row of what was prepared, whose one file was `written`. Where that
    /// is linked is said when the row is published.
    pub(super) fn of(prepared: &Prepared, written: &Written, produced: Produced) -> Row {
        Row {
            binding: prepared::binding(&prepared.repo, &prepared.commit, &prepared.listing),
            of: (prepared.repo.clone(), prepared.commit.clone()),
            files: vec![TableFile::new(written, Linked::Here)],
            produced,
        }
    }

    /// The same row with these files.
    pub(super) fn with_files(&self, files: Vec<TableFile>) -> Row {
        Row {
            files,
            ..self.clone()
        }
    }

    /// Whether it was made from what `now` is of, in full.
    pub(super) fn is_made_from(&self, now: &Produced) -> bool {
        self.produced == *now
    }

    pub(super) fn binding(&self) -> [u8; 32] {
        self.binding
    }

    /// Whether a table would say the same of both, wherever the files are.
    pub(super) fn is_as(&self, other: &Row) -> bool {
        self.binding == other.binding
            && self.produced == other.produced
            && self.distinct_files() == other.distinct_files()
    }

    /// A line of the operator's log about it.
    pub(super) fn line(&self, what: &str) -> LogLine {
        LogLine::new(&self.of.0, &self.of.1, what)
    }

    /// Its files in the order of a table, each once.
    pub(super) fn distinct_files(&self) -> Vec<TableFile> {
        let mut files = self.files.clone();
        files.sort_unstable();
        files.dedup();
        files
    }

    /// Why a table cannot have it with `files`, its
    /// [`distinct_files`](Self::distinct_files).
    fn unfit(&self, files: &[TableFile]) -> Option<String> {
        if files.is_empty() {
            return Some("no prepared files".into());
        }
        if files.windows(2).any(|w| w[0].name == w[1].name) {
            return Some("a prepared file with two sizes or places".into());
        }
        let (files, bytes) = (files.len(), self.produced.len());
        if files > MAX_ROW_FILES {
            return Some(format!("{files} prepared files, over {MAX_ROW_FILES}"));
        }
        let over = bytes > MAX_ROW_OPERATOR_BYTES;
        over.then(|| format!("{bytes} bytes of operator data, over {MAX_ROW_OPERATOR_BYTES}"))
    }
}

impl fmt::Debug for Row {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Row")
            .field("files", &self.files.len())
            .finish_non_exhaustive()
    }
}

/// The binding that a prepared file of `view` carries.
fn binding_of(view: View<'_>) -> [u8; 32] {
    prepared::binding(view.repo, view.commit, &view.listing.identity)
}

/// The rules that a table was written under: this format, and the prepared
/// file's own scheme, which covers its format and the rules of binding.
fn scheme() -> [u8; 32] {
    hash_fields(
        "lanternfish scip table scheme v1",
        &[&FORMAT.to_le_bytes(), &prepared::scheme()],
    )
}

fn checksum() -> blake3::Hasher {
    blake3::Hasher::new_derive_key("lanternfish scip table file v1")
}

// ----------------------------------------------------------------- writing

/// Why a table was not written. Under the final name there is nothing new
/// then, unless all that failed is the last step, the sync of the directory.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// The rows are none that a table can have.
    #[error("a table's rows: {0}")]
    Rows(&'static str),
    #[error("writing a table: {0:#}")]
    Io(#[from] anyhow::Error),
}

/// Write the table of `segment`, whose index files are there, with these
/// rows, in any order: a temporary file, synced and renamed. The files that the
/// rows name are not looked at: that is for whoever reads the table.
///
/// What is wrong with one row is not the others' loss. Left out are a row
/// without files, one that names a file with two sizes or places, one over a
/// limit of one row ([`MAX_ROW_FILES`], [`MAX_ROW_OPERATOR_BYTES`]), and every
/// row of a commit that is there more than once, as nothing says which is
/// right. A file that a row names twice is written once. What is given back
/// says all of that, for the operator's log.
pub fn write(segment: &Segment, rows: &[Row]) -> Result<Option<OperatorOnly>, WriteError> {
    let (kept, left_out) = fit(rows);
    let kept = kept.into_iter().map(|(n, files)| (&rows[n], files));
    publish(segment, &encode(segment, kept.collect())?)?;
    Ok(left_out)
}

/// The rows that a table can have, by number and each with its distinct
/// files, and what the operator is told of the others: see [`write()`].
pub(super) fn fit(rows: &[Row]) -> (Vec<(usize, Vec<TableFile>)>, Option<OperatorOnly>) {
    let mut times: HashMap<&[u8; 32], usize> = HashMap::new();
    for row in rows {
        *times.entry(&row.binding).or_default() += 1;
    }
    let (mut kept, mut lines) = (Vec::new(), Vec::new());
    for (n, row) in rows.iter().enumerate() {
        let mut tell = |what: &str| lines.push(row.line(what));
        let times = times[&row.binding];
        if times > 1 {
            tell(&format!("left out: there {times} times"));
            continue;
        }
        let files = row.distinct_files();
        if let Some(why) = row.unfit(&files) {
            tell(&format!("left out: {why}"));
            continue;
        }
        let again = row.files.len() - files.len();
        if again > 0 {
            tell(&format!("files named again, written once: {again}"));
        }
        kept.push((n, files));
    }
    (kept, left_out(lines))
}

/// What the operator is told of rows that are not in a table as they were
/// given, a line for each.
pub(super) fn left_out(mut lines: Vec<LogLine>) -> Option<OperatorOnly> {
    lines.sort_by_cached_key(LogLine::text);
    // A commit that was there more than once is told once.
    lines.dedup();
    (!lines.is_empty()).then(|| told_lines(LogKind::LeftOut, lines))
}

/// Whether the table of `segment` is there, on, and the one that [`write()`]
/// makes of these rows.
pub(super) fn is_of(segment: &Segment, rows: &[Row]) -> bool {
    let (kept, _) = fit(rows);
    let kept = kept.into_iter().map(|(n, files)| (&rows[n], files));
    let Ok(want) = encode(segment, kept.collect()) else {
        return false;
    };
    let Ok(lookup) = read(segment) else {
        return false;
    };
    // The checksum is of all that is before it.
    let mut sum = [0; SUM_LEN];
    lookup.file.len() == want.len() as u64
        && lookup.file.read(&mut sum, lookup.sum_at()).is_ok()
        && want.ends_with(&sum)
}

/// Open `file` where it is linked for a table of `segment` and see that it is
/// what a table may say of it, bound to what `row` is. The error is for the
/// operator. What is given back is of the file that was read.
pub(super) fn verify(segment: &Segment, row: &Row, file: &TableFile) -> Result<Stamp, String> {
    let of = open_whole(segment, file).map_err(|fault| fault.text())?;
    match *of.binding() == row.binding {
        true => Ok(of.checked().0),
        false => Err(OTHER_COMMIT.into()),
    }
}

/// The stamp of `file` where it is linked for a table of `segment`; none when
/// no regular file of its size is there. Nothing is opened.
pub(super) fn stamp_of(segment: &Segment, file: &TableFile) -> Option<Stamp> {
    let about = fs::symlink_metadata(path_of(segment, file)).ok()?;
    (about.is_file() && about.len() == file.bytes).then(|| Stamp::of(&about))
}

/// `file` of a table of `segment`, whole.
fn open_whole(segment: &Segment, file: &TableFile) -> Result<PreparedFile, Fault> {
    check_file(Sized::open(&path_of(segment, file), MAX_FILE_BYTES)?, file)
}

/// `open` as the `file` that a table names.
fn check_file(open: Sized, file: &TableFile) -> Result<PreparedFile, Fault> {
    if open.len() != file.bytes {
        return Err(Fault::Bad("another size".into()));
    }
    Ok(PreparedFile::check(open, &file.name)?)
}

const OTHER_COMMIT: &str = "bound to another commit";

fn publish(segment: &Segment, bytes: &[u8]) -> anyhow::Result<()> {
    // What it cannot remove when it fails is garbage, as after a kill.
    let (mut file, temp) = temp_in(&segment.dir, TABLE_FILE)?;
    test_io_fault("scip_table_write")?;
    file.write_all(bytes)?;
    file.sync_all()?;
    test_fault("scip_table_tmp_written");
    test_io_fault("scip_table_rename")?;
    temp.rename(&segment.dir.join(TABLE_FILE))?;
    fsync(&segment.dir)
}

/// The bytes of a table of `rows`, each of another commit and with its files
/// in order, as [`write`] found it fit.
fn encode(segment: &Segment, mut rows: Vec<(&Row, Vec<TableFile>)>) -> Result<Vec<u8>, WriteError> {
    let bad = |what| Err(WriteError::Rows(what));
    rows.sort_unstable_by_key(|(r, _)| r.binding);
    if rows.len() > MAX_ROWS {
        return bad("too many");
    }
    let (mut table, mut files, mut operator) = (Vec::new(), Vec::new(), Vec::new());
    let mut count = 0;
    for (row, of_row) in &rows {
        table.extend(row.binding);
        table.extend((count as u32).to_le_bytes());
        table.extend((of_row.len() as u32).to_le_bytes());
        count += of_row.len();
        for f in of_row {
            if segment.dir_of(f.linked).is_none() {
                return bad("a file in the base of a base");
            }
            files.extend(f.name);
            files.extend(f.bytes.to_le_bytes());
            files.extend([u8::from(f.linked == Linked::Base), 0, 0, 0, 0, 0, 0, 0]);
        }
        operator.extend(row.produced.manifest);
        operator.extend((row.produced.indexes.len() as u32).to_le_bytes());
        for (sha256, root) in &row.produced.indexes {
            operator.extend(sha256);
            operator.extend(root);
        }
    }
    let operator_at = HEADER_LEN + table.len() + files.len();
    let len = operator_at + operator.len() + SUM_LEN;
    let mut out = Vec::with_capacity(len);
    out.extend(MAGIC);
    out.extend(FORMAT.to_le_bytes());
    out.extend((rows.len() as u32).to_le_bytes());
    out.extend(scheme());
    out.extend(segment.binding()?);
    out.extend((count as u32).to_le_bytes());
    out.extend(prepared::FORMAT.to_le_bytes());
    out.extend((operator_at as u64).to_le_bytes());
    for part in [table, files, operator] {
        out.extend(part);
    }
    let sum = *checksum().update(&out).finalize().as_bytes();
    out.extend(sum);
    Ok(out)
}

// ----------------------------------------------------------------- reading

impl From<ReadError> for OperatorOnly {
    fn from(e: ReadError) -> OperatorOnly {
        match e {
            ReadError::Outside => table_is("cut short"),
            ReadError::Io(e) => unread(e),
        }
    }
}

fn table_is(what: impl fmt::Display) -> OperatorOnly {
    told(LogKind::Table, what)
}

/// As [`table_is`], when it is not known what the table is.
fn unread(what: impl fmt::Display) -> OperatorOnly {
    let OperatorOnly(record, _) = table_is(what);
    OperatorOnly(record, true)
}

/// A row as it is read: its files are `files` of the table's.
struct ReadRow {
    /// Its number in the table.
    number: u64,
    binding: [u8; 32],
    files: Range<u64>,
}

impl ReadRow {
    fn decode(number: u64, b: &[u8]) -> ReadRow {
        let first = u64::from(u32_at(b, 32));
        ReadRow {
            number,
            binding: hash_at(b, 0),
            files: first..first + u64::from(u32_at(b, 36)),
        }
    }

    /// Whether a table of `files` files can have so many of them in a row.
    fn is_within(&self, files: u64) -> bool {
        let count = self.files.end - self.files.start;
        (1..=MAX_ROW_FILES as u64).contains(&count) && self.files.end <= files
    }
}

/// Entry `b` of the files of a table of `segment`.
fn decode_file(segment: &Segment, b: &[u8]) -> Result<TableFile, OperatorOnly> {
    let linked = match b[40] {
        0 => Linked::Here,
        1 => Linked::Base,
        _ => return Err(table_is("where a file is")),
    };
    if b[41..] != [0; 7] || segment.dir_of(linked).is_none() {
        return Err(table_is("where a file is"));
    }
    Ok(TableFile {
        name: hash_at(b, 0),
        bytes: u64_at(b, 32),
        linked,
    })
}

/// The open file of a table that was checked, and where its parts are. What
/// it holds does not depend on how many rows there are.
struct Lookup {
    segment: Segment,
    file: Sized,
    rows: u64,
    files: u64,
}

impl Lookup {
    fn files_at(&self) -> u64 {
        HEADER_LEN as u64 + self.rows * ROW_LEN as u64
    }

    fn operator_at(&self) -> u64 {
        self.files_at() + self.files * FILE_LEN as u64
    }

    fn sum_at(&self) -> u64 {
        self.file.len() - SUM_LEN as u64
    }

    /// The table in `file`, by the header `head`, whose counts are possible
    /// and have room in the file.
    fn new(segment: &Segment, file: Sized, head: &[u8]) -> Result<Lookup, OperatorOnly> {
        let (rows, files) = (u64::from(u32_at(head, 12)), u64::from(u32_at(head, 80)));
        if rows > MAX_ROWS as u64 || files > MAX_FILES as u64 {
            return Err(table_is("too many rows or files"));
        }
        let part = |n: u64, len: usize| n.checked_mul(len as u64);
        let operator_at = part(rows, ROW_LEN)
            .zip(part(files, FILE_LEN))
            .and_then(|(r, f)| r.checked_add(f)?.checked_add(HEADER_LEN as u64));
        let sum_at = file.len().checked_sub(SUM_LEN as u64);
        let room = operator_at.zip(sum_at).filter(|(at, sum)| at <= sum);
        let Some((operator_at, sum_at)) = room else {
            return Err(table_is("cut short"));
        };
        // No row is without a file.
        if !(rows..=rows * MAX_ROW_FILES as u64).contains(&files) {
            return Err(table_is("bounds: not the files of so many rows"));
        }
        // Nor is more hashed than the rows can have.
        if u64_at(head, 88) != operator_at
            || sum_at - operator_at > rows * MAX_ROW_OPERATOR_BYTES as u64
        {
            return Err(table_is("bounds"));
        }
        Ok(Lookup {
            segment: segment.clone(),
            file,
            rows,
            files,
        })
    }

    /// Check every row and file entry, a row beside its files.
    fn check(&self) -> Result<(), OperatorOnly> {
        let mut rows = Stream::new(&self.file, HEADER_LEN as u64, self.files_at());
        let mut files = Stream::new(&self.file, self.files_at(), self.operator_at());
        let mut at = 0;
        let mut last = None;
        for n in 0..self.rows {
            let row = ReadRow::decode(n, rows.next(ROW_LEN)?);
            if last.is_some_and(|last| last >= row.binding) {
                return Err(table_is("order of the rows"));
            }
            if row.files.start != at || !row.is_within(self.files) {
                return Err(table_is("a row's files"));
            }
            let mut before = None;
            for _ in row.files.clone() {
                let file = decode_file(&self.segment, files.next(FILE_LEN)?)?;
                if before.is_some_and(|before| before >= file.name) {
                    return Err(table_is("order of a row's files"));
                }
                before = Some(file.name);
            }
            at = row.files.end;
            last = Some(row.binding);
        }
        match at == self.files {
            true => Ok(()),
            false => Err(table_is("files of no row")),
        }
    }

    /// Whether the checksum is that of every byte before it.
    fn check_sum(&self) -> Result<(), OperatorOnly> {
        let (mut hash, sum_at) = (checksum(), self.sum_at());
        let mut buffer = vec![0; sum_at.min(BUFFER as u64) as usize];
        let mut at = 0;
        while at < sum_at {
            let n = (sum_at - at).min(buffer.len() as u64) as usize;
            self.file.read(&mut buffer[..n], at)?;
            hash.update(&buffer[..n]);
            at += n as u64;
        }
        let mut sum = [0; SUM_LEN];
        self.file.read(&mut sum, sum_at)?;
        match *hash.finalize().as_bytes() == sum {
            true => Ok(()),
            false => Err(table_is("checksum")),
        }
    }

    /// That what was read since the table was opened is what was checked.
    fn unwritten(&self) -> Result<(), Fault> {
        match self.file.is_unwritten()? {
            true => Ok(()),
            false => Err(changed()),
        }
    }

    /// Every file that the table names, in its order.
    fn each_file(
        &self,
        mut take: impl FnMut(&TableFile) -> Result<(), OperatorOnly>,
    ) -> Result<(), OperatorOnly> {
        let mut files = Stream::new(&self.file, self.files_at(), self.operator_at());
        for _ in 0..self.files {
            take(&decode_file(&self.segment, files.next(FILE_LEN)?)?)?;
        }
        self.unwritten().map_err(|e| unread(e.text()))
    }

    /// The files of the row that is bound to `binding`, each with its number
    /// in the table; none when there is no such row.
    fn row(&self, binding: &[u8; 32]) -> Result<Option<Vec<(u64, TableFile)>>, Fault> {
        let found = self.find(binding)?;
        let files = match &found {
            Some(row) => self.files_of(row)?,
            None => Vec::new(),
        };
        // After all was read, so it is of all that was.
        self.unwritten()?;
        Ok(found.map(|_| files))
    }

    fn find(&self, binding: &[u8; 32]) -> Result<Option<ReadRow>, Fault> {
        let (mut low, mut high) = (0, self.rows);
        // The bindings beside what is left.
        let (mut below, mut above) = (None, None);
        while low < high {
            let at = low + (high - low) / 2;
            let mut b = [0; ROW_LEN];
            self.file
                .read(&mut b, HEADER_LEN as u64 + at * ROW_LEN as u64)?;
            let row = ReadRow::decode(at, &b);
            if below.is_some_and(|b| row.binding <= b) || above.is_some_and(|a| row.binding >= a) {
                return Err(changed());
            }
            match row.binding.cmp(binding) {
                CmpOrdering::Less => (low, below) = (at + 1, Some(row.binding)),
                CmpOrdering::Greater => (high, above) = (at, Some(row.binding)),
                CmpOrdering::Equal if !row.is_within(self.files) => return Err(changed()),
                CmpOrdering::Equal => return Ok(Some(row)),
            }
        }
        Ok(None)
    }

    /// The files of `row`, which is within the table.
    fn files_of(&self, row: &ReadRow) -> Result<Vec<(u64, TableFile)>, Fault> {
        let mut bytes = [0; MAX_ROW_FILES * FILE_LEN];
        let bytes = &mut bytes[..(row.files.end - row.files.start) as usize * FILE_LEN];
        let at = self.files_at() + row.files.start * FILE_LEN as u64;
        self.file.read(bytes, at)?;
        let each = row.files.clone().zip(bytes.chunks_exact(FILE_LEN));
        each.map(|(n, b)| Ok((n, decode_file(&self.segment, b).map_err(|_| changed())?)))
            .collect()
    }
}

/// Read the table of `segment`. Everything about the table itself is checked
/// here, and nothing about the files it names.
fn read(segment: &Segment) -> Result<Lookup, OperatorOnly> {
    let path = segment.dir.join(TABLE_FILE);
    let file = Sized::open(&path, MAX_TABLE_BYTES).map_err(|e| match e {
        OpenError::Io(e) if e.kind() == ErrorKind::NotFound => {
            told(LogKind::NoTable, "the segment has no table")
        }
        OpenError::Io(e) => unread(e),
        OpenError::Invalid(what) => table_is(what),
    })?;
    let mut head = [0; HEADER_LEN];
    file.read(&mut head, 0)?;
    if head[..8] != MAGIC {
        return Err(table_is("magic"));
    }
    if u32_at(&head, 8) != FORMAT || u32_at(&head, 84) != prepared::FORMAT {
        return Err(table_is("format"));
    }
    if hash_at(&head, 16) != scheme() {
        return Err(table_is("scheme"));
    }
    let lookup = Lookup::new(segment, file, &head)?;
    // The rows first: what is no table is refused by its first bad row, and
    // not after all that its length claims was hashed.
    lookup.check()?;
    lookup.check_sum()?;
    let binding = segment.binding().map_err(|e| {
        let OperatorOnly(record, _) = told(LogKind::Segment, format!("{e:#}"));
        OperatorOnly(record, true)
    })?;
    if hash_at(&head, 48) != binding {
        return Err(table_is("bound to another segment"));
    }
    // The rows and the checksum were of the same bytes.
    lookup.unwritten().map_err(|e| unread(e.text()))?;
    Ok(lookup)
}

/// What opening a segment's table came to. It is never an error: the caller
/// serves without precise data then, and may open the table again later.
#[derive(Debug)]
pub enum Opened {
    On(Table),
    /// No row is served, and why, for the operator's log.
    Off(OperatorOnly),
}

/// The table of one segment, checked, and what is known of its files. `Debug`
/// shows no count: it would be of every commit, whoever may see it.
pub struct Table {
    lookup: Lookup,
    /// A file was found bad since the table was opened.
    off: AtomicBool,
    /// The files that were found good, by their number in the table.
    checked: Mutex<HashMap<u64, (Stamp, Arc<Checked>)>>,
    #[cfg(feature = "test-seams")]
    verified: std::sync::atomic::AtomicU64,
}

impl fmt::Debug for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Table").finish_non_exhaustive()
    }
}

/// Why a file of a commit, or the table itself, cannot be used.
enum Fault {
    /// It is not what the table says, or the table is not what it was.
    Bad(String),
    /// It could not be read; see [`PASSING`].
    Io(io::Error),
}

impl Fault {
    fn text(&self) -> String {
        match self {
            Fault::Bad(why) => why.clone(),
            Fault::Io(e) => e.to_string(),
        }
    }
}

/// The table is not what it was when it was checked.
fn changed() -> Fault {
    Fault::Bad("changed since it was opened".into())
}

impl From<io::Error> for Fault {
    fn from(e: io::Error) -> Fault {
        Fault::Io(e)
    }
}

/// Of the table's own bytes.
impl From<ReadError> for Fault {
    fn from(e: ReadError) -> Fault {
        match e {
            ReadError::Outside => changed(),
            ReadError::Io(e) => Fault::Io(e),
        }
    }
}

impl From<OpenError> for Fault {
    fn from(e: OpenError) -> Fault {
        match e {
            OpenError::Io(e) => Fault::Io(e),
            OpenError::Invalid(_) => Fault::Bad(e.to_string()),
        }
    }
}

impl Table {
    /// Open the table that serves the generation that `rec` records in the
    /// index directory `dir`, which is that of [`Segment::serving`]. **It is
    /// the only public way to a table:** that of any other segment may name an
    /// index that was withdrawn since.
    ///
    /// Of each prepared file that it names, a regular file of the size that
    /// the table says is there, where its flag says. What is in it is verified
    /// by [`Table::commit`].
    ///
    /// ```compile_fail,E0624
    /// use lanternfish_index::scip::table::{Opened, Segment, Table};
    /// fn any(segment: &Segment) -> Opened {
    ///     Table::open(segment)
    /// }
    /// ```
    pub fn serving(dir: &Path, rec: &SnapshotRecord) -> Opened {
        Table::open(&Segment::serving(dir, rec))
    }

    /// The table of any segment (tests).
    #[cfg(feature = "test-seams")]
    pub fn open_for_test(segment: &Segment) -> Opened {
        Table::open(segment)
    }

    fn open(segment: &Segment) -> Opened {
        let checked = read(segment).and_then(|lookup| {
            lookup.each_file(|file| {
                let bad = |why: &dyn fmt::Display| told_of(LogKind::File, &file.name, why);
                let about = fs::symlink_metadata(path_of(segment, file)).map_err(|e| bad(&e))?;
                if !about.is_file() {
                    return Err(bad(&"no regular file"));
                }
                if about.len() != file.bytes {
                    return Err(bad(&"another size"));
                }
                Ok(())
            })?;
            Ok(lookup)
        });
        match checked {
            Ok(lookup) => Opened::On(Table {
                lookup,
                off: AtomicBool::new(false),
                checked: Mutex::default(),
                #[cfg(feature = "test-seams")]
                verified: Default::default(),
            }),
            Err(why) => Opened::Off(why),
        }
    }

    /// Whether the table serves. Once it does not, no row has precise data
    /// until the table is opened again: whoever says that precise data is on
    /// reads this after a lookup. It is of the whole table, and says nothing
    /// of which commits have rows.
    pub fn is_on(&self) -> bool {
        !self.off.load(Ordering::Acquire)
    }

    /// The prepared files of `view`, opened; none when this table has no row
    /// for it. No other table is asked. The second is for the operator's log
    /// only, and the first does not say whether there is one.
    ///
    /// Each file is verified: it has the size that the table says, is what its
    /// name says, and is bound to what its row is. One that was, and has not
    /// changed since, is not read again. When one is not what it was, this
    /// table serves nothing from then on, to anyone, and the one call that
    /// finds it says so. After an error that is [`PASSING`] this call alone
    /// has nothing.
    pub fn commit(&self, view: View<'_>) -> (Option<Commit<'_>>, Option<OperatorOnly>) {
        if !self.is_on() {
            return (None, None);
        }
        let binding = binding_of(view);
        let row = match self.lookup.row(&binding) {
            Ok(Some(row)) => row,
            Ok(None) => return (None, None),
            Err(fault) => return (None, self.failed(None, fault)),
        };
        let mut files = Vec::new();
        for (n, named) in row {
            match self.file(n, &named, &binding) {
                Ok(file) => files.push((named.name, file)),
                Err(fault) => return (None, self.failed(Some(&named.name), fault)),
            }
        }
        (Some(Commit { table: self, files }), None)
    }

    /// `file`, the table's file `n`, of the row that is bound to `binding`.
    fn file(&self, n: u64, file: &TableFile, binding: &[u8; 32]) -> Result<PreparedFile, Fault> {
        let open = Sized::open(&path_of(&self.lookup.segment, file), MAX_FILE_BYTES)?;
        // Held for a moment only: no one waits for another's file to be read.
        let checked = || self.checked.lock().unwrap_or_else(PoisonError::into_inner);
        let known = checked().get(&n).cloned();
        if let Some((_, known)) = known.filter(|(stamp, _)| *stamp == open.stamp()) {
            return Ok(PreparedFile::known(open, known));
        }
        #[cfg(feature = "test-seams")]
        if open.len() == file.bytes {
            self.verified.fetch_add(1, Ordering::Relaxed);
        }
        let open = check_file(open, file)?;
        if open.binding() != binding {
            return Err(Fault::Bad(OTHER_COMMIT.into()));
        }
        checked().insert(n, open.checked());
        Ok(open)
    }

    /// What an operator is told of `fault` in the file `name`, or in the table
    /// itself. Unless it is passing it turns the table off, which is told
    /// once.
    fn failed(&self, name: Option<&[u8; 32]>, fault: Fault) -> Option<OperatorOnly> {
        let event = |kind| match name {
            Some(name) => told_of(kind, name, fault.text()),
            None => told(kind, fault.text()),
        };
        if matches!(&fault, Fault::Io(e) if is_passing(e)) {
            return Some(event(LogKind::Passing));
        }
        let first = !self.off.swap(true, Ordering::AcqRel);
        let kind = name.map_or(LogKind::Table, |_| LogKind::File);
        first.then(|| event(kind))
    }

    /// How often a file's directory was read and hashed (tests).
    #[cfg(feature = "test-seams")]
    pub fn verified_for_test(&self) -> u64 {
        self.verified.load(Ordering::Relaxed)
    }
}

/// Where `file` is. Reading and writing a table have seen that the base of a
/// base is not asked for.
fn path_of(segment: &Segment, file: &TableFile) -> PathBuf {
    let dir = segment.dir_of(file.linked).unwrap_or(&segment.dir);
    dir.join(file_name(&file.name))
}

/// What the rows of the table of `segment` were made from, a line for each in
/// their order: for operators only. The files that the table names are not
/// looked at. An error is why the table is off.
pub fn produced(segment: &Segment) -> Result<OperatorOnly, OperatorOnly> {
    let lookup = read(segment)?;
    let mut rows = Stream::new(&lookup.file, lookup.operator_at(), lookup.sum_at());
    let hex = |b: &[u8], at| blake3::Hash::from_bytes(hash_at(b, at)).to_hex();
    let mut text = String::new();
    for n in 0..lookup.rows {
        let fixed = rows.next(ROW_FIXED)?;
        let indexes = Produced::indexes_in(fixed)?;
        let line = if n == 0 { "" } else { "\n" };
        text += &format!("{line}manifest {}", hex(fixed, 0));
        for _ in 0..indexes {
            let index = rows.next(INDEX_LEN)?;
            text += &format!(" index {} root {}", hex(index, 0), hex(index, 32));
        }
    }
    rows.finish().ok_or_else(bad_operator_section)?;
    lookup.unwritten().map_err(|e| unread(e.text()))?;
    Ok(told(LogKind::Produced, text))
}

/// What the table that serves a generation says of its rows, for the publish
/// that replaces the generation: which files each commit has and what they were
/// made from. [`Expected::recorded`](super::publish::Expected::recorded) takes
/// one commit from it. No answer is made from it, and `Debug` shows nothing.
///
/// The files are not looked at, so one that is bad or gone does not cost the
/// other rows: each is verified when it is published. The table is read as when
/// it is opened, and its operator section once more. What is kept is 8 bytes a
/// row and one file descriptor.
pub struct Recorded {
    lookup: Lookup,
    /// Where each row's part of the operator section is.
    at: Vec<u64>,
}

impl fmt::Debug for Recorded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recorded").finish_non_exhaustive()
    }
}

impl Recorded {
    /// Of the table of [`Segment::serving`], and of no other. An error is why
    /// there is none that can be read: then no commit is carried over.
    pub fn serving(dir: &Path, rec: &SnapshotRecord) -> Result<Recorded, OperatorOnly> {
        let lookup = read(&Segment::serving(dir, rec))?;
        let mut rows = Stream::new(&lookup.file, lookup.operator_at(), lookup.sum_at());
        let (mut at, mut next) = (Vec::new(), lookup.operator_at());
        for _ in 0..lookup.rows {
            at.push(next);
            let indexes = Produced::indexes_in(rows.next(ROW_FIXED)?)?;
            for _ in 0..indexes {
                rows.next(INDEX_LEN)?;
            }
            next += (ROW_FIXED + indexes * INDEX_LEN) as u64;
        }
        rows.finish().ok_or_else(bad_operator_section)?;
        lookup.unwritten().map_err(|e| unread(e.text()))?;
        Ok(Recorded { lookup, at })
    }

    /// The row of `view` as it was given to be written; none when the table has
    /// none.
    pub(super) fn row(&self, view: View<'_>) -> Result<Option<Row>, OperatorOnly> {
        self.row_of(view.repo, view.commit, &view.listing.identity)
    }

    /// As [`row`](Self::row), of the view of a listing with this identity.
    pub(super) fn row_of(
        &self,
        repo: &str,
        commit: &str,
        listing: &[u8; 32],
    ) -> Result<Option<Row>, OperatorOnly> {
        let binding = prepared::binding(repo, commit, listing);
        let lookup = &self.lookup;
        let fault = |e: Fault| unread(e.text());
        let Some(row) = lookup.find(&binding).map_err(fault)? else {
            lookup.unwritten().map_err(fault)?;
            return Ok(None);
        };
        self.taken(&row, (repo.to_string(), commit.to_string()))
            .map(Some)
    }

    /// Every row, for an update that is to change none of them. The table does
    /// not say which commit a row is of.
    pub(super) fn rows(&self) -> Result<Vec<Row>, OperatorOnly> {
        let lookup = &self.lookup;
        let each = (0..lookup.rows).map(|n| {
            let mut b = [0; ROW_LEN];
            let at = HEADER_LEN as u64 + n * ROW_LEN as u64;
            lookup.file.read(&mut b, at)?;
            let row = ReadRow::decode(n, &b);
            if !row.is_within(lookup.files) {
                return Err(unread(changed().text()));
            }
            let binding: String = row.binding.iter().map(|b| format!("{b:02x}")).collect();
            self.taken(&row, ("a row of the table".into(), binding))
        });
        each.collect()
    }

    /// `row`, which is within the table, as it was given to be written.
    fn taken(&self, row: &ReadRow, of: (String, String)) -> Result<Row, OperatorOnly> {
        let lookup = &self.lookup;
        let fault = |e: Fault| unread(e.text());
        let files = lookup.files_of(row).map_err(fault)?;
        // Where it is linked is said when the row is published.
        let files = files.into_iter().map(|(_, f)| f.at(Linked::Here)).collect();
        let at = self.at[row.number as usize];
        let mut fixed = [0; ROW_FIXED];
        lookup.file.read(&mut fixed, at)?;
        let mut indexes = vec![0; Produced::indexes_in(&fixed)? * INDEX_LEN];
        lookup.file.read(&mut indexes, at + ROW_FIXED as u64)?;
        let each = indexes.chunks_exact(INDEX_LEN);
        let produced = Produced {
            manifest: hash_at(&fixed, 0),
            indexes: each.map(|b| (hash_at(b, 0), hash_at(b, 32))).collect(),
        };
        // After all was read, so it is of all that was.
        lookup.unwritten().map_err(fault)?;
        Ok(Row {
            binding: row.binding,
            of,
            files,
            produced,
        })
    }
}

// ------------------------------------------------------------------ lookup

/// The open prepared files of one commit. `Debug` shows nothing of them.
pub struct Commit<'t> {
    table: &'t Table,
    /// Each with its name-hash; never empty.
    files: Vec<([u8; 32], PreparedFile)>,
}

impl fmt::Debug for Commit<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Commit").finish_non_exhaustive()
    }
}

impl Commit<'_> {
    fn file(&self, n: usize) -> &PreparedFile {
        &self.files[n].1
    }
}

/// Several files say what several indexes in one [`Prepared`](super::Prepared)
/// do. An error is with the number of its file.
impl Source for Commit<'_> {
    type Error = (usize, RecordError);
    /// The number of its file, and the list.
    type List<'a>
        = (usize, PlaceList)
    where
        Self: 'a;

    fn is_of(&self, view: View<'_>) -> bool {
        self.files.iter().all(|(_, f)| f.is_of(view))
    }

    fn said(
        &self,
        path: &str,
        range: &Range<usize>,
    ) -> Result<Said<(usize, PlaceList)>, Self::Error> {
        // Said by the files' directories, before any record is read: what one
        // dropped, no other can answer for.
        if self.files.iter().any(|(_, f)| f.dropped(path)) {
            return Ok(Said::dropped());
        }
        let mut all = Said::default();
        for (n, (_, file)) in self.files.iter().enumerate() {
            let said = file.said(path, range).map_err(|e| (n, e))?;
            all.bound.extend(said.bound);
            all.lists.extend(said.lists.into_iter().map(|l| (n, l)));
        }
        Ok(all)
    }

    fn too_many(&self, (n, list): &(usize, PlaceList)) -> bool {
        self.file(*n).too_many(list)
    }

    fn same(&self, a: &(usize, PlaceList), b: &(usize, PlaceList)) -> Result<bool, Self::Error> {
        let file = self.file(a.0);
        if a.0 == b.0 {
            return file.same(&a.1, &b.1).map_err(|e| (a.0, e));
        }
        let same = file.same_places(&a.1, self.file(b.0), &b.1);
        same.map_err(|(side, e)| match side {
            Side::Own => (a.0, e),
            Side::Other => (b.0, e),
        })
    }

    fn all(
        &self,
        (n, list): &(usize, PlaceList),
        ok: &mut dyn FnMut(&str, &BlobKey, Range<usize>) -> bool,
    ) -> Result<bool, Self::Error> {
        self.file(*n).all(list, ok).map_err(|e| (*n, e))
    }
}

/// As [`super::lookup`], from the prepared files that a table gave for a
/// commit, by the same deciding function. `view` is checked again. The second
/// is for the operator's log only.
///
/// A record that cannot be used is [`Label::None`]: the answer does not say
/// that it is for another reason than any other. A file that can no longer be
/// read turns the table off, as in [`Table::commit`], and once the table is
/// off there is no label.
pub fn lookup(
    commit: &Commit<'_>,
    view: View<'_>,
    path: &str,
    range: Range<usize>,
) -> (Label, Option<OperatorOnly>) {
    if !commit.table.is_on() {
        return (Label::None, None);
    }
    let (n, e) = match decide(commit, view, path, range) {
        Ok(label) => return (label, None),
        Err(e) => e,
    };
    let name = &commit.files[n].0;
    let event = match e {
        RecordError::Bad => Some(told_of(LogKind::Record, name, e)),
        RecordError::Io(e) => commit.table.failed(Some(name), Fault::Io(e)),
    };
    (Label::None, event)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_error_that_says_nothing_of_the_file_is_passing() {
        let error = io::Error::from_raw_os_error;
        for n in PASSING {
            assert!(is_passing(&error(n)), "{n}");
        }
        for n in [
            libc::ENOENT,
            libc::EIO,
            libc::EACCES,
            libc::ESTALE,
            libc::ELOOP,
            libc::ENOSPC,
        ] {
            assert!(!is_passing(&error(n)), "{n}");
        }
        assert!(!is_passing(&ErrorKind::UnexpectedEof.into()));
    }

    /// While a record is read, too: a hard error turns the table off and is
    /// told once, a passing one every time.
    #[test]
    fn a_hard_error_turns_a_table_off_and_a_passing_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(TABLE_FILE);
        fs::write(&path, b"").unwrap();
        let table = Table {
            lookup: Lookup {
                segment: Segment::base(dir.path()),
                file: Sized::open(&path, 0).unwrap_or_else(|e| panic!("{e}")),
                rows: 0,
                files: 0,
            },
            off: AtomicBool::new(false),
            checked: Mutex::default(),
            #[cfg(feature = "test-seams")]
            verified: Default::default(),
        };
        let fails = |n| {
            let event = table.failed(Some(&[1; 32]), Fault::Io(io::Error::from_raw_os_error(n)));
            event.map(|e| (e.for_log().kind, table.is_on()))
        };
        assert_eq!(fails(libc::EMFILE), Some((LogKind::Passing, true)));
        assert_eq!(fails(libc::EMFILE), Some((LogKind::Passing, true)));
        assert_eq!(fails(libc::EIO), Some((LogKind::File, false)));
        assert_eq!(fails(libc::EIO), None);
    }
}

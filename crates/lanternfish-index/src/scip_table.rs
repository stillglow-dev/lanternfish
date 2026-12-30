//! The table: which prepared files serve which commits, for one segment.
//!
//! [`write`] puts it into a segment's directory as `scip.lfscip`,
//! [`Table::open`] checks it and every file it names, [`Table::commit`] gives
//! the files of one commit, and [`lookup`] answers from them as
//! [`super::lookup`] does from memory, by the same deciding function. Nothing
//! publishes it yet.
//!
//! ```text
//! 0    magic            [u8; 8] = b"LNFSSCP1"
//! 8    format           u32     = 1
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
//! the store's manifest, and each index's hash and root. **It is for operators
//! only, and the lookup path never reads it:** opening a table takes these
//! bytes through the checksum and does not decode or keep them, and nothing in
//! the lookup section depends on them, not even its length. Only [`produced`]
//! decodes them. One row:
//!
//! ```text
//! manifest [u8; 32], indexes u32,
//! indexes x { sha256 [u8; 32], root_len u32, root }
//! ```
//!
//! # What holds
//!
//! - The bytes are a function of the segment and the set of rows: no order of
//!   arrival, no time and no name of a machine is in them.
//! - `segment` binds the table to the segment as `nav.lfnav` is bound, over the
//!   same bytes of the index files, in a domain of its own. It does not depend
//!   on `nav.lfnav`.
//! - **All or nothing.** When anything about the table or about any file it
//!   names is not as it says, no row is served: [`Opened::Off`]. A table that
//!   is partly good must not serve, so that a withdrawn index never comes back.
//!   That is also so when a file goes bad after the table was opened: see
//!   [`Table::commit`].
//! - **One table.** Nothing here looks at another segment's table. A commit
//!   without a row in this one has no precise data, whatever older tables say.
//! - What is for operators is [`OperatorOnly`], which no answer can hold.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use lanternfish_core::BlobKey;
use lanternfish_nav::scip_store::MAX_ROOT_BYTES;

use super::prepared::{
    self, OpenError, PlaceList, PreparedFile, ReadError, RecordError, Sized, Written, file_name,
    hash_at, hash_fields, u32_at, u64_at,
};
use super::{Label, Said, Source, View, decide};
use crate::nav::index_header_bytes;
use crate::snapshot::{OVERLAY_FILE, fsync, write_synced};
use crate::update::{test_fault, test_io_fault};

/// The table of a segment directory.
pub const TABLE_FILE: &str = "scip.lfscip";
/// Its temporary name while it is written.
pub const TABLE_TMP_FILE: &str = "scip.lfscip.tmp";
/// Most rows of a table: served commits that have prepared files.
pub const MAX_ROWS: usize = 1 << 16;
/// Most prepared files that a table names.
pub const MAX_FILES: usize = 1 << 17;
/// Most prepared files of one row.
pub const MAX_ROW_FILES: usize = 64;
/// Most bytes of a table, the operator section included.
pub const MAX_TABLE_BYTES: u64 = 64 << 20;

const MAGIC: [u8; 8] = *b"LNFSSCP1";
const FORMAT: u32 = 1;
const HEADER_LEN: usize = 96;
const ROW_LEN: usize = 40;
const FILE_LEN: usize = 48;
const SUM_LEN: usize = 32;
/// Bytes of the operator section that are read at once for the checksum.
const BUFFER: usize = 64 << 10;

// ----------------------------------------------------------- operator values

/// A value for the operator's log and never for an answer: a reason, a file's
/// name, a hash or a count. It has no `Display`, no `Serialize` and no
/// conversion, and `Debug` does not show it.
///
/// An answer has no place for one:
///
/// ```compile_fail,E0308
/// use lanternfish_index::scip::{Label, table::{Event, OperatorOnly}};
/// fn told(event: OperatorOnly<Event>) -> Label {
///     Label::Places(vec![event])
/// }
/// ```
///
/// ```compile_fail,E0277
/// use lanternfish_index::scip::table::{Event, OperatorOnly};
/// fn told(event: OperatorOnly<Event>) -> String {
///     serde_json::to_string(&event).unwrap()
/// }
/// ```
///
/// ```compile_fail,E0277
/// use lanternfish_index::scip::table::{Event, OperatorOnly};
/// fn told(event: OperatorOnly<Event>) -> String {
///     format!("{event}")
/// }
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct OperatorOnly<T>(T);

impl<T> OperatorOnly<T> {
    /// The value, for the operator's log.
    pub fn for_log(&self) -> &T {
        &self.0
    }
}

impl<T> fmt::Debug for OperatorOnly<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OperatorOnly(..)")
    }
}

/// Why a table serves nothing. Handed out as [`OperatorOnly`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OffReason {
    /// The segment has no table: nothing is wrong.
    #[error("the segment has no table")]
    NoTable,
    /// The files that the segment's binding is made from could not be read.
    #[error("the segment of a table: {0}")]
    Segment(String),
    /// The table could not be read, or is not one that this build wrote for
    /// this segment.
    #[error("the table: {0}")]
    Table(String),
    /// A prepared file is not what the table says.
    #[error("prepared file {name}: {why}")]
    File { name: String, why: String },
}

/// What an operator may log of a lookup. Handed out as [`OperatorOnly`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Event {
    /// A file went bad after the table was opened: the table is off from now
    /// on.
    #[error("the table is off: {0}")]
    Off(OffReason),
    /// A record of this prepared file could not be used: the range has no
    /// label.
    #[error("prepared file {name}: {why}")]
    Record { name: String, why: String },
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

    /// The directory that a file is linked in; none for the base of a base.
    fn dir_of(&self, linked: Linked) -> Option<&Path> {
        match linked {
            Linked::Here => Some(&self.dir),
            Linked::Base => self.over.as_ref().map(|(base, _)| &**base),
        }
    }
}

/// The names in `dir` that belong to this module and to [`prepared`]: the
/// table, prepared files and what a killed writer of either left. The table is
/// first, so that whoever removes them in this order never leaves one that
/// names files which are gone. Only `temporary`: only what a writer left.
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
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        let left = name == TABLE_TMP_FILE || name.starts_with(prepared::TMP_PREFIX);
        if left || !temporary && is_segment_file(name) {
            found.push((name != TABLE_FILE, dir.join(name)));
        }
    }
    found.sort_unstable();
    Ok(found.into_iter().map(|(_, path)| path).collect())
}

/// Whether `name` is that of a table, of a prepared file, or of one that is
/// being written.
pub fn is_segment_file(name: &str) -> bool {
    name == TABLE_FILE
        || name == TABLE_TMP_FILE
        || name.starts_with(prepared::TMP_PREFIX)
        || name
            .strip_suffix(prepared::EXTENSION)
            .is_some_and(|stem| stem.ends_with('.'))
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
}

impl fmt::Debug for TableFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableFile").finish_non_exhaustive()
    }
}

/// What a row was made from: for operators only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Produced {
    /// A hash of the store's manifest of the commit.
    pub manifest: [u8; 32],
    /// The SHA-256 and the root of each index, in any order; read back, they
    /// are sorted.
    pub indexes: Vec<([u8; 32], String)>,
}

/// One served commit that has prepared files. `Debug` shows a count.
#[derive(Clone, PartialEq, Eq)]
pub struct Row {
    binding: [u8; 32],
    files: Vec<TableFile>,
    produced: Produced,
}

impl Row {
    /// `files`, in any order, are the prepared files of `view`.
    pub fn new(view: View<'_>, files: Vec<TableFile>, produced: Produced) -> Row {
        Row {
            binding: binding_of(view),
            files,
            produced,
        }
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
/// rows name are not looked at: [`Table::open`] does that.
pub fn write(segment: &Segment, rows: &[Row]) -> Result<(), WriteError> {
    let bytes = encode(segment, rows)?;
    let tmp = segment.dir.join(TABLE_TMP_FILE);
    let renamed = write_synced(&tmp, &bytes).and_then(|()| {
        test_fault("scip_table_tmp_written");
        test_io_fault("scip_table_rename")?;
        Ok(fs::rename(&tmp, segment.dir.join(TABLE_FILE))?)
    });
    if let Err(e) = renamed {
        // What cannot be removed is garbage, as after a kill.
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    fsync(&segment.dir)?;
    Ok(())
}

fn encode(segment: &Segment, rows: &[Row]) -> Result<Vec<u8>, WriteError> {
    let bad = |what| Err(WriteError::Rows(what));
    let mut rows: Vec<&Row> = rows.iter().collect();
    rows.sort_unstable_by_key(|r| r.binding);
    if rows.len() > MAX_ROWS {
        return bad("too many");
    }
    if rows.windows(2).any(|w| w[0].binding == w[1].binding) {
        return bad("a commit twice");
    }
    let (mut table, mut files, mut operator) = (Vec::new(), Vec::new(), Vec::new());
    let mut count = 0;
    for row in &rows {
        if !(1..=MAX_ROW_FILES).contains(&row.files.len()) {
            return bad("no files of a commit, or too many");
        }
        table.extend(row.binding);
        table.extend((count as u32).to_le_bytes());
        table.extend((row.files.len() as u32).to_le_bytes());
        count += row.files.len();
        if count > MAX_FILES {
            return bad("too many files");
        }
        let mut of_row = row.files.clone();
        of_row.sort_unstable();
        if of_row.windows(2).any(|w| w[0].name == w[1].name) {
            return bad("a file twice");
        }
        for f in of_row {
            if segment.dir_of(f.linked).is_none() {
                return bad("a file in the base of a base");
            }
            files.extend(f.name);
            files.extend(f.bytes.to_le_bytes());
            files.extend([u8::from(f.linked == Linked::Base), 0, 0, 0, 0, 0, 0, 0]);
        }
        let mut indexes: Vec<_> = row.produced.indexes.iter().collect();
        indexes.sort_unstable();
        operator.extend(row.produced.manifest);
        operator.extend((indexes.len() as u32).to_le_bytes());
        for (sha256, root) in indexes {
            if root.len() > MAX_ROOT_BYTES {
                return bad("a root that is too long");
            }
            operator.extend(sha256);
            operator.extend((root.len() as u32).to_le_bytes());
            operator.extend(root.as_bytes());
        }
    }
    let operator_at = HEADER_LEN + table.len() + files.len();
    let len = operator_at + operator.len() + SUM_LEN;
    if len as u64 > MAX_TABLE_BYTES {
        return bad("too many bytes");
    }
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

impl From<ReadError> for OffReason {
    fn from(e: ReadError) -> OffReason {
        match e {
            ReadError::Outside => table_is("cut short"),
            ReadError::Io(e) => table_is(e),
        }
    }
}

fn table_is(what: impl fmt::Display) -> OffReason {
    OffReason::Table(what.to_string())
}

/// A row as it is read: its files are `files` of [`Lookup::files`].
struct ReadRow {
    binding: [u8; 32],
    files: Range<usize>,
}

/// The lookup section, checked.
struct Lookup {
    rows: Vec<ReadRow>,
    files: Vec<TableFile>,
}

/// Read the table of `segment`. Everything about the table itself is checked
/// here, and nothing about the files it names. Also the open table and where
/// its operator section is.
fn read(segment: &Segment) -> Result<(Lookup, Sized, Range<u64>), OffReason> {
    let path = segment.dir.join(TABLE_FILE);
    let file = Sized::open(&path, MAX_TABLE_BYTES).map_err(|e| match e {
        OpenError::Io(e) if e.kind() == ErrorKind::NotFound => OffReason::NoTable,
        OpenError::Io(e) => table_is(e),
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
    let (rows, files) = (u32_at(&head, 12) as usize, u32_at(&head, 80) as usize);
    if rows > MAX_ROWS || files > MAX_FILES {
        return Err(table_is("too many rows or files"));
    }
    // No overflow: both counts are under their caps.
    let lookup_len = rows * ROW_LEN + files * FILE_LEN;
    let operator_at = (HEADER_LEN + lookup_len) as u64;
    let sum_at = file.len().checked_sub(SUM_LEN as u64);
    let Some(sum_at) = sum_at.filter(|at| operator_at <= *at) else {
        return Err(table_is("cut short"));
    };
    if u64_at(&head, 88) != operator_at {
        return Err(table_is("bounds"));
    }
    // Within the file and under the caps, so this much is there to be read.
    let mut lookup = vec![0; lookup_len];
    file.read(&mut lookup, HEADER_LEN as u64)?;
    let mut hash = checksum();
    hash.update(&head).update(&lookup);
    let mut buffer = vec![0; BUFFER.min((sum_at - operator_at) as usize)];
    let mut at = operator_at;
    while at < sum_at {
        let n = buffer.len().min((sum_at - at) as usize);
        file.read(&mut buffer[..n], at)?;
        hash.update(&buffer[..n]);
        at += n as u64;
    }
    let mut sum = [0; SUM_LEN];
    file.read(&mut sum, sum_at)?;
    if *hash.finalize().as_bytes() != sum {
        return Err(table_is("checksum"));
    }
    let binding = segment.binding();
    if hash_at(&head, 48) != binding.map_err(|e| OffReason::Segment(format!("{e:#}")))? {
        return Err(table_is("bound to another segment"));
    }
    let lookup = decode(segment, &lookup, rows, files).map_err(table_is)?;
    Ok((lookup, file, operator_at..sum_at))
}

/// `bytes`, which are `rows` rows and `files` files.
fn decode(
    segment: &Segment,
    bytes: &[u8],
    rows: usize,
    files: usize,
) -> Result<Lookup, &'static str> {
    let (table, named) = bytes.split_at(rows * ROW_LEN);
    let mut out = Lookup {
        rows: Vec::with_capacity(rows),
        files: Vec::with_capacity(files),
    };
    for f in named.chunks_exact(FILE_LEN) {
        let linked = match f[40] {
            0 => Linked::Here,
            1 => Linked::Base,
            _ => return Err("where a file is"),
        };
        if f[41..] != [0; 7] || segment.dir_of(linked).is_none() {
            return Err("where a file is");
        }
        out.files.push(TableFile {
            name: hash_at(f, 0),
            bytes: u64_at(f, 32),
            linked,
        });
    }
    let mut at = 0;
    for r in table.chunks_exact(ROW_LEN) {
        let binding = hash_at(r, 0);
        let (first, count) = (u32_at(r, 32) as usize, u32_at(r, 36) as usize);
        if out.rows.last().is_some_and(|last| last.binding >= binding) {
            return Err("order of the rows");
        }
        if first != at || !(1..=MAX_ROW_FILES).contains(&count) || count > files - at {
            return Err("a row's files");
        }
        at += count;
        if !out.files[first..at].is_sorted_by(|a, b| a.name < b.name) {
            return Err("order of a row's files");
        }
        out.rows.push(ReadRow {
            binding,
            files: first..at,
        });
    }
    match at == files {
        true => Ok(out),
        false => Err("files of no row"),
    }
}

/// What opening a segment's table came to. It is never an error: the caller
/// serves without precise data then.
#[derive(Debug)]
pub enum Opened {
    On(Table),
    /// No row is served, and why, for the operator's log.
    Off(OperatorOnly<OffReason>),
}

/// The table of one segment, checked, with every file it names. `Debug` shows
/// no count: it would be of every commit, whoever may see it.
pub struct Table {
    segment: Segment,
    lookup: Lookup,
    /// A file was found bad since the table was opened.
    off: AtomicBool,
}

impl fmt::Debug for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Table").finish_non_exhaustive()
    }
}

/// What was found, and what the operator may log of finding it.
#[derive(Debug)]
pub struct Looked<T> {
    pub found: T,
    pub event: Option<OperatorOnly<Event>>,
}

impl Table {
    /// Open the table of `segment` and every prepared file it names: each is
    /// there, where its flag says, has the size that the table says, passes
    /// [`PreparedFile::open`] and is bound to what its row is.
    ///
    /// This reads the header and directory of every file, one at a time, and
    /// keeps none of them open.
    pub fn open(segment: &Segment) -> Opened {
        let checked = read(segment).and_then(|(lookup, ..)| {
            for row in &lookup.rows {
                for file in &lookup.files[row.files.clone()] {
                    open_file(segment, file, &row.binding)?;
                }
            }
            Ok(lookup)
        });
        match checked {
            Ok(lookup) => Opened::On(Table {
                segment: segment.clone(),
                lookup,
                off: AtomicBool::new(false),
            }),
            Err(why) => Opened::Off(OperatorOnly(why)),
        }
    }

    /// The prepared files of `view`, opened; none when this table has no row
    /// for it. No other table is asked.
    ///
    /// The files are checked again as [`Table::open`] did. When one is no
    /// longer what it was, this table serves nothing from then on, to anyone,
    /// and the one call that finds it says so in its event. What was opened
    /// before stays open.
    pub fn commit(&self, view: View<'_>) -> Looked<Option<Commit>> {
        let none = Looked {
            found: None,
            event: None,
        };
        if self.off.load(Ordering::Acquire) {
            return none;
        }
        let binding = binding_of(view);
        let rows = &self.lookup.rows;
        let Ok(at) = rows.binary_search_by(|r| r.binding.cmp(&binding)) else {
            return none;
        };
        let files = self.lookup.files[rows[at].files.clone()].iter();
        let opened = files.map(|f| Ok((f.name, open_file(&self.segment, f, &binding)?)));
        match opened.collect::<Result<_, _>>() {
            Ok(files) => Looked {
                found: Some(Commit { files }),
                event: None,
            },
            Err(why) => {
                let first = !self.off.swap(true, Ordering::AcqRel);
                Looked {
                    found: None,
                    event: first.then_some(OperatorOnly(Event::Off(why))),
                }
            }
        }
    }
}

/// Open `file` and check all that a table says of it.
fn open_file(
    segment: &Segment,
    file: &TableFile,
    binding: &[u8; 32],
) -> Result<PreparedFile, OffReason> {
    let name = file_name(&file.name);
    let bad = |why: String| OffReason::File {
        name: name.clone(),
        why,
    };
    let dir = segment.dir_of(file.linked);
    let dir = dir.ok_or_else(|| bad("in the base of a base".into()))?;
    let open = PreparedFile::open(&dir.join(&name), &file.name).map_err(|e| bad(e.to_string()))?;
    if open.len() != file.bytes {
        return Err(bad("another size".into()));
    }
    if open.binding() != binding {
        return Err(bad("bound to another commit".into()));
    }
    Ok(open)
}

/// What the rows of the table of `segment` were made from, in their order: for
/// operators only. The files that the table names are not looked at.
pub fn produced(segment: &Segment) -> Result<OperatorOnly<Vec<Produced>>, OperatorOnly<OffReason>> {
    let all = read(segment).and_then(|(lookup, file, at)| {
        // The file is under its cap.
        let mut bytes = vec![0; (at.end - at.start) as usize];
        file.read(&mut bytes, at.start)?;
        let decoded = decode_produced(&bytes, lookup.rows.len());
        decoded.ok_or_else(|| table_is("operator section"))
    });
    all.map(OperatorOnly).map_err(OperatorOnly)
}

fn decode_produced(mut bytes: &[u8], rows: usize) -> Option<Vec<Produced>> {
    let mut take = |n: usize| bytes.split_off(..n);
    let mut out = Vec::new();
    for _ in 0..rows {
        let fixed = take(36)?;
        let mut indexes = Vec::new();
        for _ in 0..u32_at(fixed, 32) {
            let index = take(36)?;
            let root = take(u32_at(index, 32) as usize)?;
            indexes.push((hash_at(index, 0), String::from_utf8(root.to_vec()).ok()?));
        }
        out.push(Produced {
            manifest: hash_at(fixed, 0),
            indexes,
        });
    }
    bytes.is_empty().then_some(out)
}

// ------------------------------------------------------------------ lookup

/// The open prepared files of one commit. `Debug` shows nothing of them.
pub struct Commit {
    /// Each with its name-hash; never empty.
    files: Vec<([u8; 32], PreparedFile)>,
}

impl fmt::Debug for Commit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Commit").finish_non_exhaustive()
    }
}

impl Commit {
    fn file(&self, n: usize) -> &PreparedFile {
        &self.files[n].1
    }
}

/// Several files say what several indexes in one [`Prepared`](super::Prepared)
/// do. An error is with the number of its file.
impl Source for Commit {
    type Error = (usize, RecordError);
    /// The number of its file, and the list.
    type List<'a> = (usize, PlaceList);

    fn is_of(&self, view: View<'_>) -> bool {
        self.files.iter().all(|(_, f)| f.is_of(view))
    }

    fn said(&self, path: &str, range: &Range<usize>) -> Result<Said<Self::List<'_>>, Self::Error> {
        let mut all = Said::default();
        for (n, (_, file)) in self.files.iter().enumerate() {
            let said = file.said(path, range).map_err(|e| (n, e))?;
            all.bound.extend(said.bound);
            all.lists.extend(said.lists.into_iter().map(|l| (n, l)));
        }
        Ok(all)
    }

    fn too_many(&self, (n, list): &Self::List<'_>) -> bool {
        self.file(*n).too_many(list)
    }

    fn same(&self, a: &Self::List<'_>, b: &Self::List<'_>) -> Result<bool, Self::Error> {
        let file = self.file(a.0);
        let same = match a.0 == b.0 {
            true => file.same(&a.1, &b.1),
            false => file.same_places(&a.1, self.file(b.0), &b.1),
        };
        same.map_err(|e| (a.0, e))
    }

    fn all(
        &self,
        (n, list): &Self::List<'_>,
        ok: &mut dyn FnMut(&str, &BlobKey, Range<usize>) -> bool,
    ) -> Result<bool, Self::Error> {
        self.file(*n).all(list, ok).map_err(|e| (*n, e))
    }
}

/// As [`super::lookup`], from the prepared files that a table gave for a
/// commit, by the same deciding function. `view` is checked again.
///
/// A record that cannot be used is [`Label::None`] and an event: the answer
/// does not say which of the two it was.
pub fn lookup(commit: &Commit, view: View<'_>, path: &str, range: Range<usize>) -> Looked<Label> {
    match decide(commit, view, path, range) {
        Ok(found) => Looked { found, event: None },
        Err((n, e)) => Looked {
            found: Label::None,
            event: Some(OperatorOnly(Event::Record {
                name: file_name(&commit.files[n].0),
                why: e.to_string(),
            })),
        },
    }
}

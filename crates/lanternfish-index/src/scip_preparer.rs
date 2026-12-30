//! The preparer: from the store and the served commits to staged files and
//! the request of the next publish.
//!
//! [`StorePreparer::pass`] is given the commits that are eligible. It prepares
//! those whose files are not of what the store has now, stages them, and gives
//! the [`Request`] that the next build or update is to publish.
//!
//! # A pass
//!
//! 1. Each commit's manifest is read. A commit whose serving row, or whose file
//!    that waits to be published, was made from just that is left as it is:
//!    nothing of its indexes is read.
//! 2. Any other is prepared from the very manifest that was read and staged, one
//!    after the other: first what a publish lost
//!    ([`StorePreparer::after_publish`]), then the repositories in turn, in the
//!    order of their ids: one such commit of each, so that none waits for all of
//!    another's.
//! 3. Every manifest is read once more. A file that was staged is asked for
//!    only if the store has by then what it was made from.
//!
//! # What withdraws a row
//!
//! Only what the store positively says:
//!
//! - **It has nothing of the commit, twice**: the store is there, and the
//!   commit's directory is not or has no manifest (`index.json`), in two passes
//!   running of those that looked at it. So a commit is withdrawn by deleting
//!   either. Anything else that a look comes to starts the count anew. Whoever
//!   replaces a manifest renames the new one over it: one that is written under
//!   another name while the old one is gone is a missing one.
//! - **A valid manifest that lists no index**: at the next request.
//! - **A valid manifest of something else** than the row was made from: at the
//!   next request too, also when what it lists is refused or is not ready.
//!
//! Everything else keeps the row as it is, and gives up no file: a read that
//! fails or takes too long, a manifest that is no valid one or is too large,
//! files that are not (yet) those of the manifest, a directory with too many
//! entries, and a pass that ended before it came to the commit. The reason is
//! told (`scip_not_prepared`), and so is a missing manifest.
//!
//! A pass that ends early gives a request all the same: it withdraws what it had
//! established by then and keeps the other rows.
//!
//! What the store has for a commit is never kept from one pass to the next. What
//! is kept is which files were asked for or staged ([`Expected`]), and each is
//! compared with what the store has then.
//!
//! # Known limits
//!
//! - **A state of the store that does not end keeps the row without bound**: a
//!   manifest that names another repository or commit, one that cannot be
//!   parsed, or a read error that every pass meets. The operator is told once in
//!   each pass, and nothing else ends it. To withdraw the row, delete the
//!   manifest, or have it list no index.
//! - **While the serving table cannot be read there is no request**, for as long
//!   as that lasts, so nothing is withdrawn meanwhile either. The worker that
//!   calls this must never let that block an ordinary index update.
//!
//! # What costs what
//!
//! - **A commit** whose index is refused or cannot be read costs no other commit
//!   anything. What was refused is told in each pass, and is read again only when
//!   the manifest is another.
//! - **The disk floor** stops the staging, not the pass: no file is staged that
//!   would leave less free than the floor. What was not prepared is told
//!   (`disk_floor`). After a file that did not fit the pass goes on with the
//!   commits whose indexes have fewer bytes. The size of the file is remembered:
//!   the commit is not prepared again before there is room for it, and the next
//!   pass tries others, so that large ones do not keep smaller ones out.
//!   A commit whose index has changed loses its row all the same: its old file is
//!   of something that the store no longer has.
//! - **A read of a commit that takes too long** costs that commit only, as long
//!   as the store itself answers. The commit is set aside: it is not tried in
//!   the next pass, then in the next two, and so on up to 64, until it is
//!   prepared or its manifest is another. What is served of it stays meanwhile.
//! - **The store** is unavailable when its directory or its marker is not there,
//!   cannot be read or is not read in time. The pass ends then
//!   (`store_unavailable`). The same holds for a store without any
//!   repository's directory: a bucket that was emptied or is not filled yet does
//!   not say that every index was withdrawn, and what was not found in a pass
//!   that ends so does not count. Whoever wants that has the manifests list no
//!   index.
//! - **The serving table** says what is served. When it, or the record of the
//!   generation, cannot be read, that is not known, and a request would leave
//!   served commits out. So there is none ([`Pass::request`]), and
//!   `table_unreadable` is told. It is another thing when there is no table, or
//!   when it was read and is none that this build can use: then nothing is
//!   served, and the pass begins with nothing.
//!
//! A pass that gets through the whole store has leftovers swept
//! ([`Request::sweep_leftovers`]), until the publish of a request that says so is
//! told of. One that was only short of room does too, as leftovers may be what
//! fills the disk. One that ended early, or that could stage nothing for another
//! reason, does not. A file that this process
//! staged and that is not wanted any more is given up in each request, until a
//! publish has removed it.
//!
//! # What the caller must do
//!
//! - **Decide what is eligible.** Nothing here asks who may see what. A commit
//!   that is not given has no row in what is published, whatever it had.
//! - **Name a commit that is eligible and that something is wrong with as
//!   [`Kept`]** ([`StorePreparer::pass_keeping`]). Nothing of it is read from the
//!   store, and the row that it has stays, without bound, for as long as it is
//!   named so.
//! - **Never pass an empty list because of an error.** An empty list withdraws
//!   every row, and one that is cut short withdraws what it lacks. A caller that
//!   cannot tell what is eligible leaves the pass out.
//! - **Check the ref when a row answers.** Several refs of one commit make one
//!   row, and the row does not say which of them was eligible
//!   ([`Eligible::ref_name`]). A commit that is eligible by one ref has its row
//!   for a caller who comes by another. So whoever reads a row for an answer
//!   first checks that the ref of the answering row is itself eligible, and then
//!   who may see it.
//! - **Run one staging process for an index directory.** What another one has
//!   staged is taken for a leftover here and is swept. A pass holds the staging
//!   lock from the first commit that it prepares to the last, so a second process
//!   waits and then stages nothing; but between passes nothing keeps it out.
//! - **Publish one request at a time for an index directory, and each at most
//!   once**, or drop it. Hand what a publish came to back with the request's id
//!   ([`StorePreparer::after_publish`]) before a request that was made later is
//!   published. A pass can begin before that. Once a pass has given its request,
//!   no publish of an older one is to begin, **nor is one that began before to
//!   be still running when the pass returns**: the newer does not know of the rows
//!   that it would add. Whoever begins a pass only when no publish of a request
//!   waits or runs keeps all of this. The [`Publisher`] refuses an older one only once a newer
//!   one is published; what it publishes then has the newer one's rows. It cannot
//!   tell when the older one is published first.
//! - **Drop a request that changes nothing** ([`Request::wants`]): each publish
//!   writes a generation.
//! - **Have every other update carry the rows over**
//!   ([`Publisher::carry_over`]). It may run at any time, also during a pass.
//!
//! No writer lock and no publish lock is taken: a publish can run during a pass.
//! It leaves the staged files that it is done with to the next publish then.
//!
//! # Reading the store
//!
//! Every read of the store is made by one function, on a thread of its own, and
//! is waited for until its deadline. A system call that hangs cannot be stopped:
//! its thread is left behind. While one of the store itself is, no other read is
//! begun. Of commits' reads two may be left behind before no index is read, and
//! three before no manifest is. So a hung store holds four threads at most, and
//! never the pass, let alone a publish.
//!
//! # Memory
//!
//! One index is in memory at a time: its bytes, at most
//! [`ScipLimits::index_bytes`](lanternfish_nav::scip::ScipLimits::index_bytes)
//! (512 MiB), and what decoding makes of them. Beside it is what was kept of the
//! same commit's indexes before it, at most
//! [`MAX_COMMIT_BYTES`](super::MAX_COMMIT_BYTES), and it is dropped once it is
//! staged. Each of the two reads that may be left behind can hold the bytes of
//! one index more. Of every eligible commit a few hundred bytes are kept, and 64
//! for each index that its manifest lists; the [`Publisher`] keeps as much again
//! of the newest request that it has published.
//!
//! # Who is told
//!
//! What a pass gives is the request, which has no text, and values for the
//! operator's log ([`OperatorOnly`]) and counters ([`Reason`],
//! [`CommitState`]), which are of every commit, hidden ones too. Nothing here may
//! reach an answer: not a name, a count or a duration, and not whether a pass is
//! running.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use lanternfish_core::BlobKey;
use lanternfish_nav::scip_store::{self, DirStore, Found, MARKER, StoreError, Wait};

use super::prepared::{binding, hash_fields};
use super::publish::{Expected, Published, Publisher, Request, StageError, Staged, Stager};
use super::table::{LogKind, LogLine, OperatorOnly, Produced, Recorded, told, told_lines};
use super::{Listing, Outcome, PrepareError, Preparer, Refusal, Refused, View};
use crate::snapshot::{SnapshotRecord, read_record};

/// How long a read of the store may take, besides [`WAIT_PER_MIB`].
const WAIT: Duration = Duration::from_secs(60);
/// How much longer for each MiB of an index.
const WAIT_PER_MIB: Duration = Duration::from_secs(1);
/// How often the serving table is looked for when a publish replaces it
/// meanwhile.
const READS_OF_THE_TABLE: usize = 4;
/// How often the clock is looked at while a read is waited for.
const TICK: Duration = Duration::from_millis(20);

#[cfg(feature = "test-seams")]
thread_local! {
    static INDEXES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many indexes the passes of this thread have read (tests).
#[cfg(feature = "test-seams")]
pub fn indexes_read_for_test() -> u64 {
    INDEXES_READ.with(std::cell::Cell::get)
}

// ------------------------------------------------------------------- input

/// A served commit that may have precise data, by the caller's word. `Debug`
/// shows nothing of it.
#[derive(Clone)]
pub struct Eligible {
    pub repo: String,
    pub commit: String,
    /// The [identity](Listing::identity) of the commit's listing in the
    /// generation that is served.
    pub listing: [u8; 32],
    /// The ref of the row that the commit was taken from. It is for [`Served`]
    /// alone. A commit that is given for several refs is prepared once, for the
    /// first.
    pub ref_name: String,
}

impl fmt::Debug for Eligible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Eligible").finish_non_exhaustive()
    }
}

impl Eligible {
    fn key(&self) -> Key {
        Key {
            repo: self.repo.clone(),
            commit: self.commit.clone(),
            listing: self.listing,
        }
    }

    /// A line of the operator's log about it.
    fn line(&self, what: impl fmt::Display) -> LogLine {
        LogLine::new(&self.repo, &self.commit, what)
    }

    /// As [`line`](Self::line), about these indexes.
    fn line_of(&self, what: impl fmt::Display, indexes: &[(String, Refusal)]) -> LogLine {
        LogLine {
            indexes: indexes.iter().map(|(name, _)| name.clone()).collect(),
            ..self.line(what)
        }
    }

    /// What names the commit in a table. It says nothing of it.
    pub(super) fn binding(&self) -> [u8; 32] {
        binding(&self.repo, &self.commit, &self.listing)
    }
}

/// A served commit that is not looked at, as something is wrong with it by the
/// caller's word, and whose row stays as it is. `Debug` shows nothing of it.
#[derive(Clone)]
pub struct Kept {
    /// With the listing that the commit's row is of: a row is found by it alone.
    pub of: Eligible,
    /// What the operator is told.
    pub why: String,
}

impl fmt::Debug for Kept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Kept").finish_non_exhaustive()
    }
}

/// The files of the served commits. Only what is prepared is asked for.
pub trait Served {
    type Blob: Read;

    /// The listing of `of`, whose identity is [`Eligible::listing`].
    fn listing(&mut self, of: &Eligible) -> anyhow::Result<Listing>;

    /// The content of a listed id: see [`Preparer::prepare`].
    fn blob(&mut self, of: &Eligible, id: &BlobKey) -> anyhow::Result<Self::Blob>;

    /// The commit that was listed last is done with: no blob of it is asked for
    /// any more. What was held for it can go.
    fn done(&mut self) {}
}

// ------------------------------------------------------------------ counts

/// Why a commit was not prepared, or not with all of its indexes: what a counter
/// may say of it. **The names are these and no others**, whatever a store or a
/// repository has: the text that comes with a reason is for the log alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// [`Refusal::NotAnIndex`].
    NotAnIndex,
    /// [`Refusal::TextEncoding`].
    TextEncoding,
    /// [`Refusal::Stale`].
    Stale,
    /// An index, all of a commit's or what is made of them is over a limit.
    TooLarge,
    /// The files are not (yet) those that the manifest lists, or there is none.
    NotReady,
    /// The manifest breaks a rule.
    BadManifest,
    /// The store could not be read for this commit.
    Unreadable,
    /// A read took too long, or those before it are not back yet.
    TimedOut,
    /// There was no room for it above the floor.
    DiskFloor,
    /// It could not be written into the staging directory.
    NotStaged,
    /// The staging directory has its name in another letter case.
    NameTaken,
    /// The caller names it as [`Kept`].
    Unlisted,
    /// Anything else.
    Other,
}

impl Reason {
    /// Every one, in the order of the counters.
    pub const ALL: [Reason; 13] = [
        Reason::NotAnIndex,
        Reason::TextEncoding,
        Reason::Stale,
        Reason::TooLarge,
        Reason::NotReady,
        Reason::BadManifest,
        Reason::Unreadable,
        Reason::TimedOut,
        Reason::DiskFloor,
        Reason::NotStaged,
        Reason::NameTaken,
        Reason::Unlisted,
        Reason::Other,
    ];

    /// A fixed snake_case name.
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::NotAnIndex => "not_an_index",
            Reason::TextEncoding => "text_encoding",
            Reason::Stale => "stale",
            Reason::TooLarge => "too_large",
            Reason::NotReady => "not_ready",
            Reason::BadManifest => "bad_manifest",
            Reason::Unreadable => "unreadable",
            Reason::TimedOut => "timed_out",
            Reason::DiskFloor => "disk_floor",
            Reason::NotStaged => "not_staged",
            Reason::NameTaken => "name_taken",
            Reason::Unlisted => "unlisted",
            Reason::Other => "other",
        }
    }
}

impl From<Refusal> for Reason {
    fn from(why: Refusal) -> Reason {
        match why {
            Refusal::NotAnIndex => Reason::NotAnIndex,
            Refusal::TextEncoding => Reason::TextEncoding,
            Refusal::Stale => Reason::Stale,
            Refusal::TooLarge => Reason::TooLarge,
        }
    }
}

/// How an eligible commit stands. Each is in one state at most: the first of
/// these that is true of it. One of which the store has nothing is in none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommitState {
    /// The caller names it as [`Kept`]: it is not looked at.
    KeptUnlisted,
    /// A read of it took too long: it is not tried for some passes.
    SetAside,
    /// Nothing can be made of what the store has for it.
    Refused,
    /// It has a row.
    Served,
    /// The store has something for it that has no row yet: it is to be
    /// published, is not ready, cannot be read or has no room.
    Waiting,
}

impl CommitState {
    /// Every one, in the order of the counters.
    pub const ALL: [CommitState; 5] = [
        CommitState::Served,
        CommitState::Waiting,
        CommitState::Refused,
        CommitState::SetAside,
        CommitState::KeptUnlisted,
    ];

    /// A fixed snake_case name.
    pub fn as_str(self) -> &'static str {
        match self {
            CommitState::Served => "served",
            CommitState::Waiting => "waiting",
            CommitState::Refused => "refused",
            CommitState::SetAside => "set_aside",
            CommitState::KeptUnlisted => "kept_unlisted",
        }
    }
}

/// The reasons of a [`Refused`], each once.
fn reasons_of(why: &Refused) -> Vec<Reason> {
    let (is_too_large, indexes) = match why {
        Refused::Indexes(indexes) => (false, indexes),
        Refused::TooLarge(indexes) => (true, indexes),
    };
    let mut reasons = reasons_in(indexes);
    if is_too_large && !reasons.contains(&Reason::TooLarge) {
        reasons.push(Reason::TooLarge);
    }
    reasons
}

fn reasons_in(indexes: &[(String, Refusal)]) -> Vec<Reason> {
    let mut reasons = Vec::new();
    for reason in indexes.iter().map(|(_, why)| Reason::from(*why)) {
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    reasons
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    repo: String,
    commit: String,
    listing: [u8; 32],
}

// ------------------------------------------------------- reading the store

type Job = Box<dyn FnOnce() + Send>;
type Clock = Box<dyn Fn() -> Instant + Send>;

/// The thread that reads the store.
struct Reader {
    clock: Clock,
    /// Takes the reads; none when there is no thread, or none to be used.
    jobs: Option<(Sender<Job>, JoinHandle<()>)>,
    /// The threads whose read was given up, and what each reads.
    left: Vec<(Reads, JoinHandle<()>)>,
    /// Once it is set nothing is read or waited for any more.
    stop: Arc<AtomicBool>,
    /// Done before each read, on its thread (tests).
    #[cfg(feature = "test-seams")]
    before: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// What a read is of.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reads {
    /// The store itself.
    Store,
    Manifest,
    Index,
}

/// Why a read gave nothing.
enum NoRead {
    /// It was not done by its deadline, and is left behind on this thread.
    Late(ThreadId),
    /// It was not begun: those that were left behind are too many, or are of
    /// the store itself; or there is no thread for it, or it was to stop.
    Busy,
}

/// So many reads of commits may be left behind before no manifest is read; and
/// one fewer before no index is, so that manifests can still be.
const MOST_LEFT: usize = 3;

impl Reader {
    fn new() -> Reader {
        Reader {
            clock: Box::new(Instant::now),
            jobs: None,
            left: Vec::new(),
            stop: Arc::default(),
            #[cfg(feature = "test-seams")]
            before: None,
        }
    }

    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// What `read` gives, if it does within `wait`. **Every read of the store
    /// is made here.**
    fn read<T: Send + 'static>(
        &mut self,
        what: Reads,
        wait: Duration,
        read: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, NoRead> {
        self.left.retain(|(_, thread)| !thread.is_finished());
        let is_free = match what {
            Reads::Store => true,
            Reads::Manifest => self.left.len() < MOST_LEFT,
            Reads::Index => self.left.len() < MOST_LEFT - 1,
        };
        if self.is_stopped() || !is_free || self.left.iter().any(|(what, _)| *what == Reads::Store)
        {
            return Err(NoRead::Busy);
        }
        let deadline = (self.clock)() + wait;
        #[cfg(feature = "test-seams")]
        let before = self.before.clone();
        let (done, result) = mpsc::sync_channel(1);
        let job = Box::new(move || {
            #[cfg(feature = "test-seams")]
            if let Some(before) = before {
                before();
            }
            // No one waits any more, if it is late.
            let _ = done.send(read());
        });
        if self.jobs.is_none() {
            let (jobs, todo) = mpsc::channel::<Job>();
            let work = move || todo.into_iter().for_each(|job| job());
            let name = "scip-store".to_string();
            // Without a thread nothing can be read.
            let thread = thread::Builder::new().name(name).spawn(work);
            self.jobs = Some((jobs, thread.map_err(|_| NoRead::Busy)?));
        }
        let (jobs, _) = self.jobs.as_ref().ok_or(NoRead::Busy)?;
        let mut got = jobs.send(job).map_err(|_| RecvTimeoutError::Disconnected);
        loop {
            let next = got.and_then(|()| result.recv_timeout(TICK));
            // One that came after its deadline is late too.
            let is_late = (self.clock)() >= deadline;
            match next {
                Ok(value) if !is_late => return Ok(value),
                Err(RecvTimeoutError::Timeout) if !is_late && !self.is_stopped() => got = Ok(()),
                _ => break,
            }
        }
        // It ends once its read has come back, as no other will be sent.
        let (_, thread) = self.jobs.take().ok_or(NoRead::Busy)?;
        let id = thread.thread().id();
        self.left.push((what, thread));
        Err(NoRead::Late(id))
    }

    /// Whether the read that was left behind on this thread is still there.
    fn is_reading(&self, id: ThreadId) -> bool {
        let mut left = self.left.iter();
        left.any(|(_, thread)| thread.thread().id() == id && !thread.is_finished())
    }
}

/// Why the store says nothing now.
struct Down {
    why: String,
    /// It is there and has no repository.
    is_empty: bool,
}

impl Down {
    fn new(why: impl Into<String>) -> Down {
        Down {
            why: why.into(),
            is_empty: false,
        }
    }
}

impl From<NoRead> for Down {
    fn from(why: NoRead) -> Down {
        Down::new(match why {
            NoRead::Late(_) => TOO_LONG,
            NoRead::Busy => "reads that took too long are not back yet",
        })
    }
}

const TOO_LONG: &str = "a read took too long";

/// That there is a store with at least one repository's directory.
fn check_root(store: &DirStore) -> Result<(), Down> {
    let failed = |e: std::io::Error| Down::new(e.to_string());
    match fs::symlink_metadata(store.root().join(MARKER)) {
        Ok(about) if about.is_file() => {}
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(failed(e)),
        _ => return Err(Down::new("no store there")),
    }
    for entry in fs::read_dir(store.root()).map_err(failed)? {
        let kind = entry.and_then(|e| e.file_type()).map_err(failed)?;
        if kind.is_dir() {
            return Ok(());
        }
    }
    Err(Down {
        why: "it has no repositories".into(),
        is_empty: true,
    })
}

/// What one look at the store came to for a commit.
enum Seen {
    /// The store is there and has nothing of the commit: no directory, or one
    /// without a manifest, which is what the operator is told then.
    Absent(Option<(Reason, String)>),
    /// A manifest that lists no index.
    Empty,
    /// It was not to be found out, and why. It says nothing of what is served.
    NotKnown(Reason, String),
    Filed(Arc<scip_store::Commit>, Produced),
}

/// The last valid manifest of a commit that a pass has read.
struct Known {
    /// None when it lists no index.
    now: Option<Produced>,
    /// Nothing else was seen since, and all was staged by then: the store has
    /// it now.
    is_now: bool,
}

/// In how many passes running nothing was found of a commit that has a file.
struct Absent {
    passes: u32,
    /// The number of the last one.
    last: u64,
}

/// So many withdraw it.
const ABSENT_PASSES: u32 = 2;

/// A commit that a pass had to give up, as a read of it took too long.
struct Aside {
    /// The manifest whose index it was; none when it was the manifest.
    manifest: Option<[u8; 32]>,
    /// For how many passes it is not tried, and the number of the last.
    passes: u32,
    until: u64,
    /// Where the read was left behind.
    thread: ThreadId,
}

/// A commit is set aside for no more passes at once.
const MOST_ASIDE: u32 = 64;

/// What a file that is made from `filed` was made from. The manifest is hashed
/// by what it says and not by its bytes: written anew with the same meaning, it
/// is the same. No field is left out: another one makes a manifest a bad one, and
/// format, repository and commit are what was asked for.
fn produced(filed: &scip_store::Commit) -> Produced {
    let sizes: Vec<_> = filed.indexes().map(|i| i.bytes.to_le_bytes()).collect();
    let each = filed.indexes().zip(&sizes);
    let fields: Vec<&[u8]> = each
        .flat_map(|(i, size)| [i.name.as_bytes(), size, &i.sha256, i.root.as_bytes()])
        .collect();
    let manifest = hash_fields("lanternfish scip store manifest v1", &fields);
    Produced::new(manifest, filed.indexes().map(|i| (i.sha256, &*i.root)))
}

// -------------------------------------------------------------- disk space

type Free = Box<dyn Fn(&Path) -> Option<u64> + Send>;

/// The bytes that may still be written in the file system of `dir`; none when
/// it does not say.
fn free_bytes(dir: &Path) -> Option<u64> {
    let path = CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` ends in a NUL, and zeros are a `statvfs`, which the call
    // only writes to.
    #[allow(unsafe_code)]
    let about = unsafe {
        let mut about = std::mem::zeroed::<libc::statvfs>();
        if libc::statvfs(path.as_ptr(), &mut about) != 0 {
            return None;
        }
        about
    };
    // Their types differ from one system to another.
    #[allow(clippy::unnecessary_cast)]
    let (blocks, size) = (about.f_bavail as u64, about.f_frsize as u64);
    Some(blocks.saturating_mul(size))
}

// ---------------------------------------------------------------- the pass

/// The number of a request, of one [`StorePreparer`]. `Debug` does not show it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RequestId(u64);

impl fmt::Debug for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RequestId(..)")
    }
}

/// What is remembered of a request until its publish is told of.
struct Sent {
    id: RequestId,
    /// Its commits, in its order.
    asked: Vec<Key>,
    sweeps: bool,
}

/// Of so many requests, the last ones. A publish can overlap a pass, and most
/// that are older were dropped.
const MOST_SENT: usize = 4;

/// What a pass gives. `Debug` shows nothing of it.
#[must_use = "the request is to be published and the operator is to be told"]
pub struct Pass<'p> {
    /// For the next build or update. None when it could not be read what is
    /// served: nothing is to be published for this pass, and a publish without
    /// a request is no way out, as it has no rows at all.
    pub request: Option<Request<'p>>,
    /// Which request it is: to be handed back with what its publish came to
    /// ([`StorePreparer::after_publish`]).
    pub id: RequestId,
    /// For the operator's log.
    pub events: Vec<OperatorOnly>,
    /// Whether the store was there to the end; none when it was not looked at.
    pub store_up: Option<bool>,
    /// Why commits were not prepared: each reason of a commit once, and again
    /// only after a pass that did not come to it.
    pub refused: Vec<Reason>,
}

impl fmt::Debug for Pass<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pass").finish_non_exhaustive()
    }
}

/// Prepares what the store has for the served commits. There is one for a
/// [`Publisher`], and it lives as long: it knows what was staged. `Debug` shows
/// nothing of it.
pub struct StorePreparer<'p> {
    store: DirStore,
    publisher: &'p Publisher,
    /// What is to stay free, in bytes.
    floor: u64,
    free: Free,
    reader: Reader,
    binder: Preparer,
    /// The commits that `binder` may remember something of.
    bound: HashSet<(String, String)>,
    /// The files that were staged or asked for last, by commit. They are asked
    /// for again when the serving table does not have them, after a publish that
    /// failed or had to do without a table.
    held: HashMap<Key, Expected>,
    /// The files that were staged and are not wanted any more, each with the
    /// first request that gave it up. Every request does until the publish of
    /// one has removed them.
    unwanted: Vec<(RequestId, Expected)>,
    /// The last requests, in order.
    sent: VecDeque<Sent>,
    /// The commits to be prepared again whatever is recorded, in order.
    again: Vec<Key>,
    /// The commits whose file did not fit above the floor, each with the
    /// manifest's hash and the file's size. Only of the last pass's.
    too_big: HashMap<Key, ([u8; 32], u64)>,
    /// A request that sweeps was published.
    swept: bool,
    /// The number of this pass.
    number: u64,
    /// The commits with a file of which the store had nothing when they were
    /// last looked at. Only of those that the last pass was given.
    absent: HashMap<Key, Absent>,
    /// Those that are not tried for some passes, and those that were until they
    /// are prepared. Only of the last pass's.
    aside: HashMap<Key, Aside>,
    /// The commits of whose manifest nothing can be made, each with the
    /// manifest's hash and what the operator is told. Only of the last pass's.
    refused: HashMap<Key, ([u8; 32], Vec<Reason>, OperatorOnly)>,
    /// How the commits stand, by the last pass that gave a request and what
    /// became of that.
    states: HashMap<Key, CommitState>,
    /// The reasons that the last pass came to.
    counted: HashSet<(Key, Reason)>,
    /// What a look at a commit fails with (tests).
    #[cfg(feature = "test-seams")]
    failing: Option<Failing>,
}

#[cfg(feature = "test-seams")]
type Failing = Arc<dyn Fn(&str) -> Option<StoreError> + Send + Sync>;

impl fmt::Debug for StorePreparer<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorePreparer").finish_non_exhaustive()
    }
}

/// Why nothing more is staged in a pass.
#[derive(Clone, Copy)]
enum Stop {
    DiskFloor,
    /// Another has the staging directory, or it cannot be made.
    NoStaging,
    /// Links are off until the next start, which was told then.
    Off,
}

/// What one pass has come to so far.
#[derive(Default)]
struct Run<'p> {
    /// What the serving table has, and the record of its generation.
    recorded: HashMap<Key, Expected>,
    serving: Option<SnapshotRecord>,
    /// What the store said of the commits so far. Not of one that was not
    /// reached, or of which no valid manifest was read.
    known: HashMap<Key, Known>,
    /// What it has for the commits that are only kept.
    kept: Vec<(Key, Expected)>,
    /// The commits of which the operator was told why they are not known.
    not_known: HashSet<Key>,
    staged: HashMap<Key, Staged>,
    stager: Option<Stager<'p>>,
    stop: Option<Stop>,
    /// The commits that were not prepared because of that.
    left: Vec<LogLine>,
    /// The bytes of the indexes whose file did not fit, of those that this pass
    /// has prepared the least.
    unfit: Option<u64>,
    events: Vec<OperatorOnly>,
    /// Why commits were not prepared.
    reasons: HashSet<(Key, Reason)>,
}

impl Run<'_> {
    fn not_prepared(&mut self, of: &Eligible, reason: Reason, why: impl fmt::Display) {
        self.reasons.insert((of.key(), reason));
        let line = of.line(why);
        self.events
            .push(told_lines(LogKind::NotPrepared, vec![line]));
    }

    /// It was not prepared, as nothing more is staged.
    fn leave(&mut self, of: &Eligible, reason: Reason, why: &str) {
        self.reasons.insert((of.key(), reason));
        self.left.push(of.line(why));
    }

    fn count(&mut self, key: &Key, reasons: &[Reason]) {
        let each = reasons.iter().map(|reason| (key.clone(), *reason));
        self.reasons.extend(each);
    }
}

impl<'p> StorePreparer<'p> {
    /// Of the indexes in `store`, for the index directory of `publisher`, whose
    /// file system is to keep `floor` bytes free.
    pub fn new(store: DirStore, publisher: &'p Publisher, floor: u64) -> StorePreparer<'p> {
        StorePreparer {
            store,
            publisher,
            floor,
            free: Box::new(free_bytes),
            reader: Reader::new(),
            binder: Preparer::new(),
            bound: HashSet::new(),
            held: HashMap::new(),
            unwanted: Vec::new(),
            sent: VecDeque::new(),
            again: Vec::new(),
            too_big: HashMap::new(),
            swept: false,
            number: 0,
            absent: HashMap::new(),
            aside: HashMap::new(),
            refused: HashMap::new(),
            states: HashMap::new(),
            counted: HashSet::new(),
            #[cfg(feature = "test-seams")]
            failing: None,
        }
    }

    /// From the next pass on, keep `floor` bytes free.
    pub fn set_floor(&mut self, floor: u64) {
        self.floor = floor;
    }

    /// Where `failing` gives an error for a commit id, that is what a look at
    /// the commit comes to (tests).
    #[cfg(feature = "test-seams")]
    pub fn set_failing_for_test(
        &mut self,
        failing: impl Fn(&str) -> Option<StoreError> + Send + Sync + 'static,
    ) {
        self.failing = Some(Arc::new(failing));
    }

    /// With `free` in the place of the file system's word (tests).
    #[cfg(feature = "test-seams")]
    pub fn set_free_for_test(&mut self, free: impl Fn(&Path) -> Option<u64> + Send + 'static) {
        self.free = Box::new(free);
    }

    /// With another clock, and `before` done on the reading thread before each
    /// read of the store (tests).
    #[cfg(feature = "test-seams")]
    pub fn set_reading_for_test(
        &mut self,
        clock: impl Fn() -> Instant + Send + 'static,
        before: impl Fn() + Send + Sync + 'static,
    ) {
        self.reader.clock = Box::new(clock);
        self.reader.before = Some(Arc::new(before));
    }

    /// With other limits of a preparation than production's (tests).
    #[cfg(feature = "test-seams")]
    pub fn set_limits_for_test(&mut self, limits: super::Limits) {
        self.binder = Preparer::with_limits(limits);
    }

    /// Once `stop` is set, a pass ends at its next read of the store, or while it
    /// waits for one. What it has staged stays, and its request is to be dropped.
    /// Decoding one index is not interrupted.
    pub fn stop_when(&mut self, stop: Arc<AtomicBool>) {
        self.reader.stop = stop;
    }

    /// Take what the publish of the request `id` came to: the commits that it
    /// names to be staged again are prepared again, first, in the next pass.
    /// Those that lost their row and are not named are asked for again by
    /// themselves. It is of the commits of that request, also when another pass
    /// has made one since. Once for each publish, and not for one that failed.
    pub fn after_publish(&mut self, id: RequestId, published: &Published) {
        // One that is not known any more says nothing: a file that is gone is
        // found to be so by the next publish too.
        let Some(at) = self.sent.iter().position(|sent| sent.id == id) else {
            return;
        };
        let Some(sent) = self.sent.remove(at) else {
            return;
        };
        // Nothing of the request was done.
        if published.is_refused {
            return;
        }
        // What it has published, whatever is to be repaired.
        for key in &sent.asked {
            let now = published.has_row(&binding(&key.repo, &key.commit, &key.listing));
            match self.states.get_mut(key) {
                Some(state @ CommitState::Waiting) if now => *state = CommitState::Served,
                Some(state @ CommitState::Served) if !now => *state = CommitState::Waiting,
                _ => {}
            }
        }
        self.swept |= sent.sweeps;
        if published.is_cleared {
            // One that was given up since may have been staged since.
            self.unwanted.retain(|(first, _)| first.0 > id.0);
        }
        let Some(repair) = &published.repair else {
            return;
        };
        for n in repair.stage_again() {
            if let Some(key) = sent.asked.get(*n)
                && !self.again.contains(key)
            {
                self.again.push(key.clone());
            }
        }
    }

    /// How many commits are in each state, by the last pass that gave a request
    /// and by what [became](Self::after_publish) of that, in the order of
    /// [`CommitState::ALL`].
    pub fn states(&self) -> [u64; CommitState::ALL.len()] {
        CommitState::ALL.map(|state| self.states.values().filter(|s| **s == state).count() as u64)
    }

    /// Prepare and stage what the store has for the `eligible` commits, and
    /// make the request of the next publish. It never fails: what went wrong is
    /// in [`Pass::events`].
    pub fn pass<S: Served>(&mut self, eligible: &[Eligible], served: &mut S) -> Pass<'p> {
        self.pass_keeping(eligible, &[], served)
    }

    /// As [`pass`](Self::pass), and the `kept` commits, none of which is among the
    /// `eligible` ones, keep the rows that they have.
    pub fn pass_keeping<S: Served>(
        &mut self,
        eligible: &[Eligible],
        kept: &[Kept],
        served: &mut S,
    ) -> Pass<'p> {
        let mut keys = HashSet::new();
        let mut commits: Vec<(Key, &Eligible)> = eligible.iter().map(|e| (e.key(), e)).collect();
        commits.retain(|(key, _)| keys.insert(key.clone()));
        self.forget(&commits);
        self.number += 1;
        let id = RequestId(self.number);
        let mut run = Run::default();
        for Kept { of, why } in kept {
            run.not_prepared(of, Reason::Unlisted, why);
        }
        if let Err(why) = self.record(&commits, kept, &mut run) {
            return self.without_request(id, &why, None, run);
        }

        let done = self.prepare(&commits, served, &mut run);
        let done = done.and_then(|()| self.look_again(&commits, &mut run));
        // Whoever publishes needs it from here on.
        run.stager = None;
        if !run.left.is_empty() {
            let left = std::mem::take(&mut run.left);
            run.events.push(told_lines(LogKind::NotPrepared, left));
        }
        if let Err(Down { is_empty: true, .. }) = done {
            // What was not found is gone with all the rest.
            self.absent.retain(|_, absent| {
                absent.passes -= u32::from(absent.last == self.number);
                absent.passes > 0
            });
        }
        // A row that a publish has added meanwhile is served too.
        let is_replaced = read_record(self.publisher.dir()).map_or(true, |rec| rec != run.serving);
        if is_replaced && let Err(why) = self.record(&commits, kept, &mut run) {
            return self.without_request(id, &why, Some(done.is_ok()), run);
        }
        // Short of room only, it has looked at every commit all the same, and
        // leftovers may be what fills the disk.
        let is_whole = done.is_ok() && matches!(run.stop, None | Some(Stop::DiskFloor));
        let sweeps = is_whole && !self.swept;
        self.states = self.stand(&commits, kept, &run);
        let (mut request, asked) = self.ask(&commits, id, &mut run);
        if sweeps {
            request = request.sweep_leftovers();
        }
        // A store that has nothing yet, and nothing is served: in order.
        let down = done
            .err()
            .filter(|down| !down.is_empty || !asked.is_empty());
        let store_up = Some(down.is_none());
        if let Some(down) = down {
            let why = format!("store_unavailable: {}", down.why);
            run.events.push(told(LogKind::StoreUnavailable, why));
        }
        self.sent.push_back(Sent { id, asked, sweeps });
        if self.sent.len() > MOST_SENT {
            self.sent.pop_front();
        }
        Pass {
            request: Some(request),
            id,
            refused: self.newly_refused(&mut run, store_up),
            events: run.events,
            store_up,
        }
    }

    /// The reasons that the pass before did not come to. After one that did not
    /// see every commit those of before are remembered too.
    fn newly_refused(&mut self, run: &mut Run<'p>, store_up: Option<bool>) -> Vec<Reason> {
        let now = std::mem::take(&mut run.reasons);
        let new = now.difference(&self.counted).map(|(_, reason)| *reason);
        let new = new.collect();
        if store_up != Some(true) {
            self.counted.extend(now);
        } else {
            self.counted = now;
        }
        new
    }

    /// How each commit stands, before what the pass asks for is published.
    fn stand(
        &self,
        commits: &[(Key, &Eligible)],
        kept: &[Kept],
        run: &Run<'p>,
    ) -> HashMap<Key, CommitState> {
        let kept = kept.iter().map(|k| (k.of.key(), CommitState::KeptUnlisted));
        let each = commits.iter().filter_map(|(key, _)| {
            let known = run.known.get(key);
            let now = known.and_then(|k| k.now.as_ref());
            let is_of_now = |manifest: &[u8; 32]| now.is_none_or(|now| now.manifest() == manifest);
            let is_withdrawn = known.is_some_and(|k| k.now.is_none())
                || self
                    .absent
                    .get(key)
                    .is_some_and(|a| a.passes >= ABSENT_PASSES);
            let recorded = run.recorded.get(key);
            let has_row = recorded.is_some_and(|e| now.is_none_or(|now| e.is_made_from(now)));
            let state = if is_withdrawn {
                return None;
            } else if self.aside.get(key).is_some_and(|a| self.is_aside(a)) {
                CommitState::SetAside
            } else if self.refused.get(key).is_some_and(|(of, ..)| is_of_now(of)) {
                CommitState::Refused
            } else if has_row {
                CommitState::Served
            } else if now.is_some()
                || run.not_known.contains(key)
                || run.staged.contains_key(key)
                || self.held.contains_key(key)
            {
                CommitState::Waiting
            } else {
                return None;
            };
            Some((key.clone(), state))
        });
        each.chain(kept).collect()
    }

    /// The pass whose request cannot be made: it is not known what is served.
    /// What was staged is for a later one.
    fn without_request(
        &mut self,
        id: RequestId,
        why: &str,
        store_up: Option<bool>,
        mut run: Run<'p>,
    ) -> Pass<'p> {
        for (key, staged) in run.staged.drain() {
            if let Some(old) = self.held.insert(key, staged.expected()) {
                self.unwanted.push((id, old));
            }
        }
        let event = told(LogKind::TableUnreadable, format!("table_unreadable: {why}"));
        run.events.push(event);
        Pass {
            request: None,
            id,
            refused: self.newly_refused(&mut run, store_up),
            events: run.events,
            store_up,
        }
    }

    /// Nothing is remembered of an index whose commit is not served any more.
    fn forget(&mut self, commits: &[(Key, &Eligible)]) {
        let served: HashSet<(&str, &str)> = commits
            .iter()
            .map(|(key, _)| (&*key.repo, &*key.commit))
            .collect();
        let binder = &mut self.binder;
        self.bound.retain(|(repo, commit)| {
            let is_served = served.contains(&(repo, commit));
            if !is_served {
                binder.forget(repo, commit);
            }
            is_served
        });
        let served: HashSet<&Key> = commits.iter().map(|(key, _)| key).collect();
        self.again.retain(|key| served.contains(key));
        self.absent.retain(|key, _| served.contains(key));
        self.aside.retain(|key, _| served.contains(key));
        self.refused.retain(|key, _| served.contains(key));
        self.too_big.retain(|key, _| served.contains(key));
    }

    /// Take what the serving table has for the commits. An error is why that is
    /// not known: a request without it would drop what is served.
    fn record(
        &self,
        commits: &[(Key, &Eligible)],
        kept: &[Kept],
        run: &mut Run<'p>,
    ) -> Result<(), String> {
        let dir = self.publisher.dir();
        let current = || read_record(dir).map_err(|e| format!("{e:#}"));
        let mut rec = current()?;
        for _ in 0..READS_OF_THE_TABLE {
            run.recorded.clear();
            run.kept.clear();
            run.serving = rec.clone();
            // Nothing was published yet.
            let Some(of) = &rec else { return Ok(()) };
            let taken = Recorded::serving(dir, of).and_then(|recorded| {
                let row = |key: &Key| {
                    Expected::recorded_of(&recorded, &key.repo, &key.commit, &key.listing)
                };
                for (key, _) in commits {
                    if let Some(expected) = row(key)? {
                        run.recorded.insert(key.clone(), expected);
                    }
                }
                for key in kept.iter().map(|kept| kept.of.key()) {
                    if let Some(expected) = row(&key)? {
                        run.kept.push((key, expected));
                    }
                }
                Ok(())
            });
            let Err(why) = taken else { return Ok(()) };
            // A publish may have replaced it, and its files are gone.
            let now = current()?;
            if now != rec {
                rec = now;
                continue;
            }
            let is_unread = why.is_unread();
            let why = why.for_log();
            if is_unread {
                run.recorded.clear();
                return Err(why.text().to_string());
            }
            // That there is no table is in order.
            if why.kind != LogKind::NoTable {
                run.events.push(told(why.kind, why.text()));
            }
            return Ok(());
        }
        Err("it was replaced each time that it was read".into())
    }

    /// Stage each commit whose file is not of what the store has. An error ends
    /// the pass.
    fn prepare<S: Served>(
        &mut self,
        commits: &[(Key, &Eligible)],
        served: &mut S,
        run: &mut Run<'p>,
    ) -> Result<(), Down> {
        self.check_root()?;
        let mut first = Vec::new();
        let mut by_repo: BTreeMap<&str, VecDeque<_>> = BTreeMap::new();
        for (key, of) in commits {
            if let Some(n) = self.again.iter().position(|k| k == key) {
                first.push((n, key, *of));
            } else {
                by_repo.entry(&key.repo).or_default().push_back((key, *of));
            }
        }
        first.sort_unstable_by_key(|(n, ..)| *n);
        for (_, key, of) in first {
            self.prepare_changed(key, of, served, run)?;
        }
        while !by_repo.is_empty() {
            for left in by_repo.values_mut() {
                // Up to one that is prepared: what is unchanged takes no turn.
                while let Some((key, of)) = left.pop_front() {
                    if self.prepare_changed(key, of, served, run)? {
                        break;
                    }
                }
            }
            by_repo.retain(|_, left| !left.is_empty());
        }
        Ok(())
    }

    /// Prepare the commit if its file is not of what the store has. Whether it
    /// is not.
    fn prepare_changed<S: Served>(
        &mut self,
        key: &Key,
        of: &Eligible,
        served: &mut S,
        run: &mut Run<'p>,
    ) -> Result<bool, Down> {
        let Some((filed, now)) = self.observe(key, of, false, run)? else {
            return Ok(false);
        };
        let is_current = |e: Option<&Expected>| e.is_some_and(|e| e.is_made_from(&now));
        let has_file = is_current(run.recorded.get(key)) || is_current(self.held.get(key));
        if has_file && !self.again.contains(key) {
            return Ok(false);
        }
        // Another try could do no better.
        if let Some((manifest, reasons, why)) = self.refused.get(key)
            && manifest == now.manifest()
        {
            run.count(key, reasons);
            run.events.push(why.clone());
            self.again.retain(|k| k != key);
            return Ok(false);
        }
        if let Some(aside) = self.aside.get(key).filter(|a| a.manifest.is_some()) {
            if aside.manifest.as_ref() != Some(now.manifest()) {
                self.aside.remove(key);
            } else if self.is_aside(aside) {
                run.not_prepared(of, Reason::TimedOut, self.said_aside(key));
                return Ok(false);
            }
        }
        let is_done = self.prepare_one(key, of, &filed, now, served, run);
        served.done();
        if is_done? {
            self.again.retain(|k| k != key);
            self.aside.remove(key);
        }
        Ok(true)
    }

    /// A read of the commit was late: of an index of `manifest`, or of the
    /// manifest itself. It is not tried in the next passes, twice as many as
    /// the last time.
    fn set_aside(&mut self, key: &Key, manifest: Option<[u8; 32]>, thread: ThreadId) {
        let before = self.aside.get(key).map_or(0, |aside| aside.passes);
        let passes = (before * 2).clamp(1, MOST_ASIDE);
        let aside = Aside {
            manifest,
            passes,
            until: self.number + u64::from(passes),
            thread,
        };
        self.aside.insert(key.clone(), aside);
    }

    /// Whether it is not to be tried now. Not while its read is still there
    /// either: another would hang beside it.
    fn is_aside(&self, aside: &Aside) -> bool {
        self.number <= aside.until || self.reader.is_reading(aside.thread)
    }

    fn said_aside(&self, key: &Key) -> String {
        let passes = self.aside.get(key).map_or(0, |aside| aside.passes);
        format!("{TOO_LONG}: set aside, passes: {passes}")
    }

    /// Prepare one commit from `filed` and stage it. Whether that is done with:
    /// another try could do no better until the store changes.
    fn prepare_one<S: Served>(
        &mut self,
        key: &Key,
        of: &Eligible,
        filed: &Arc<scip_store::Commit>,
        now: Produced,
        served: &mut S,
        run: &mut Run<'p>,
    ) -> Result<bool, Down> {
        if run.stop.is_none() && run.stager.is_none() {
            let (stager, event) = self.publisher.stager();
            if stager.is_none() {
                run.stop = Some(match event {
                    Some(_) => Stop::NoStaging,
                    None => Stop::Off,
                });
            }
            run.stager = stager;
            run.events.extend(event);
        }
        // Not read when nothing at all would fit.
        let (floor, dir) = (self.floor, self.publisher.dir());
        if run.stop.is_none() && (self.free)(dir).is_none_or(|free| free <= floor) {
            run.stop = Some(Stop::DiskFloor);
        }
        match run.stop {
            Some(Stop::DiskFloor) => run.leave(of, Reason::DiskFloor, "disk_floor"),
            Some(Stop::NoStaging) => run.leave(of, Reason::NotStaged, "nothing can be staged"),
            Some(Stop::Off) | None => {}
        }
        let free = &self.free;
        let has_room = |size: u64| free(dir).is_some_and(|free| free >= floor.saturating_add(size));
        let manifest = *now.manifest();
        let bytes = filed
            .indexes()
            .fold(0u64, |sum, i| sum.saturating_add(i.bytes));
        if run.stop.is_none() {
            let known = self.too_big.get(key).filter(|(of, _)| *of == manifest);
            let is_left = match known {
                Some((_, size)) => !has_room(*size),
                // How large the file will be is not known before it is made.
                None => run.unfit.is_some_and(|unfit| bytes >= unfit),
            };
            if is_left {
                run.leave(of, Reason::DiskFloor, "disk_floor");
                return Ok(false);
            }
        }
        let Some(stager) = run.stager.as_ref().filter(|_| run.stop.is_none()) else {
            return Ok(false);
        };

        let listing = match served.listing(of) {
            Ok(listing) if *listing.identity() == of.listing => listing,
            Ok(_) => {
                run.not_prepared(of, Reason::Other, "another listing than was said");
                return Ok(false);
            }
            Err(e) => {
                run.not_prepared(of, Reason::Other, format!("its listing: {e:#}"));
                return Ok(false);
            }
        };
        let view = View::new(&of.repo, &of.commit, &listing);
        self.bound.insert((of.repo.clone(), of.commit.clone()));
        let (reader, mut late) = (&mut self.reader, None);
        let mut read_index = |index: &scip_store::ListedIndex| {
            #[cfg(feature = "test-seams")]
            INDEXES_READ.with(|n| n.set(n.get() + 1));
            let (filed, name) = (filed.clone(), index.name.clone());
            let mib = u32::try_from(index.bytes >> 20).unwrap_or(u32::MAX);
            let wait = WAIT + WAIT_PER_MIB.saturating_mul(mib);
            reader
                .read(Reads::Index, wait, move || filed.read(&name))
                .unwrap_or_else(|e| {
                    late = Some(e);
                    Err(StoreError::Unavailable)
                })
        };
        let read_blob = |id: &BlobKey| served.blob(of, id);
        let made = self
            .binder
            .prepare_filed(filed, view, &mut read_index, read_blob);
        match late {
            Some(NoRead::Late(thread)) => {
                self.set_aside(key, Some(*now.manifest()), thread);
                run.not_prepared(of, Reason::TimedOut, self.said_aside(key));
                return Ok(false);
            }
            Some(busy) => {
                run.not_prepared(of, Reason::TimedOut, Down::from(busy).why);
                return Ok(false);
            }
            None => {}
        }
        let prepared = match made {
            Ok((Outcome::Prepared(prepared), _)) => prepared,
            Ok((Outcome::Refused(why), _)) => {
                let (Refused::Indexes(indexes) | Refused::TooLarge(indexes)) = &why;
                let line = of.line_of(refused(&why), indexes);
                let told = told_lines(LogKind::NotPrepared, vec![line]);
                let reasons = reasons_of(&why);
                run.events.push(told.clone());
                run.count(key, &reasons);
                self.refused
                    .insert(key.clone(), (*now.manifest(), reasons, told));
                return Ok(true);
            }
            Ok((Outcome::Waiting(why), _)) => {
                run.not_prepared(of, waits(&why), format!("waiting: {why:?}"));
                return Ok(false);
            }
            Ok((Outcome::None, _)) => return Ok(true),
            Err(PrepareError::Store(why)) => {
                self.check_root()?;
                run.not_prepared(of, Reason::Unreadable, format!("an index: {why:?}"));
                return Ok(false);
            }
            Err(PrepareError::Blob(e)) => {
                run.not_prepared(of, Reason::Other, format!("a listed blob: {e:#}"));
                return Ok(false);
            }
        };
        if !prepared.refused().is_empty() {
            let refused = prepared.refused();
            let reasons = reasons_in(refused).into_iter();
            run.reasons.extend(reasons.map(|r| (key.clone(), r)));
            let line = of.line_of(format!("without {}", named(refused)), refused);
            run.events
                .push(told_lines(LogKind::NotPrepared, vec![line]));
        }
        let mut size = 0;
        let mut has_room = |needed: u64| {
            size = needed;
            has_room(needed)
        };
        match stager.stage(&prepared, now, &mut has_room) {
            Ok(staged) => {
                self.too_big.remove(key);
                run.events.push(staged.written());
                run.staged.insert(key.clone(), staged);
                Ok(true)
            }
            Err(StageError::NoRoom) => {
                run.leave(of, Reason::DiskFloor, "disk_floor");
                run.unfit = Some(bytes);
                self.too_big.insert(key.clone(), (manifest, size));
                Ok(false)
            }
            Err(StageError::TooLarge(event)) => {
                run.events.push(event.clone());
                run.count(key, &[Reason::TooLarge]);
                self.refused
                    .insert(key.clone(), (manifest, vec![Reason::TooLarge], event));
                Ok(true)
            }
            // Until the other file is gone, which no manifest tells.
            Err(StageError::NameTaken(event)) => {
                run.count(key, &[Reason::NameTaken]);
                run.events.push(event);
                Ok(false)
            }
            Err(StageError::Write(event)) => {
                run.count(key, &[Reason::NotStaged]);
                run.events.push(event);
                Ok(false)
            }
            Err(StageError::Off) => {
                run.stop = Some(Stop::Off);
                Ok(false)
            }
        }
    }

    fn check_root(&mut self) -> Result<(), Down> {
        let store = self.store.clone();
        let read = move || check_root(&store);
        self.reader.read(Reads::Store, WAIT, read)?
    }

    /// What the store has for `of` at this moment.
    fn look(&mut self, key: &Key, of: &Eligible) -> Result<Seen, Down> {
        let store = self.store.clone();
        let (repo, commit) = (of.repo.clone(), of.commit.clone());
        #[cfg(feature = "test-seams")]
        let failing = self.failing.clone();
        let found = self.reader.read(Reads::Manifest, WAIT, move || {
            #[cfg(feature = "test-seams")]
            if let Some(e) = failing.and_then(|failing| failing(&commit)) {
                return Err(e);
            }
            store.commit(&repo, &commit)
        });
        let found = match found {
            Ok(found) => found,
            Err(NoRead::Late(thread)) => {
                self.set_aside(key, None, thread);
                // Of the commit, if the store itself can be read.
                self.check_root()?;
                return Ok(Seen::NotKnown(Reason::TimedOut, self.said_aside(key)));
            }
            Err(busy) => return Err(busy.into()),
        };
        let (reason, why) = match found {
            Ok(Found::Ready(filed)) if filed.indexes().next().is_some() => {
                let now = produced(&filed);
                return Ok(Seen::Filed(Arc::new(filed), now));
            }
            Ok(Found::Ready(_)) => return Ok(Seen::Empty),
            Ok(Found::None) => return Ok(Seen::Absent(None)),
            Ok(Found::Waiting(why)) => {
                let said = (waits(&why), format!("waiting: {why:?}"));
                // Each is named: whether it withdraws a row is to be decided.
                match why {
                    Wait::NoManifest => return Ok(Seen::Absent(Some(said))),
                    Wait::BadManifest(_)
                    | Wait::NotWhole
                    | Wait::Unlisted
                    | Wait::TooManyEntries => said,
                }
            }
            Err(StoreError::Unavailable) => return Err(Down::new("no store there")),
            Err(StoreError::Io(why)) => {
                // Of the commit, if the store itself can be read.
                self.check_root()?;
                (Reason::Unreadable, format!("cannot be read: {why}"))
            }
            Err(why) => (Reason::Other, format!("no store can have it: {why:?}")),
        };
        Ok(Seen::NotKnown(reason, why))
    }

    /// Look at the commit and keep what that says. What it gives is there when
    /// the commit has an index. `all_staged`: nothing is prepared after it.
    fn observe(
        &mut self,
        key: &Key,
        of: &Eligible,
        all_staged: bool,
        run: &mut Run<'p>,
    ) -> Result<Option<(Arc<scip_store::Commit>, Produced)>, Down> {
        // Its manifest is not read either, if that was what took too long.
        let mut aside = self.aside.get(key).filter(|a| a.manifest.is_none());
        if aside.take_if(|aside| self.is_aside(aside)).is_some() {
            if let Some(known) = run.known.get_mut(key) {
                known.is_now = false;
            }
            if run.not_known.insert(key.clone()) {
                run.not_prepared(of, Reason::TimedOut, self.said_aside(key));
            }
            return Ok(None);
        }
        let seen = self.look(key, of)?;
        if !matches!(seen, Seen::Absent(_)) {
            self.absent.remove(key);
        }
        let (now, filed) = match seen {
            Seen::Filed(filed, now) => (Some(now.clone()), Some((filed, now))),
            Seen::Empty => (None, None),
            Seen::Absent(_) | Seen::NotKnown(..) => {
                if let Some(known) = run.known.get_mut(key) {
                    known.is_now = false;
                }
                if matches!(seen, Seen::Absent(_)) {
                    self.count_absent(key, run);
                }
                if let Seen::Absent(Some((reason, why))) | Seen::NotKnown(reason, why) = seen
                    && run.not_known.insert(key.clone())
                {
                    run.not_prepared(of, reason, why);
                }
                return Ok(None);
            }
        };
        let is_now = all_staged;
        run.known.insert(key.clone(), Known { now, is_now });
        Ok(filed)
    }

    /// Nothing was found of the commit: once for each pass.
    fn count_absent(&mut self, key: &Key, run: &Run<'p>) {
        let has_file = run.recorded.contains_key(key)
            || run.staged.contains_key(key)
            || self.held.contains_key(key);
        if !has_file {
            return;
        }
        let absent = self
            .absent
            .entry(key.clone())
            .or_insert(Absent { passes: 0, last: 0 });
        if absent.last != self.number {
            absent.last = self.number;
            absent.passes = absent.passes.saturating_add(1);
        }
    }

    /// See what the store has for each commit now that all is staged.
    fn look_again(&mut self, commits: &[(Key, &Eligible)], run: &mut Run<'p>) -> Result<(), Down> {
        for (key, of) in commits {
            self.observe(key, of, true, run)?;
        }
        // It may have been emptied since the pass began.
        self.check_root()
    }

    /// The request for what the pass has established. The rows of what it has
    /// not are carried over. The second is its commits, in its order.
    fn ask(
        &mut self,
        commits: &[(Key, &Eligible)],
        id: RequestId,
        run: &mut Run<'p>,
    ) -> (Request<'p>, Vec<Key>) {
        let mut request = self.publisher.request();
        let mut asked = Vec::new();
        let mut before = std::mem::take(&mut self.held);
        // What the table has and is not to have, and the names of the files that
        // are held for a later request.
        let (mut old, mut resting) = (Vec::new(), HashSet::new());
        for (key, _) in commits {
            let known = run.known.get(key);
            let absent = self.absent.get(key);
            let is_withdrawn = known.is_some_and(|k| k.now.is_none())
                || absent.is_some_and(|a| a.passes >= ABSENT_PASSES);
            let staged = run.staged.remove(key);
            let recorded = run.recorded.remove(key);
            let held = before.remove(key);
            // A publish did not find it, or found it bad.
            let is_lost = self.again.contains(key);
            if is_withdrawn {
                self.again.retain(|k| k != key);
            }
            let fresh = staged.as_ref().map(Staged::expected);
            let now = known.and_then(|k| k.now.as_ref());
            if let Some(now) = now.filter(|_| known.is_some_and(|k| k.is_now)) {
                let is_current = |e: &Expected| e.is_made_from(now);
                let has_fresh = fresh.as_ref().is_some_and(is_current);
                let mut wanted = None;
                let files = [(fresh, true), (recorded, true), (held, !is_lost)];
                for (n, (expected, is_usable)) in files.into_iter().enumerate() {
                    let Some(expected) = expected else { continue };
                    if wanted.is_none() && is_usable && is_current(&expected) {
                        wanted = Some(expected);
                    } else if n == 1 {
                        // The table says it again if this is not published.
                        old.push(expected);
                    } else if wanted.as_ref() != Some(&expected) {
                        self.unwanted.push((id, expected));
                    }
                }
                if let Some(expected) = wanted {
                    self.aside.remove(key);
                    request = match staged.filter(|_| has_fresh) {
                        Some(staged) => request.staged(staged, now),
                        None => request.again(&expected, now),
                    };
                    // What is staged of it is done with once the table names the
                    // file, also where the base has it and nothing is linked.
                    request = request.give_up(&expected);
                    asked.push(key.clone());
                    self.held.insert(key.clone(), expected);
                }
                continue;
            }
            // A file goes when a valid manifest was read that it is not of. No
            // other is asked for but what is served: the store did not say that
            // it still has what the file was made from.
            let is_usable =
                |e: &Expected| !is_withdrawn && now.is_none_or(|now| e.is_made_from(now));
            let mut kept = None;
            match recorded {
                Some(expected) if is_usable(&expected) => {
                    request = request.keep(&expected);
                    asked.push(key.clone());
                    kept = Some(expected);
                }
                expected => old.extend(expected),
            }
            let mut rest = None;
            for expected in [fresh, held].into_iter().flatten() {
                if rest.is_none() && is_usable(&expected) {
                    rest = Some(expected);
                } else if rest.as_ref() != Some(&expected) {
                    self.unwanted.push((id, expected));
                }
            }
            if let Some(rest) = rest.as_ref().filter(|rest| kept.as_ref() != Some(rest)) {
                resting.extend(rest.file_names());
            }
            if let Some(expected) = rest.or(kept) {
                self.held.insert(key.clone(), expected);
            }
        }
        for (key, expected) in run.kept.drain(..) {
            request = request.keep(&expected);
            asked.push(key);
        }
        // Those of commits that are not served any more.
        let not_served = before.into_values();
        self.unwanted.extend(not_served.map(|e| (id, e)));
        let is_resting = |e: &Expected| e.file_names().any(|name| resting.contains(&name));
        self.unwanted.retain(|(_, e)| !is_resting(e));
        for expected in old.iter().filter(|e| !is_resting(e)) {
            request = request.give_up(expected);
        }
        for (_, expected) in &self.unwanted {
            request = request.give_up(expected);
        }
        (request, asked)
    }
}

fn named(indexes: &[(String, Refusal)]) -> String {
    let each = indexes
        .iter()
        .map(|(name, why)| format!("{name:?}: {why:?}"));
    each.collect::<Vec<_>>().join(", ")
}

fn waits(why: &Wait) -> Reason {
    match why {
        Wait::BadManifest(_) => Reason::BadManifest,
        Wait::NoManifest | Wait::NotWhole | Wait::Unlisted | Wait::TooManyEntries => {
            Reason::NotReady
        }
    }
}

fn refused(why: &Refused) -> String {
    match why {
        Refused::Indexes(indexes) => format!("refused: {}", named(indexes)),
        Refused::TooLarge(indexes) if indexes.is_empty() => "refused: TooLarge".into(),
        Refused::TooLarge(indexes) => format!("refused: TooLarge, {}", named(indexes)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_is_of_a_directory_that_is_there() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_bytes(dir.path()).is_some_and(|free| free > 0));
        assert_eq!(free_bytes(&dir.path().join("none")), None);
    }
}

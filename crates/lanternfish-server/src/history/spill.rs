//! Byte and chain reservations for private history enumerations. Files are
//! anonymous while in use, so closing the last reader or exiting the process
//! releases their storage, including after an unclean shutdown.
use crate::error::ToolError;
use crate::principal::PrincipalId;
use lanternfish_core::git::history::{
    Enumeration, HistoryWalker, LineWalk, Reachable,
    spill::{SpillArchive, SpilledLines, SpilledRun, TimedOid, spill_bytes},
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{DirBuilder, File};
use std::io;
use std::ops::Range;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Defaults from history design §3.3.
pub const MAX_BYTES: u64 = 2 << 30;
/// Maximum simultaneous chains across principals on this server.
pub const MAX_CHAINS: u32 = 64;

#[derive(Debug, Default)]
struct Usage {
    bytes: u64,
    chains: u32,
    users: HashMap<PrincipalId, u32>,
}

#[derive(Debug, Default)]
pub(crate) struct Pool(Mutex<Usage>);

#[derive(Debug)]
struct Reservation {
    pool: Arc<Pool>,
    user: PrincipalId,
    bytes: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut usage = self.pool.0.lock().unwrap_or_else(|e| e.into_inner());
        usage.bytes -= self.bytes;
        usage.chains -= 1;
        if let Some(count) = usage.users.get_mut(&self.user) {
            *count -= 1;
            if *count == 0 {
                usage.users.remove(&self.user);
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct StoredRun<R = SpilledRun> {
    pub run: R,
    // Fields drop in order: retire the file before returning its quota.
    _reservation: Reservation,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Refusal {
    Busy,
    Principal,
    ResponseBytes,
}

impl Refusal {
    pub fn hint(self) -> &'static str {
        match self {
            Self::ResponseBytes => {
                "history results and per-repository coverage exceed the response byte budget; narrow the repository scope"
            }
            Self::Busy => {
                "the server is busy with history searches; name repos or a before:/after: window to narrow"
            }
            Self::Principal => {
                "two history searches are already open; continue an existing search or wait for cursor_max_age_idle"
            }
        }
    }
}

const FILE_PREFIX: &str = "lf-history-";

pub(super) fn check_directory(dir: &Path) -> io::Result<()> {
    let metadata = dir.symlink_metadata()?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("history spill directory must be private"));
    }
    Ok(())
}

/// Recover a name left by a process that exited between creation and unlink.
/// Active spills already have zero links. Never traverse a link or a subdirectory.
pub(crate) fn clean_at_start(dir: &Path) -> io::Result<()> {
    match check_directory(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    for item in std::fs::read_dir(dir)? {
        let entry = item?;
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        let owned = name
            .strip_prefix(FILE_PREFIX.as_bytes())
            .or_else(|| name.strip_prefix(b".tmp"))
            .is_some_and(|suffix| {
                suffix.len() == 6 && suffix.iter().all(u8::is_ascii_alphanumeric)
            });
        if owned && entry.file_type()?.is_file() {
            match std::fs::remove_file(entry.path()) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                other => other?,
            }
        }
    }
    Ok(())
}

fn private_file(dir: Option<&Path>) -> io::Result<File> {
    if let Some(dir) = dir {
        match DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        check_directory(dir)?;
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix(FILE_PREFIX).rand_bytes(6);
    let named = match dir {
        Some(dir) => builder.tempfile_in(dir)?,
        None => builder.tempfile()?,
    };
    let (file, name) = named.into_parts();
    let unlinked = name.close();
    if file.metadata()?.nlink() != 0 {
        return Err(unlinked
            .err()
            .unwrap_or_else(|| io::Error::other("history spill still has a directory entry")));
    }
    Ok(file)
}

impl Pool {
    // TODO(history S5 review C-L3, design decision 2026-12-09): file_history,
    // line_history and list_commits check the per-principal and global
    // chain counts only after the first walk, when they know they page.
    // Design history §3.3 M-C has them create a chain only when they page,
    // so a check before any spawn would refuse one-page calls that need no
    // chain; the post-walk check stays. Cost: a principal at its cap still
    // spawns a whole first walk before the refusal. Per-principal admission
    // (in-flight caps) bounds how many such walks run at once.
    fn reserve(
        self: &Arc<Self>,
        user: &PrincipalId,
        bytes: u64,
        cfg: &super::HistoryConfig,
    ) -> Result<Reservation, Refusal> {
        let mut usage = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if usage.users.get(user).copied().unwrap_or(0) >= 2 {
            return Err(Refusal::Principal);
        }
        if usage.chains >= cfg.spill_max_chains
            || bytes > cfg.spill_max_bytes.saturating_sub(usage.bytes)
        {
            return Err(Refusal::Busy);
        }
        usage.bytes += bytes;
        usage.chains += 1;
        *usage.users.entry(user.clone()).or_default() += 1;
        Ok(Reservation {
            pool: self.clone(),
            user: user.clone(),
            bytes,
        })
    }

    pub fn new_search(
        self: &Arc<Self>,
        user: &PrincipalId,
        cfg: &super::HistoryConfig,
    ) -> Result<Arc<SearchSpill>, Refusal> {
        let quota = self.reserve(user, 0, cfg)?;
        let file = private_file(cfg.spill_dir.as_deref()).map_err(|_| Refusal::Busy)?;
        let archive = SpillArchive::new(file).map_err(|_| Refusal::Busy)?;
        Ok(Arc::new(SearchSpill(Mutex::new(SearchRuns {
            runs: Vec::new(),
            archive: Arc::new(archive),
            quota,
        }))))
    }

    pub fn store(
        self: &Arc<Self>,
        user: &PrincipalId,
        e: &Enumeration,
        cfg: &super::HistoryConfig,
    ) -> Result<Arc<StoredRun>, Refusal> {
        self.store_with(user, spill_bytes(e), cfg, |f| SpilledRun::write(f, e))
    }

    pub fn store_lines(
        self: &Arc<Self>,
        user: &PrincipalId,
        walk: &LineWalk,
        cfg: &super::HistoryConfig,
    ) -> Result<Arc<StoredRun<SpilledLines>>, Refusal> {
        self.store_with(user, walk.spill_bytes(), cfg, |f| walk.spill(f))
    }

    fn store_with<R>(
        self: &Arc<Self>,
        user: &PrincipalId,
        bytes: Option<u64>,
        cfg: &super::HistoryConfig,
        write: impl FnOnce(File) -> io::Result<R>,
    ) -> Result<Arc<StoredRun<R>>, Refusal> {
        let reservation = self.reserve(user, bytes.ok_or(Refusal::Busy)?, cfg)?;
        let file = private_file(cfg.spill_dir.as_deref()).map_err(|_| Refusal::Busy)?;
        let run = write(file).map_err(|_| Refusal::Busy)?;
        Ok(Arc::new(StoredRun {
            run,
            _reservation: reservation,
        }))
    }
}

/// A first-page walk or its private retained copy. Read fixed-size slices
/// so a selective author or date filter can cross many blocks without
/// materializing the whole spilled run on each request.
pub(super) enum PageRun {
    /// The page's deadline passed before its walk began, so the next page
    /// walks with a whole deadline of its own. A walk that began and was
    /// killed at its wall is terminal instead (`list_commits`, review C1).
    Pending,
    Fresh(Enumeration),
    Stored(Arc<SpilledRun>),
}

pub(super) struct Batch<'a> {
    pub keys: Vec<TimedOid>,
    pub reach: Cow<'a, Reachable>,
}

impl PageRun {
    /// Read the single repo's completed enumeration, if this chain got that far.
    pub fn stored(storage: &SearchSpill) -> Result<Option<Self>, ToolError> {
        let state = storage.0.lock().unwrap_or_else(|e| e.into_inner());
        match state.runs.first() {
            Some(RepoRun::Ready(run)) => Ok(Some(Self::Stored(run.clone()))),
            None => Ok(None),
            _ => Err(super::expired(super::CHAIN_ENDED)),
        }
    }

    /// Even a cursor issued before enumeration counts against the chain quota.
    /// A completed enumeration is appended once, under the same reservation.
    pub fn retain(
        self,
        slot: &mut Option<Arc<SearchSpill>>,
        pool: &Arc<Pool>,
        user: &PrincipalId,
        cfg: &super::HistoryConfig,
    ) -> Result<(), Refusal> {
        let storage = match slot {
            Some(storage) => storage,
            None => slot.insert(pool.new_search(user, cfg)?),
        };
        if let Self::Fresh(e) = self {
            storage
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append(&e, cfg)?;
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Fresh(e) => e.len(),
            Self::Stored(s) => s.len(),
            Self::Pending => 0,
        }
    }

    pub fn batch(
        &self,
        walker: &HistoryWalker,
        range: Range<usize>,
    ) -> Result<Batch<'_>, ToolError> {
        match self {
            Self::Fresh(e) => Ok(Batch {
                keys: e.keys()[range]
                    .iter()
                    .map(|k| TimedOid {
                        time: k.time,
                        id: k.id.clone(),
                    })
                    .collect(),
                reach: Cow::Borrowed(e.reachable()),
            }),
            Self::Pending => Err(ToolError::internal()),
            Self::Stored(s) => {
                let (keys, reach) = s
                    .read(walker, range)
                    .map_err(|_| super::expired(super::CHAIN_ENDED))?;
                Ok(Batch {
                    keys,
                    reach: Cow::Owned(reach),
                })
            }
        }
    }
}

/// Enumeration progress is shared by every page of this search. The lock
/// serializes concurrent continuation of an unfinished enumeration on this
/// chain alone. Once enumeration finishes the sealed runs can be read in parallel.
#[derive(Debug)]
pub(crate) struct SearchSpill(pub Mutex<SearchRuns>);

#[derive(Debug, Clone)]
pub(crate) enum RepoRun {
    Ready(Arc<SpilledRun>),
    Empty,
    Unavailable(&'static str, &'static str),
}

#[derive(Debug)]
pub(crate) struct SearchRuns {
    pub runs: Vec<RepoRun>,
    archive: Arc<SpillArchive>,
    quota: Reservation,
}

impl SearchRuns {
    pub fn append(&mut self, e: &Enumeration, cfg: &super::HistoryConfig) -> Result<(), Refusal> {
        if e.is_empty() {
            self.runs.push(RepoRun::Empty);
            return Ok(());
        }
        let index = u32::try_from(self.runs.len()).map_err(|_| Refusal::Busy)?;
        let bytes = spill_bytes(e).ok_or(Refusal::Busy)?;
        {
            let mut usage = self.quota.pool.0.lock().unwrap_or_else(|e| e.into_inner());
            if bytes > cfg.spill_max_bytes.saturating_sub(usage.bytes) {
                return Err(Refusal::Busy);
            }
            usage.bytes += bytes;
            self.quota.bytes += bytes;
        }
        let run = self.archive.append(index, e).map_err(|_| Refusal::Busy)?;
        self.runs.push(RepoRun::Ready(Arc::new(run)));
        Ok(())
    }
}

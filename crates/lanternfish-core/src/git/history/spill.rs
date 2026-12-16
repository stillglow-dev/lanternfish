//! A fixed-width copy of one sorted history run. Only an Enumeration made
//! by a visible-tip walk can seal the records. A later walker reads a slice
//! only if the mirror identity, file length and in-memory block hashes match.
use super::{Enumeration, HistoryError, HistoryWalker, MirrorId, Oid, Reachable, mirror_id};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, RwLock};

mod lines;
pub use lines::SpilledLines;

const BLOCK_ROWS: usize = 256;

/// The sortable part of a commit record, shared by in-memory and spilled runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimedOid {
    /// Committer time in seconds from the epoch.
    pub time: i64,
    /// Full commit object id.
    pub id: Oid,
}

/// A file-history run, bound to the mirror that supplied its keys. The server
/// owns the file and enforces its byte and chain limits before writing.
#[derive(Debug)]
pub struct SpilledRun {
    archive: Arc<SpillArchive>,
    offset: u64,
    mirror: MirrorId,
    rows: usize,
    width: usize,
    blocks: Vec<blake3::Hash>,
}

/// Number of bytes of time, repo index and full binary id in a nonempty run.
pub fn spill_bytes(e: &Enumeration) -> Option<u64> {
    let width = 12 + e.keys().first()?.id.as_str().len() / 2;
    (e.len() as u64).checked_mul(width as u64)
}

/// One private append-only file per chain, including when the chain spans
/// many repositories with different object formats. Readers see only sealed runs.
#[derive(Debug)]
pub struct SpillArchive {
    file: File,
    end: RwLock<u64>,
}

fn invalid_run() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid history run")
}

impl SpillArchive {
    /// Start with an empty private file supplied by the caller.
    pub fn new(file: File) -> io::Result<Self> {
        if file.metadata()?.len() != 0 {
            return Err(invalid_run());
        }
        Ok(Self {
            file,
            end: RwLock::new(0),
        })
    }

    /// Append one repository's sorted keys after its visible enumeration finishes.
    /// Existing slices remain readable. A failed append publishes no new slice.
    pub fn append(self: &Arc<Self>, repo: u32, e: &Enumeration) -> io::Result<SpilledRun> {
        let mirror = e.reachable.mirror.ok_or_else(invalid_run)?;
        let first = e.keys().first().ok_or_else(invalid_run)?;
        let width = 12 + first.id.as_str().len() / 2;
        let mut end = self.end.write().unwrap_or_else(|e| e.into_inner());
        let offset = *end;
        let next = offset
            .checked_add(spill_bytes(e).ok_or_else(invalid_run)?)
            .ok_or_else(invalid_run)?;
        if self.file.metadata()?.len() != offset {
            return Err(invalid_run());
        }
        let blocks = match self.write_records(repo, e, width, offset) {
            Ok(blocks) => blocks,
            Err(error) => {
                self.file.set_len(offset)?;
                return Err(error);
            }
        };
        *end = next;
        Ok(SpilledRun {
            archive: self.clone(),
            offset,
            mirror,
            rows: e.len(),
            width,
            blocks,
        })
    }

    fn write_records(
        &self,
        repo: u32,
        e: &Enumeration,
        width: usize,
        mut offset: u64,
    ) -> io::Result<Vec<blake3::Hash>> {
        let mut blocks = Vec::new();
        let mut block = Vec::with_capacity(BLOCK_ROWS * width);
        for rows in e.keys().chunks(BLOCK_ROWS) {
            block.clear();
            for key in rows {
                if key.id.as_str().len() != (width - 12) * 2 || !e.reachable.contains(&key.id) {
                    return Err(invalid_run());
                }
                block.extend_from_slice(&key.time.to_be_bytes());
                block.extend_from_slice(&repo.to_be_bytes());
                for hex in key.id.as_str().as_bytes().chunks_exact(2) {
                    // Oid contains validated lowercase ASCII hex.
                    let digit = |b: u8| if b <= b'9' { b - b'0' } else { b - b'a' + 10 };
                    block.push(digit(hex[0]) << 4 | digit(hex[1]));
                }
            }
            self.file.write_all_at(&block, offset)?;
            offset += block.len() as u64;
            blocks.push(blake3::hash(&block));
        }
        Ok(blocks)
    }
}

impl SpilledRun {
    /// Encode a single-repository enumeration in an empty private file.
    pub fn write(file: File, e: &Enumeration) -> io::Result<Self> {
        Arc::new(SpillArchive::new(file)?).append(0, e)
    }

    /// Count recorded when the source enumeration was sealed.
    pub fn len(&self) -> usize {
        self.rows
    }

    /// Whether the run is empty.
    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    /// Read a page's authenticated IDs and issue a reachability set for this
    /// walker and only these IDs. No git process is needed for the lookup.
    pub fn read(
        &self,
        w: &HistoryWalker,
        range: Range<usize>,
    ) -> Result<(Vec<TimedOid>, Reachable), HistoryError> {
        let bad = HistoryError::Unavailable;
        let end = self.archive.end.read().unwrap_or_else(|e| e.into_inner());
        if range.start >= range.end
            || range.end > self.rows
            || mirror_id(&w.git_dir) != Some(self.mirror)
            || self
                .archive
                .file
                .metadata()
                .map_err(|_| HistoryError::Unavailable)?
                .len()
                != *end
        {
            return Err(bad);
        }
        let mut keys = Vec::with_capacity(range.len());
        let mut block = Vec::with_capacity(BLOCK_ROWS * self.width);
        for i in range.start / BLOCK_ROWS..=(range.end - 1) / BLOCK_ROWS {
            let base = i * BLOCK_ROWS;
            let n = BLOCK_ROWS.min(self.rows - base);
            block.resize(n * self.width, 0);
            self.archive
                .file
                .read_exact_at(&mut block, self.offset + base as u64 * self.width as u64)
                .map_err(|_| HistoryError::Unavailable)?;
            if blake3::hash(&block) != self.blocks[i] {
                return Err(bad);
            }
            for pos in range.start.max(base)..range.end.min(base + n) {
                let offset = (pos - base) * self.width;
                let mut hex = String::with_capacity((self.width - 12) * 2);
                const HEX: &[u8; 16] = b"0123456789abcdef";
                for &b in &block[offset + 12..offset + self.width] {
                    hex.push(char::from(HEX[usize::from(b >> 4)]));
                    hex.push(char::from(HEX[usize::from(b & 15)]));
                }
                let time = i64::from_be_bytes(
                    block[offset..offset + 8]
                        .try_into()
                        .map_err(|_| HistoryError::Unavailable)?,
                );
                keys.push(TimedOid { time, id: Oid(hex) });
            }
        }
        let reach = Reachable {
            ids: keys.iter().map(|k| k.id.clone()).collect(),
            walker: w.id,
            mirror: Some(self.mirror),
        };
        Ok((keys, reach))
    }
}

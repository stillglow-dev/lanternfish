//! Git's line walk also needs the hunk coordinates for each selected commit.
//! The archive stores only commit keys, binary markers and line coordinates.
use super::{SpilledRun, invalid_run};
use crate::git::history::{
    CommitKey, Enumeration, HistoryError, HistoryWalker, LineHistoryRow, LineRange, LineWalk,
    Reachable,
};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;

const RANGE_BYTES: usize = 16;

#[derive(Debug)]
struct Location {
    offset: u64,
    bytes: usize,
    hash: blake3::Hash,
}

/// Sealed keys followed by one variable-length coordinate record per commit.
#[derive(Debug)]
pub struct SpilledLines {
    keys: SpilledRun,
    positions: Vec<Location>,
}

impl LineWalk {
    /// Required private file space before reserving a chain. The IDs use
    /// the repository's native object size. Each hunk adds four u32 values.
    pub fn spill_bytes(&self) -> Option<u64> {
        let key_bytes = 12 + self.rows.first()?.commit.as_str().len() as u64 / 2;
        self.rows.iter().try_fold(0u64, |total, row| {
            let ranges = (row.ranges.len() as u64).checked_mul(RANGE_BYTES as u64)?;
            total.checked_add(key_bytes + 1)?.checked_add(ranges)
        })
    }

    /// Retain the verified rows in Git order. No text, names or messages
    /// enter this file. Metadata is read from the mirror again on resume.
    pub fn spill(&self, file: File) -> io::Result<SpilledLines> {
        let keys = self
            .rows
            .iter()
            .map(|r| CommitKey {
                id: r.commit.clone(),
                // The line walk already supplies the order. Its keys need no clock.
                time: 0,
                parents: Vec::new(),
            })
            .collect();
        let reachable = Reachable {
            walker: self.walker,
            mirror: self.mirror,
            ids: self.rows.iter().map(|r| r.commit.clone()).collect(),
        };
        let keys = SpilledRun::write(file, &Enumeration { keys, reachable })?;
        let mut end = keys.archive.end.write().unwrap_or_else(|e| e.into_inner());
        let mut positions = Vec::with_capacity(self.rows.len());
        let mut data = Vec::new();
        for row in &self.rows {
            data.clear();
            data.push(u8::from(row.binary_patch));
            for r in &row.ranges {
                for number in [r.old_start, r.old_len, r.new_start, r.new_len] {
                    data.extend_from_slice(&number.to_be_bytes());
                }
            }
            keys.archive.file.write_all_at(&data, *end)?;
            positions.push(Location {
                offset: *end,
                bytes: data.len(),
                hash: blake3::hash(&data),
            });
            *end = end.checked_add(data.len() as u64).ok_or_else(invalid_run)?;
        }
        drop(end);
        Ok(SpilledLines { keys, positions })
    }
}

impl SpilledLines {
    /// Number of line-history commits, including any with unparseable metadata.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether the walk returned zero rows.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Read a page after checking the file and mirror identity. Only the
    /// IDs in the authenticated key slice reach the metadata reader.
    pub fn read(
        &self,
        w: &HistoryWalker,
        range: Range<usize>,
    ) -> Result<Vec<LineHistoryRow>, HistoryError> {
        let (keys, reach) = self.keys.read(w, range.clone())?;
        let ids: Vec<_> = keys.into_iter().map(|k| k.id).collect();
        let mut coordinates = Vec::with_capacity(ids.len());
        for loc in &self.positions[range] {
            let mut data = vec![0; loc.bytes];
            self.keys
                .archive
                .file
                .read_exact_at(&mut data, loc.offset)
                .map_err(|_| HistoryError::Unavailable)?;
            if blake3::hash(&data) != loc.hash {
                return Err(HistoryError::Unavailable);
            }
            let ranges = data[1..]
                .chunks_exact(RANGE_BYTES)
                .map(|r| {
                    let word = |i: usize| u32::from_be_bytes([r[i], r[i + 1], r[i + 2], r[i + 3]]);
                    LineRange {
                        old_start: word(0),
                        old_len: word(4),
                        new_start: word(8),
                        new_len: word(12),
                    }
                })
                .collect();
            coordinates.push((ranges, data[0] != 0));
        }
        Ok(w.commits(&ids, &reach)?
            .into_iter()
            .zip(coordinates)
            .map(|((commit, meta), (ranges, binary_patch))| LineHistoryRow {
                commit,
                meta,
                ranges,
                binary_patch,
            })
            .collect())
    }
}

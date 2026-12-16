//! The blob materializer and the reverse index (blob → occurrences).
//!
//! [`materialize`] walks a manifest with [`lanternfish_core::walk_manifest`]
//! (so the skip rules are exactly the [`lanternfish_core::SkipRules`] given),
//! writes every unique `Index` blob once into a [`BlobStore`], and records
//! every `Index` occurrence `(repo, ref, path)` of each blob in a
//! [`ReverseIndex`]. Oracles search the store blob by blob and expand each
//! blob hit through the reverse index into one [`Hit`] per occurrence.
//!
//! # On-disk format (JSON Lines, `REVERSE_INDEX_FORMAT` = 2)
//!
//! Line 1 is a header:
//! `{"format":2,"tier":"T1","refs":[{"repo":..,"name":..,"commit":..}],"stats":{IndexStats},"provenance":".."}`.
//! Every further line is one blob, in `BlobKey` order:
//! `{"blob":"sha1:<hex>","size":123,"b3":"<hex>","occ":[[<ref index>,"<path>"],..]}`,
//! where `<ref index>` points into the header's `refs` and `b3` is the
//! BLAKE3 of the blob's bytes as git returned them. Reopening an index
//! re-hashes every store file against `b3` ([`ReverseIndex::check_store`]).
//! The header's `provenance` ([`build_provenance`]) must equal this code's,
//! or the index is refused as stale.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, bail};
use lanternfish_core::{BlobKey, Filters, IndexStats, Manifest, SkipRules, walk_manifest};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::store::BlobStore;
use crate::truth::Digest;

/// Version of the reverse-index file format.
pub const REVERSE_INDEX_FORMAT: u32 = 2;

/// One pinned ref of the manifest, as recorded in the reverse index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefRow {
    /// `RepoEntry::repo_id`.
    pub repo: String,
    /// Full ref name.
    pub name: String,
    /// Peeled commit id, used to detect a stale index.
    pub commit: String,
}

/// Where one unique blob occurs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobEntry {
    /// Blob size in bytes.
    pub size: u64,
    /// BLAKE3 of the blob's bytes as git returned them.
    pub digest: Digest,
    /// `(ref index into ReverseIndex::refs, path)` of every `Index` occurrence.
    pub occurrences: Vec<(u32, String)>,
}

/// The reverse index of a materialized manifest.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReverseIndex {
    /// Manifest tier.
    pub tier: String,
    /// Every ref of the manifest, in manifest order.
    pub refs: Vec<RefRow>,
    /// Every unique `Index` blob.
    pub blobs: BTreeMap<BlobKey, BlobEntry>,
    /// Walk counts (`elapsed` is the materialization time).
    pub stats: IndexStats,
    /// How the index was built: [`build_provenance`] at build time.
    /// [`ReverseIndex::check_matches`] refuses any other value, so an index
    /// built under other skip rules or by other oracle code is rebuilt,
    /// never reused to compute truth.
    pub provenance: String,
}

/// The provenance of an index built by this code under `rules`: the
/// oracle code version ([`crate::truth::ORACLE_CODE_VERSION`]) and the
/// rules' fingerprint ([`SkipRules::fingerprint`]), the inputs a reverse
/// index and its store depend on besides the manifest.
pub fn build_provenance(rules: &SkipRules) -> String {
    format!(
        "{}|skip_rules={}",
        crate::truth::ORACLE_CODE_VERSION,
        rules.fingerprint()
    )
}

#[derive(Serialize, Deserialize)]
struct Header {
    format: u32,
    tier: String,
    refs: Vec<RefRow>,
    stats: IndexStats,
    #[serde(default)]
    provenance: String,
}

#[derive(Serialize, Deserialize)]
struct BlobRow {
    blob: BlobKey,
    size: u64,
    b3: Digest,
    occ: Vec<(u32, String)>,
}

/// Rows of `manifest` refs, in manifest order.
fn manifest_refs(manifest: &Manifest) -> Vec<RefRow> {
    manifest
        .repos
        .iter()
        .flat_map(|r| {
            r.refs.iter().map(|rf| RefRow {
                repo: r.repo_id.clone(),
                name: rf.name.clone(),
                commit: rf.commit.clone(),
            })
        })
        .collect()
}

impl ReverseIndex {
    /// Blobs with at least one occurrence that passes `filters`.
    pub fn candidates<'a>(&'a self, filters: &Filters) -> Vec<(&'a BlobKey, &'a BlobEntry)> {
        let pass: Vec<bool> = self
            .refs
            .iter()
            .map(|r| filters.matches_repo(&r.repo))
            .collect();
        self.blobs
            .iter()
            .filter(|(_, e)| e.occurrences.iter().any(|(r, _)| pass[*r as usize]))
            .collect()
    }

    /// Number of `Index` occurrences recorded.
    pub fn occurrence_count(&self) -> u64 {
        self.blobs
            .values()
            .map(|e| e.occurrences.len() as u64)
            .sum()
    }

    /// Check that this index was built from exactly `manifest`'s refs.
    pub fn check_matches(&self, manifest: &Manifest, rules: &SkipRules) -> anyhow::Result<()> {
        if self.tier != manifest.tier {
            bail!(
                "reverse index is for tier {:?}, manifest is {:?}",
                self.tier,
                manifest.tier
            );
        }
        if self.refs != manifest_refs(manifest) {
            bail!(
                "reverse index for tier {:?} is stale: its refs differ from the manifest's",
                self.tier
            );
        }
        let want = build_provenance(rules);
        if self.provenance != want {
            bail!(
                "reverse index for tier {:?} was built under other skip rules or oracle code \
                 ({:?}, now {want:?}); rebuild it",
                self.tier,
                self.provenance
            );
        }
        Ok(())
    }

    /// Check that every blob is present in `store` with its recorded size
    /// and BLAKE3 digest. Every file is re-hashed (in parallel): a store
    /// file corrupted after it was written, even keeping its size, must not
    /// be searched as truth.
    pub fn check_store(&self, store: &BlobStore) -> anyhow::Result<()> {
        let mut bad: Vec<String> = self
            .blobs
            .par_iter()
            .filter_map(|(k, e)| {
                store
                    .verify(k, e.size, &e.digest.0)
                    .err()
                    .map(|err| format!("{err:#}"))
            })
            .collect();
        if !bad.is_empty() {
            bad.sort();
            let n = bad.len();
            bad.truncate(5);
            bail!(
                "{n} blob(s) of store {} fail verification:\n  {}",
                store.root().display(),
                bad.join("\n  ")
            );
        }
        Ok(())
    }

    /// Write the index as JSON Lines (atomically, via a temporary file).
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let tmp = path.with_extension("jsonl.tmp");
        {
            let f =
                fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
            let mut w = BufWriter::new(f);
            let header = Header {
                format: REVERSE_INDEX_FORMAT,
                tier: self.tier.clone(),
                refs: self.refs.clone(),
                stats: self.stats.clone(),
                provenance: self.provenance.clone(),
            };
            serde_json::to_writer(&mut w, &header)?;
            w.write_all(b"\n")?;
            for (k, e) in &self.blobs {
                let row = BlobRow {
                    blob: k.clone(),
                    size: e.size,
                    b3: e.digest,
                    occ: e.occurrences.clone(),
                };
                serde_json::to_writer(&mut w, &row)?;
                w.write_all(b"\n")?;
            }
            w.flush()?;
        }
        fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))?;
        Ok(())
    }

    /// Load an index written by [`ReverseIndex::save`].
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let f = fs::File::open(path)
            .with_context(|| format!("opening reverse index {}", path.display()))?;
        let mut lines = BufReader::new(f).lines();
        let first = lines
            .next()
            .with_context(|| format!("{}: empty reverse index", path.display()))??;
        let header: Header = serde_json::from_str(&first)
            .with_context(|| format!("{}: bad header", path.display()))?;
        if header.format != REVERSE_INDEX_FORMAT {
            bail!(
                "{}: reverse index format {} (expected {REVERSE_INDEX_FORMAT})",
                path.display(),
                header.format
            );
        }
        let mut blobs = BTreeMap::new();
        for (i, line) in lines.enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let row: BlobRow = serde_json::from_str(&line)
                .with_context(|| format!("{}:{}", path.display(), i + 2))?;
            if let Some((r, p)) = row
                .occ
                .iter()
                .find(|(r, _)| *r as usize >= header.refs.len())
            {
                bail!(
                    "{}: blob {} has bad ref index {r} ({p})",
                    path.display(),
                    row.blob
                );
            }
            blobs.insert(
                row.blob,
                BlobEntry {
                    size: row.size,
                    digest: row.b3,
                    occurrences: row.occ,
                },
            );
        }
        Ok(ReverseIndex {
            tier: header.tier,
            refs: header.refs,
            blobs,
            stats: header.stats,
            provenance: header.provenance,
        })
    }
}

/// What [`materialize`] did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Materialized {
    /// The reverse index.
    pub index: ReverseIndex,
    /// Blobs written to the store by this run.
    pub written: u64,
    /// Blobs already present in the store.
    pub reused: u64,
}

/// Walk `manifest`, store each unique `Index` blob in `store` once, and build
/// the reverse index of every `Index` occurrence.
pub fn materialize(
    manifest: &Manifest,
    rules: &SkipRules,
    store: &BlobStore,
) -> anyhow::Result<Materialized> {
    let start = Instant::now();
    let refs = manifest_refs(manifest);
    let ref_ids: BTreeMap<(&str, &str), u32> = refs
        .iter()
        .enumerate()
        .map(|(i, r)| Ok(((r.repo.as_str(), r.name.as_str()), u32::try_from(i)?)))
        .collect::<anyhow::Result<_>>()?;
    let mut blobs: BTreeMap<BlobKey, BlobEntry> = BTreeMap::new();
    let (mut written, mut reused) = (0u64, 0u64);
    let walk = walk_manifest(manifest, rules, |item| {
        if !item.verdict.is_indexed() {
            return Ok(());
        }
        let occ = item.occ;
        if let Some(content) = item.content {
            if store.put(&occ.blob, content)? {
                written += 1;
            } else {
                reused += 1;
            }
        }
        let rid = *ref_ids
            .get(&(occ.repo_id.as_str(), occ.ref_name.as_str()))
            .with_context(|| {
                format!("walk produced unknown ref {}@{}", occ.repo_id, occ.ref_name)
            })?;
        let entry = match blobs.entry(occ.blob.clone()) {
            Entry::Occupied(o) => o.into_mut(),
            Entry::Vacant(v) => {
                // The walk hands content out with a blob's first `Index`
                // occurrence; the digest is of git's bytes, never of the
                // store file, so a bad write cannot bless itself.
                let content = item.content.with_context(|| {
                    format!(
                        "walk gave no content for the first occurrence of {}",
                        occ.blob
                    )
                })?;
                v.insert(BlobEntry {
                    size: occ.size,
                    digest: Digest(*blake3::hash(content).as_bytes()),
                    occurrences: Vec::new(),
                })
            }
        };
        entry.occurrences.push((rid, occ.path.clone()));
        Ok(())
    })?;
    if walk.unique_blobs != blobs.len() as u64 {
        bail!(
            "materialize: walk reported {} unique blobs, reverse index has {}",
            walk.unique_blobs,
            blobs.len()
        );
    }
    let stats = IndexStats {
        elapsed: start.elapsed(),
        repos: walk.repos,
        refs: walk.refs,
        occurrences: walk.occurrences,
        indexed_occurrences: walk.indexed_occurrences,
        unique_blobs: walk.unique_blobs,
        content_bytes: walk.content_bytes,
        index_bytes: 0,
        skipped: walk.skipped,
        extra: BTreeMap::new(),
    };
    Ok(Materialized {
        index: ReverseIndex {
            tier: manifest.tier.clone(),
            refs,
            blobs,
            stats,
            provenance: build_provenance(rules),
        },
        written,
        reused,
    })
}

//! Building a spike index: unique blobs are documents, and a tree catalog
//! ([`crate::catalog`]) maps each document back to its (repo, ref, path)
//! occurrences.
//!
//! [`IndexBuilder`] is fed documents and either git trees (from
//! [`lanternfish_core::walk_manifest_with_trees`] in the engine:
//! [`IndexBuilder::begin_ref`], [`IndexBuilder::add_tree`],
//! [`IndexBuilder::add_entry`]) or flat occurrences (synthetic corpora in
//! tests: [`IndexBuilder::add_occurrence`]), and writes the layout described
//! in [`crate::format`]. Output is
//! deterministic: the same inputs in the same order give byte-identical files,
//! whatever the postings memory budget ([`IndexBuilder::set_memory_budget`]):
//! postings beyond the budget are spilled to sorted runs on disk and merged
//! back in [`IndexBuilder::finish`] ([`crate::spill`]).

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::{BlobKey, HashAlgo, SkipRules};
use serde::{Deserialize, Serialize};

use crate::catalog::CatalogBuilder;

use crate::codec::{self, Encoding};
use crate::crc::Crc32;
use crate::fold::{FOLD_MODE_ASCII_LOWER, GRAM_LEN};
use crate::format::{
    CONTENT_FILE, DOC_ENTRY_LEN, DOC_SUM_LEN, FLAG_EXTERNAL, FORMAT_VERSION, FORMAT_VERSION_V2,
    GRAM_ENTRY_LEN, GRAM_ENTRY_LEN_U64, Header, INDEX_FILE, SchemeHeader, Section, SectionKind,
    doc_sum,
};
use crate::scheme::{GramKey, GramScheme, SCHEME_SPARSE, SCHEME_TRIGRAM, TrigramScheme};
use crate::spill::{PostingsBuffer, SpillStats};

/// One ref in [`Meta`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefMeta {
    /// Index into [`Meta::repos`].
    pub repo: u32,
    /// Full ref name.
    pub name: String,
    /// Occurrences of this ref the skip rules left out, by wire reason
    /// name (`SkipReason::wire_name`), zero counts omitted (R114 stage B,
    /// `docs/design/skip-durable.md` §4.1). All or nothing per index: a
    /// build that walks git records it for every ref; `None` (an index
    /// from before the field, or a synthetic build) means unknown, never
    /// zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<SkipCounts>,
}

/// Per-ref counts of left-out occurrences, by wire reason name.
pub type SkipCounts = std::collections::BTreeMap<String, u64>;

/// The JSON metadata section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    /// Fingerprint of the manifest the index was built from.
    pub manifest_fingerprint: String,
    /// [`crate::build_provenance`] of the builder that wrote the index
    /// (empty in indexes from before the field existed, which therefore
    /// never reopen).
    #[serde(default)]
    pub build: String,
    /// Manifest tier.
    pub tier: String,
    /// Repo ids, by repo index.
    pub repos: Vec<String>,
    /// Refs, by ref index.
    pub refs: Vec<RefMeta>,
    /// Unique path strings of indexed occurrences, by path index, sorted
    /// bytewise (the path id is the path's rank).
    pub paths: Vec<String>,
    /// Blob key per doc (`"sha1:<hex>"`).
    pub blobs: Vec<String>,
    /// The skip rules the index was built under (D42). Absent in indexes
    /// from before the field existed, which were built under
    /// [`SkipRules::LEGACY_D2`]; the reader checks the rules against
    /// [`Meta::build`] either way. Binaries from before the field ignore
    /// it and require their own (LEGACY_D2) provenance, so they open a
    /// LEGACY_D2 index and refuse any other (docs/design/content-rules.md
    /// §11, §14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_rules: Option<lanternfish_core::RulesSpec>,
}

/// Sizes reported after a build.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildOutput {
    /// Bytes of `lanternfish.idx` (everything except content).
    pub index_bytes: u64,
    /// Bytes of `content.bin`.
    pub content_bytes: u64,
    /// Bytes of the postings section.
    pub postings_bytes: u64,
    /// Bytes of the gram table.
    pub gram_table_bytes: u64,
    /// Distinct grams.
    pub grams: u64,
    /// Lists stored as Roaring.
    pub roaring_lists: u64,
    /// Lists stored as blocks.
    pub block_lists: u64,
    /// Single-doc lists stored inline in the gram table.
    pub inline_lists: u64,
    /// Documents.
    pub docs: u64,
    /// Indexed occurrences (the catalog's expansion).
    pub occurrences: u64,
    /// Catalog tree nodes.
    pub catalog_nodes: u64,
    /// Catalog node entries.
    pub catalog_entries: u64,
    /// Catalog dirs (unique dir paths below the root).
    pub catalog_dirs: u64,
    /// Bytes of the catalog sections plus the ref and path metadata.
    pub catalog_bytes: u64,
    /// How the postings were spilled (all zero when they fit the budget).
    pub spill: SpillStats,
}

/// Accumulates documents and occurrences, then writes an index.
///
/// Generic over the [`GramScheme`] that cuts documents into grams; the
/// default is the spike's [`TrigramScheme`]. Trigram indexes are written in
/// format v1 (unchanged); sparse indexes in format v2, which records the
/// scheme in the header and embeds its weight table
/// (`docs/design/sparse-grams.md`, section 5.2).
#[derive(Debug)]
pub struct IndexBuilder<S: GramScheme = TrigramScheme> {
    scheme: S,
    dir: PathBuf,
    content: BufWriter<File>,
    content_crc: Crc32,
    /// Per-doc content sums ([`SectionKind::DocSums`]).
    doc_sums: Vec<u8>,
    content_len: u64,
    docs: Vec<(u64, u64)>,
    blobs: Vec<String>,
    blob_doc: HashMap<BlobKey, u32>,
    /// `(gram, doc)` pairs under the memory budget, spilled to sorted runs.
    postings: PostingsBuffer<S::Key>,
    repos: Vec<String>,
    repo_idx: HashMap<String, u32>,
    refs: Vec<RefMeta>,
    ref_idx: HashMap<(u32, String), u32>,
    catalog: CatalogBuilder,
    /// The skip rules the caller classified entries with, recorded in the
    /// provenance (given at construction).
    rules: SkipRules,
    /// Per-ref skip counts, when the caller records them
    /// ([`IndexBuilder::record_skip_counts`]).
    skip_counts: Option<Vec<SkipCounts>>,
    /// The ref [`IndexBuilder::begin_ref`] started last.
    cur_ref: Option<u32>,
}

fn tmp_name(name: &str) -> String {
    format!("{name}.tmp")
}

impl IndexBuilder<TrigramScheme> {
    /// Start a trigram build that writes into `dir` (created if missing),
    /// of entries classified under `rules`.
    pub fn new(dir: &Path, rules: SkipRules) -> Result<Self> {
        Self::with_scheme(dir, TrigramScheme, rules)
    }
}

impl<S: GramScheme> IndexBuilder<S> {
    /// Start a build with `scheme` that writes into `dir` (created if
    /// missing), of entries classified under `rules`. The index's
    /// provenance names them, so it reopens only under the same rules.
    pub fn with_scheme(dir: &Path, scheme: S, rules: SkipRules) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join(tmp_name(CONTENT_FILE));
        crate::update::test_io_fault("content_create")
            .with_context(|| format!("creating {}", path.display()))?;
        let file = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        Ok(IndexBuilder {
            scheme,
            dir: dir.to_path_buf(),
            content: BufWriter::with_capacity(1 << 20, file),
            content_crc: Crc32::new(),
            doc_sums: Vec::new(),
            content_len: 0,
            docs: Vec::new(),
            blobs: Vec::new(),
            blob_doc: HashMap::new(),
            postings: PostingsBuffer::new(dir, crate::spill::default_memory_budget()?)?,
            repos: Vec::new(),
            repo_idx: HashMap::new(),
            refs: Vec::new(),
            ref_idx: HashMap::new(),
            catalog: {
                let mut c = CatalogBuilder::default();
                c.set_placement_keyed(rules.has_globs());
                c
            },
            rules,
            skip_counts: None,
            cur_ref: None,
        })
    }

    /// Set the postings memory budget in bytes (default
    /// [`crate::spill::DEFAULT_MEMORY_BUDGET`], or
    /// `$LANTERNFISH_INDEX_MEMORY_MB`). Call before the first
    /// [`IndexBuilder::add_doc`]; the output does not depend on it.
    pub fn set_memory_budget(&mut self, bytes: usize) -> Result<()> {
        ensure!(
            self.docs.is_empty(),
            "memory budget set after the first doc"
        );
        self.postings = PostingsBuffer::new(&self.dir, bytes)?;
        Ok(())
    }

    /// Register a repo (keeps manifest order; repos with no indexed
    /// occurrences still get an index so filters on them resolve).
    pub fn add_repo(&mut self, repo_id: &str) -> u32 {
        if let Some(&i) = self.repo_idx.get(repo_id) {
            return i;
        }
        let i = self.repos.len() as u32;
        self.repos.push(repo_id.to_owned());
        self.repo_idx.insert(repo_id.to_owned(), i);
        i
    }

    fn add_ref(&mut self, repo: u32, name: &str) -> u32 {
        let key = (repo, name.to_owned());
        if let Some(&i) = self.ref_idx.get(&key) {
            return i;
        }
        let i = self.refs.len() as u32;
        self.refs.push(RefMeta {
            repo,
            name: name.to_owned(),
            skipped: None,
        });
        self.ref_idx.insert(key, i);
        i
    }

    /// Add a unique document. Errors if `key` was already added.
    pub fn add_doc(&mut self, key: &BlobKey, content: &[u8]) -> Result<u32> {
        ensure!(!self.blob_doc.contains_key(key), "blob {key} added twice");
        let doc = u32::try_from(self.docs.len()).context("more than u32::MAX docs")?;
        self.content.write_all(content).context("writing content")?;
        self.content_crc.update(content);
        self.doc_sums.extend_from_slice(&doc_sum(content));
        self.docs.push((self.content_len, content.len() as u64));
        self.content_len += content.len() as u64;
        self.blobs.push(key.to_string());
        self.blob_doc.insert(key.clone(), doc);
        let keys = self.scheme.doc_keys(content);
        self.postings.add_doc(doc, &keys)?;
        Ok(doc)
    }

    /// Start the git listing of a ref whose root tree is `root_tree`; its
    /// subtrees and entries follow in `git ls-tree -r -t` order. Every ref
    /// listed is recorded, with or without indexed files.
    pub fn begin_ref(
        &mut self,
        repo_id: &str,
        ref_name: &str,
        algo: HashAlgo,
        root_tree: &str,
    ) -> Result<()> {
        let repo = self.add_repo(repo_id);
        let rf = self.add_ref(repo, ref_name);
        self.cur_ref = Some(rf);
        self.catalog.begin_ref(rf, algo, root_tree)
    }

    /// Record per-ref skip counts in this index's ref table (R114 stage
    /// B). Every ref then gets a count map, empty when nothing was left
    /// out; call before the first ref, and report every left-out entry of
    /// every ref with [`IndexBuilder::count_skip`].
    pub fn record_skip_counts(&mut self) -> Result<()> {
        ensure!(
            self.refs.is_empty(),
            "skip counts enabled after the first ref"
        );
        self.skip_counts = Some(Vec::new());
        Ok(())
    }

    /// One entry of the current ref ([`IndexBuilder::begin_ref`]) was left
    /// out for `reason`. A no-op unless counts are recorded.
    pub fn count_skip(&mut self, reason: lanternfish_core::SkipReason) -> Result<()> {
        let Some(counts) = self.skip_counts.as_mut() else {
            return Ok(());
        };
        let rf = self.cur_ref.context("a skip counted outside a ref")? as usize;
        if counts.len() <= rf {
            counts.resize_with(rf + 1, SkipCounts::new);
        }
        *counts[rf].entry(reason.wire_name().to_owned()).or_default() += 1;
        Ok(())
    }

    /// A subtree of the current ref (raw path bytes, tree OID in hex).
    pub fn add_tree(&mut self, path: &[u8], oid: &str) -> Result<()> {
        self.catalog.tree(path, oid)
    }

    /// A non-tree entry of the current ref. `key` is the blob of an
    /// indexed entry (already added with [`IndexBuilder::add_doc`]), and
    /// `None` for an entry the skip rules exclude.
    pub fn add_entry(&mut self, path: &[u8], key: Option<&BlobKey>) -> Result<()> {
        let doc = match key {
            None => None,
            Some(k) => Some(
                *self
                    .blob_doc
                    .get(k)
                    .with_context(|| format!("entry of unknown blob {k}"))?,
            ),
        };
        self.catalog.entry(path, doc)
    }

    /// Record that `key` (already added) appears at (repo, ref, path), for a
    /// ref without git trees (synthetic corpora). Its trees are synthesized
    /// from the paths when the index is finished.
    pub fn add_occurrence(
        &mut self,
        repo_id: &str,
        ref_name: &str,
        path: &str,
        key: &BlobKey,
    ) -> Result<()> {
        let Some(&doc) = self.blob_doc.get(key) else {
            bail!("occurrence {repo_id} {ref_name} {path} of unknown blob {key}");
        };
        let repo = self.add_repo(repo_id);
        let rf = self.add_ref(repo, ref_name);
        self.catalog.add_flat(rf, path, doc)
    }

    /// Write `lanternfish.idx` and `content.bin`, replacing any previous index.
    pub fn finish(mut self, manifest_fingerprint: &str, tier: &str) -> Result<BuildOutput> {
        // Format v1 has no gram_scheme_id / weight_table_hash in its header and
        // a 4-byte key in its gram entries: it describes trigrams only. Every
        // other scheme is written as v2, which pins it.
        let id = self.scheme.scheme_id();
        let v2 = if id == SCHEME_TRIGRAM && S::Key::WIDTH == 4 {
            None
        } else {
            ensure!(
                id == SCHEME_SPARSE && S::Key::WIDTH == 8,
                "no index format for gram scheme {id} with {}-byte keys",
                S::Key::WIDTH
            );
            let table = self
                .scheme
                .table_bytes()
                .context("sparse scheme without a weight table")?
                .to_vec();
            Some((
                SchemeHeader {
                    gram_scheme_id: id,
                    max_ngram_len: u32::try_from(self.scheme.max_gram_len())
                        .context("max_ngram_len")?,
                    key_width: 8,
                    prune_df: 0,
                    weight_table_hash: self.scheme.table_hash(),
                },
                table,
            ))
        };
        let entry_len = if v2.is_some() {
            GRAM_ENTRY_LEN_U64
        } else {
            GRAM_ENTRY_LEN
        };
        self.content.flush().context("flushing content")?;
        drop(self.content);

        let idx_tmp = self.dir.join(tmp_name(INDEX_FILE));
        crate::update::test_io_fault("index_write")
            .with_context(|| format!("writing {}", idx_tmp.display()))?;
        let file =
            File::create(&idx_tmp).with_context(|| format!("creating {}", idx_tmp.display()))?;
        let mut w = SectionWriter::new(
            BufWriter::with_capacity(1 << 20, file),
            v2.as_ref().map(|(sh, _)| *sh),
        )?;
        let ref_repo: Vec<u32> = self.refs.iter().map(|r| r.repo).collect();
        let n_docs = u32::try_from(self.docs.len()).context("doc count")?;
        let catalog =
            std::mem::take(&mut self.catalog).finish(&ref_repo, self.repos.len(), n_docs)?;
        let mut out = BuildOutput {
            docs: self.docs.len() as u64,
            occurrences: catalog.occurrences,
            content_bytes: self.content_len,
            catalog_nodes: catalog.keys.len() as u64,
            catalog_entries: catalog.entries.len() as u64,
            catalog_dirs: catalog.dirs.len() as u64,
            ..Default::default()
        };

        // Postings, in ascending gram order; the gram table follows.
        // TODO: the gram table is buffered in RAM (entry_len bytes per gram:
        // at most ~400 MB for trigrams); spill it too for sparse schemes with
        // very many distinct grams.
        let mut groups = self.postings.into_groups()?;
        let mut table = Vec::new();
        w.begin(SectionKind::Postings)?;
        let mut list = Vec::new();
        let mut list_off: u64 = 0;
        let mut docs = Vec::new();
        let mut n_grams: u64 = 0;
        while let Some(g) = groups.next_into(&mut docs)? {
            n_grams += 1;
            // df = 1: inline in the gram entry (offset = the doc id, len 0).
            let (enc, off, len) = if let [doc] = docs.as_slice() {
                out.inline_lists += 1;
                (Encoding::Inline, u64::from(*doc), 0u32)
            } else {
                list.clear();
                let enc = codec::encode(&docs, &mut list)?;
                match enc {
                    Encoding::Roaring => out.roaring_lists += 1,
                    Encoding::Blocks | Encoding::Inline => out.block_lists += 1,
                }
                w.write(&list)?;
                let at = list_off;
                list_off += list.len() as u64;
                (enc, at, list.len() as u32)
            };
            g.write_le(&mut table);
            table.extend_from_slice(&(docs.len() as u32).to_le_bytes());
            table.push(enc as u8);
            table.extend_from_slice(&[0; 3]);
            table.extend_from_slice(&len.to_le_bytes());
            if entry_len == GRAM_ENTRY_LEN_U64 {
                table.extend_from_slice(&0u32.to_le_bytes());
            }
            table.extend_from_slice(&off.to_le_bytes());
        }
        out.postings_bytes = w.end()?.len;
        out.grams = n_grams;
        out.spill = groups.stats();
        // Closes the runs and removes the spill directory.
        drop(groups);

        w.begin(SectionKind::Grams)?;
        w.write(&table)?;
        out.gram_table_bytes = w.end()?.len;

        w.begin(SectionKind::Docs)?;
        let mut buf = Vec::with_capacity(self.docs.len() * DOC_ENTRY_LEN);
        for (off, len) in &self.docs {
            buf.extend_from_slice(&off.to_le_bytes());
            buf.extend_from_slice(&len.to_le_bytes());
        }
        w.write(&buf)?;
        w.end()?;
        drop(buf);

        debug_assert_eq!(self.doc_sums.len(), self.docs.len() * DOC_SUM_LEN);
        w.begin(SectionKind::DocSums)?;
        w.write(&self.doc_sums)?;
        w.end()?;

        w.begin(SectionKind::RepoDocs)?;
        w.write(&(catalog.repo_docs.len() as u32).to_le_bytes())?;
        for bm in &catalog.repo_docs {
            let mut b = Vec::with_capacity(bm.serialized_size());
            bm.serialize_into(&mut b)
                .context("serializing repo bitmap")?;
            w.write(&(b.len() as u64).to_le_bytes())?;
            w.write(&b)?;
        }
        w.end()?;

        let enc = catalog.encode();
        for (kind, bytes) in [
            (SectionKind::CatNodeIndex, &enc.node_index),
            (SectionKind::CatEntries, &enc.entries),
            (SectionKind::CatNodeKeys, &enc.keys),
            (SectionKind::CatNames, &enc.names),
            (SectionKind::CatDirs, &enc.dirs),
            (SectionKind::CatFiles, &enc.files),
            (SectionKind::CatRefRoots, &enc.ref_roots),
        ] {
            w.begin(kind)?;
            w.write(bytes)?;
            out.catalog_bytes += w.end()?.len;
        }
        drop(enc);
        // The ref and path metadata are part of the catalog too.
        out.catalog_bytes += serde_json::to_vec(&self.refs)
            .context("encoding refs")?
            .len() as u64
            + serde_json::to_vec(&catalog.paths)
                .context("encoding paths")?
                .len() as u64;

        if let Some(mut counts) = self.skip_counts.take() {
            counts.resize_with(self.refs.len(), SkipCounts::new);
            for (r, c) in self.refs.iter_mut().zip(counts) {
                r.skipped = Some(c);
            }
        }
        let meta = Meta {
            manifest_fingerprint: manifest_fingerprint.to_owned(),
            build: crate::build_provenance_for(&self.rules, id, self.scheme.table_hash()),
            tier: tier.to_owned(),
            repos: self.repos,
            refs: self.refs,
            paths: catalog.paths,
            blobs: self.blobs,
            // Omitted under LEGACY_D2, so the meta is exactly what a
            // pre-D42 builder wrote and an old binary sees no difference
            // (docs/design/content-rules.md §14). Any other rules are
            // recorded, and their fingerprint in `build` refuses old binaries.
            content_rules: (self.rules != SkipRules::LEGACY_D2).then(|| self.rules.spec()),
        };
        w.begin(SectionKind::Meta)?;
        w.write(&serde_json::to_vec(&meta).context("encoding meta")?)?;
        w.end()?;

        if let Some((_, table)) = &v2 {
            w.begin(SectionKind::WeightTable)?;
            w.write(table)?;
            w.end()?;
        }

        w.external(Section {
            kind: SectionKind::Content,
            flags: FLAG_EXTERNAL,
            offset: 0,
            len: self.content_len,
            crc: self.content_crc.finish(),
        });
        out.index_bytes = w.finish()?;

        // TODO: fsync both files and the directory before the renames (P4 durability).
        let content_tmp = self.dir.join(tmp_name(CONTENT_FILE));
        crate::update::test_io_fault("build_rename")
            .and_then(|()| std::fs::rename(&content_tmp, self.dir.join(CONTENT_FILE)))
            .context("publishing content file")?;
        crate::update::test_io_fault("build_rename")
            .and_then(|()| std::fs::rename(&idx_tmp, self.dir.join(INDEX_FILE)))
            .context("publishing index file")?;
        Ok(out)
    }
}

/// Writes sections after a reserved header, then the header.
struct SectionWriter<W: Write + Seek> {
    w: W,
    pos: u64,
    sections: Vec<Section>,
    current: Option<(SectionKind, u64, Crc32)>,
    /// `Some` for a v2 index.
    scheme: Option<SchemeHeader>,
}

impl<W: Write + Seek> SectionWriter<W> {
    fn version(scheme: Option<&SchemeHeader>) -> u32 {
        if scheme.is_some() {
            FORMAT_VERSION_V2
        } else {
            FORMAT_VERSION
        }
    }

    fn new(mut w: W, scheme: Option<SchemeHeader>) -> Result<Self> {
        let v = Self::version(scheme.as_ref());
        let slots = SectionKind::required(v).len();
        let reserved = Header::encoded_len_for(v, slots) as u64;
        w.write_all(&vec![0u8; reserved as usize])?;
        Ok(SectionWriter {
            w,
            pos: reserved,
            sections: Vec::new(),
            current: None,
            scheme,
        })
    }

    fn begin(&mut self, kind: SectionKind) -> Result<()> {
        ensure!(self.current.is_none(), "section already open");
        let pad = (8 - self.pos % 8) % 8;
        self.w.write_all(&[0u8; 8][..pad as usize])?;
        self.pos += pad;
        self.current = Some((kind, self.pos, Crc32::new()));
        Ok(())
    }

    fn write(&mut self, b: &[u8]) -> Result<()> {
        let (_, _, crc) = self.current.as_mut().context("no open section")?;
        crc.update(b);
        self.w.write_all(b)?;
        self.pos += b.len() as u64;
        Ok(())
    }

    fn end(&mut self) -> Result<Section> {
        let (kind, start, crc) = self.current.take().context("no open section")?;
        let s = Section {
            kind,
            flags: 0,
            offset: start,
            len: self.pos - start,
            crc: crc.finish(),
        };
        self.sections.push(s);
        Ok(s)
    }

    fn external(&mut self, s: Section) {
        self.sections.push(s);
    }

    fn finish(mut self) -> Result<u64> {
        let v = Self::version(self.scheme.as_ref());
        ensure!(
            self.sections.len() == SectionKind::required(v).len(),
            "section count mismatch"
        );
        self.sections.sort_by_key(|s| s.kind);
        let header = Header {
            format_version: v,
            fold_mode: FOLD_MODE_ASCII_LOWER,
            gram_len: GRAM_LEN as u32,
            scheme: self.scheme,
            sections: self.sections,
        }
        .encode();
        self.w.seek(SeekFrom::Start(0))?;
        self.w.write_all(&header)?;
        self.w.flush()?;
        Ok(self.pos)
    }
}

//! Query execution: plan, candidate generation, verification, expansion.

use std::ops::Range;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use lanternfish_core::{
    Hit, HitSink, Query, SearchOpts, SearchResult, SearchStats, TruncationReason, stream_hits,
};
use rayon::prelude::*;
use regex::bytes::{Regex, RegexBuilder};
use regex_automata::nfa::thompson::WhichCaptures;
use regex_automata::{Input, meta};
use regex_syntax::hir::{
    Capture, Class, ClassBytes, ClassBytesRange, ClassUnicode, ClassUnicodeRange, Hir, HirKind,
    Repetition,
};
use roaring::RoaringBitmap;

use crate::plan::{GramQuery, has_text_anchors, multi_line_hir, plan_with};
use crate::reader::Index;
use crate::scheme::{AnyScheme, GramKey, GramScheme, TrigramScheme};

/// A doc read for verification: its id, its content (read and checked
/// once) and its matching lines.
type ReadDoc<'a> = (u32, &'a [u8], Vec<LineMatch>);

/// Verifies documents against a query with `regex::bytes`, under the
/// per-line semantics of contracts §3 (lines split on `\n` only, `\r` kept).
///
/// **Cost is linear in the document** (`docs/status/regex-bound.md`). The
/// buffer regex finds candidate lines in the whole document; it is built
/// from the multi-line HIR with `\n` removed from every class, so none of
/// its matches can cross a line. Every search is bounded to a window that
/// ends exactly at a `\n` (or the end of the document), and the window end
/// moves only forward, so each byte is scanned a bounded number of times
/// whatever the pattern (SF-1: a buffer form that spanned lines rescanned
/// to the end of the file once per matching line).
#[derive(Debug, Clone)]
pub struct Verifier {
    /// The effective regex, matched against single lines.
    line: Regex,
    /// The effective regex with `multi_line` and no `\n` in any class, used
    /// to find candidate lines in the buffer. `None` when the query has
    /// `\A`/`\z` anchors, which hold at every line edge per line but only
    /// at the buffer edges here. A meta regex built from the HIR with the
    /// bounded backtracker off: it would clear a visited set sized to the
    /// rest of the window on every search (review M1), so a lazy DFA that
    /// gives up falls back to the PikeVM, whose cost is the bytes it reads.
    buffer: Option<meta::Regex>,
}

/// Compiled-program size limit of both verifier regexes: the server's
/// admission probe uses the same, so an admitted pattern compiles here.
pub const VERIFIER_SIZE_LIMIT: usize = 16 << 20;
/// Lazy-DFA cache limit of both verifier regexes (and the admission probe).
pub const VERIFIER_DFA_SIZE_LIMIT: usize = 8 << 20;

/// One matching line: 1-based number and byte range (without `\n`).
pub type LineMatch = (u64, Range<usize>);

/// The bytes one buffer search may be handed before the window is cut at
/// the next `\n` (a single longer line is one window). It is also the
/// granularity of the stop check: one window, or one line, is the longest
/// span searched without consulting `stop`.
pub const WINDOW_BYTES: usize = 64 << 10;

/// Every documented work counter of one [`Verifier`] pass (tests only read
/// it; it costs a few additions per search).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanWork {
    /// Buffer searches run.
    pub searches: u64,
    /// Per-line confirmations run.
    pub confirms: u64,
    /// The bytes the engine can need per search, summed: from the search
    /// start to the end of the line where the match *ends* (taken from the
    /// match, so a buffer form that crossed lines would show here), or to
    /// the window end when there is no match; plus each confirmed line.
    /// The tests assert it is linear in the document.
    pub bytes: u64,
}

/// `hir` with `\n` removed from every class. A line never contains `\n`,
/// so on line content the result matches exactly where `hir` does; on a
/// buffer, no match of the result crosses a line. A literal holding `\n`
/// (refused by `Query::validate`, kept total here) cannot match inside a
/// line, so it becomes the never-matching class.
pub fn without_newline(hir: &Hir) -> Hir {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => hir.clone(),
        HirKind::Literal(lit) => {
            if lit.0.contains(&b'\n') {
                Hir::fail()
            } else {
                hir.clone()
            }
        }
        HirKind::Class(Class::Bytes(c)) => {
            let mut c = c.clone();
            c.difference(&ClassBytes::new([ClassBytesRange::new(b'\n', b'\n')]));
            Hir::class(Class::Bytes(c))
        }
        HirKind::Class(Class::Unicode(c)) => {
            let mut c = c.clone();
            c.difference(&ClassUnicode::new([ClassUnicodeRange::new('\n', '\n')]));
            Hir::class(Class::Unicode(c))
        }
        HirKind::Repetition(r) => Hir::repetition(Repetition {
            sub: Box::new(without_newline(&r.sub)),
            ..r.clone()
        }),
        HirKind::Capture(c) => Hir::capture(Capture {
            sub: Box::new(without_newline(&c.sub)),
            ..c.clone()
        }),
        HirKind::Concat(hs) => Hir::concat(hs.iter().map(without_newline).collect()),
        HirKind::Alternation(hs) => Hir::alternation(hs.iter().map(without_newline).collect()),
    }
}

/// The engine configuration of [`Verifier`]'s buffer regex.
fn buffer_config() -> meta::Config {
    meta::Config::new()
        .utf8_empty(false)
        .backtrack(false)
        .which_captures(WhichCaptures::Implicit)
        .nfa_size_limit(Some(VERIFIER_SIZE_LIMIT))
        .hybrid_cache_capacity(VERIFIER_DFA_SIZE_LIMIT)
}

impl Verifier {
    /// Compile the verifier for a validated query.
    pub fn new(query: &Query) -> Result<Self> {
        let eff = query.effective_regex();
        let line = RegexBuilder::new(&eff)
            .size_limit(VERIFIER_SIZE_LIMIT)
            .dfa_size_limit(VERIFIER_DFA_SIZE_LIMIT)
            .build()
            .with_context(|| format!("compiling {eff:?}"))?;
        let hir = multi_line_hir(query)?;
        let buffer = if has_text_anchors(&hir) {
            None
        } else {
            Some(
                meta::Builder::new()
                    .configure(buffer_config())
                    .build_from_hir(&without_newline(&hir))
                    .with_context(|| format!("compiling {eff:?} (buffer form)"))?,
            )
        };
        Ok(Verifier { line, buffer })
    }

    /// Every matching line of `content`, ascending.
    pub fn matching_lines(&self, content: &[u8], out: &mut Vec<LineMatch>) {
        self.scan(
            content,
            out,
            &|| false,
            WINDOW_BYTES,
            &mut ScanWork::default(),
        );
    }

    /// The matches in one matching line (`line`, without its `\n`):
    /// the non-overlapping leftmost matches of the per-line regex, the one
    /// that confirms every reported line ([`Verifier::scan`]), as byte
    /// ranges of `line`, ascending. Empty matches (`^`, `x*`) are left
    /// out, and the search stops at the first match starting at or past
    /// `limit` (a caller that shows only a prefix of the line passes its
    /// length; `usize::MAX` for all). Linear in `line` (the regex crate's
    /// guarantee); no match after the first one past `limit` is sought.
    pub fn match_spans(&self, line: &[u8], limit: usize, out: &mut Vec<Range<usize>>) {
        out.extend(
            self.line
                .find_iter(line)
                .take_while(|m| m.start() < limit)
                .filter(|m| m.start() < m.end())
                .map(|m| m.range()),
        );
    }

    /// [`Verifier::matching_lines`], consulting `stop` before each window
    /// (and every [`WINDOW_BYTES`] of lines on the per-line path). `false`:
    /// stopped early, and `out` holds only a prefix of the answer, which
    /// the caller must discard.
    pub fn matching_lines_until(
        &self,
        content: &[u8],
        out: &mut Vec<LineMatch>,
        stop: &dyn Fn() -> bool,
    ) -> bool {
        self.scan(content, out, stop, WINDOW_BYTES, &mut ScanWork::default())
    }

    /// The scan with an explicit window size (tests use tiny windows so
    /// every boundary case is reached) and its work counters.
    #[doc(hidden)]
    pub fn scan_with(
        &self,
        content: &[u8],
        out: &mut Vec<LineMatch>,
        stop: &dyn Fn() -> bool,
        window: usize,
    ) -> (bool, ScanWork) {
        let mut work = ScanWork::default();
        let done = self.scan(content, out, stop, window, &mut work);
        (done, work)
    }

    /// With the buffer regex: the leftmost buffer match from `pos` starts
    /// on the first line at or after `pos` that holds a per-line match.
    /// On line content the buffer form matches exactly where the per-line
    /// regex does (no class holds `\n`, and `^`, `$`, `\b`, `\B` agree at
    /// a `\n` and at a haystack edge), and every search starts at a line
    /// start and ends at a line end, so lines before the match hold none
    /// and are skipped safely. The line is still confirmed with the
    /// per-line regex.
    fn scan(
        &self,
        content: &[u8],
        out: &mut Vec<LineMatch>,
        stop: &dyn Fn() -> bool,
        window: usize,
        work: &mut ScanWork,
    ) -> bool {
        let window = window.max(1);
        let Some(buf_re) = &self.buffer else {
            let mut since_check = usize::MAX;
            for (n, l) in lanternfish_core::split_lines(content) {
                if since_check >= window {
                    if stop() {
                        return false;
                    }
                    since_check = 0;
                }
                since_check = since_check.saturating_add(l.len() + 1);
                work.confirms += 1;
                work.bytes += l.len() as u64;
                if self.line.is_match(l) {
                    let start = l.as_ptr() as usize - content.as_ptr() as usize;
                    out.push((n, start..start + l.len()));
                }
            }
            return true;
        };
        let len = content.len();
        let mut pos = 0usize; // always a line start
        let mut end = 0usize; // window end: a `\n` index, or `len`
        let mut counted = 0usize; // bytes before `counted` have been line-counted
        let mut line_no: u64 = 1;
        while pos < len {
            if end <= pos {
                if stop() {
                    return false;
                }
                let from = pos.saturating_add(window).min(len);
                end = memchr::memchr(b'\n', &content[from..]).map_or(len, |i| from + i);
            }
            work.searches += 1;
            let Some(m) = buf_re.find(Input::new(&content[..end]).span(pos..end)) else {
                work.bytes += (end - pos) as u64;
                pos = end + 1;
                continue;
            };
            let q = m.start();
            let line_start = memchr::memrchr(b'\n', &content[pos..q]).map_or(pos, |i| pos + i + 1);
            let line_end = memchr::memchr(b'\n', &content[q..end]).map_or(end, |i| q + i);
            // The forward scan read at least to the match end and at most
            // to the end of the line it ends on (no thread survives a
            // `\n`); count the latter, from the match itself.
            let e = m.end().max(q);
            work.bytes +=
                (memchr::memchr(b'\n', &content[e..end]).map_or(end, |i| e + i) - pos) as u64;
            line_no += memchr::memchr_iter(b'\n', &content[counted..line_start]).count() as u64;
            counted = line_start;
            work.confirms += 1;
            work.bytes += (line_end - line_start) as u64;
            if self.line.is_match(&content[line_start..line_end]) {
                out.push((line_no, line_start..line_end));
            }
            pos = line_end + 1;
        }
        true
    }
}

/// First batch size for parallel verification in top-k mode (keeps over-scan
/// small for broad queries).
const TOPK_CHUNK: usize = 64;
/// Chunk size in exhaustive mode (bounds budget-check latency).
const EXHAUSTIVE_CHUNK: usize = 4096;

/// The sizes of the top-k verification batches (`docs/design/topk-chunk.md`):
/// `first`, then times `growth` after each batch, capped at `max`. A growth
/// of 1 is a fixed batch size.
///
/// The schedule only decides when docs are verified, never which ones are
/// consumed: the consume loop walks candidates in order and stops at the
/// (k+1)th group whatever the batching, so every schedule gives the same
/// answer, truncation, errors and stats (a budget stop aside).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TopkSchedule {
    first: usize,
    growth: usize,
    max: usize,
}

impl TopkSchedule {
    /// The schedule [`Index::search`] uses: 64, 128, ..., 2048, then 4096
    /// docs per batch. A full scan takes at most 6 more rounds than
    /// exhaustive mode; after consuming a prefix of P docs at most
    /// `min(P + 64, 4096)` more are verified.
    pub(crate) const DEFAULT: Self = Self::new(TOPK_CHUNK, 2, EXHAUSTIVE_CHUNK);

    /// A schedule; sizes below 1 are raised to 1 and `max` to `first`.
    pub(crate) const fn new(first: usize, growth: usize, max: usize) -> Self {
        let first = if first == 0 { 1 } else { first };
        TopkSchedule {
            first,
            growth: if growth == 0 { 1 } else { growth },
            max: if max < first { first } else { max },
        }
    }

    /// Fixed batches of `n` docs.
    pub(crate) const fn fixed(n: usize) -> Self {
        Self::new(n, 1, n)
    }

    /// `cands` split into consecutive batches by this schedule.
    fn batches(self, cands: &[u32]) -> Batches<'_> {
        Batches {
            rest: cands,
            next: self.first,
            schedule: self,
        }
    }
}

/// Iterator over the batches of a [`TopkSchedule`].
struct Batches<'a> {
    rest: &'a [u32],
    next: usize,
    schedule: TopkSchedule,
}

impl<'a> Iterator for Batches<'a> {
    type Item = &'a [u32];

    fn next(&mut self) -> Option<&'a [u32]> {
        if self.rest.is_empty() {
            return None;
        }
        let (batch, rest) = self.rest.split_at(self.next.min(self.rest.len()));
        self.rest = rest;
        self.next = self
            .next
            .saturating_mul(self.schedule.growth)
            .min(self.schedule.max);
        Some(batch)
    }
}

/// Everything a search needs after planning.
struct Prepared {
    verifier: Verifier,
    cands: Vec<u32>,
    repo_mask: Option<Vec<bool>>,
}

impl Index {
    /// Validate, resolve the repo filter, plan and evaluate the candidates.
    /// `None` when the repo filter matches no indexed repo (empty answer).
    fn prepare(&self, query: &Query, stats: &mut SearchStats) -> Result<Option<Prepared>> {
        query.validate()?;

        // Repo filter (C10): resolve to repo indices and a doc bitmap.
        let repo_mask: Option<Vec<bool>> = query.filters.repo.as_ref().map(|wanted| {
            let mut mask = vec![false; self.meta().repos.len()];
            for r in wanted {
                if let Some(i) = self.repo_index(r) {
                    mask[i as usize] = true;
                }
            }
            mask
        });
        if let Some(mask) = &repo_mask
            && !mask.iter().any(|&b| b)
        {
            stats.candidates = Some(0);
            return Ok(None);
        }

        let verifier = Verifier::new(query)?;
        let plan_started = Instant::now();
        let hir = query.hir()?;
        // Plan with the scheme recorded in the index (G1: same fold, table
        // and max_ngram_len on both sides).
        let planned = self.plan_and_eval(&hir)?;
        let mut cands = planned.cands;
        stats.planning = Some(plan_started.elapsed());
        stats
            .extra
            .insert("plan_grams".into(), serde_json::json!(planned.grams));
        stats
            .extra
            .insert("full_scan".into(), serde_json::json!(planned.full_scan));
        stats.extra.insert(
            "gram_scheme".into(),
            serde_json::json!(self.scheme().name()),
        );

        if let Some(mask) = &repo_mask {
            let mut allowed = RoaringBitmap::new();
            for (i, _) in mask.iter().enumerate().filter(|(_, b)| **b) {
                allowed |= self.repo_docs(i as u32);
            }
            cands = Some(match cands {
                None => allowed.iter().collect(),
                Some(mut v) => {
                    v.retain(|d| allowed.contains(*d));
                    v
                }
            });
        }
        let cands: Vec<u32> = cands.unwrap_or_else(|| (0..self.n_docs()).collect());
        stats.candidates = Some(cands.len() as u64);
        Ok(Some(Prepared {
            verifier,
            cands,
            repo_mask,
        }))
    }

    /// Run a query. See [`lanternfish_core::Engine::search`] for the contract.
    pub fn search(&self, query: &Query, opts: &SearchOpts) -> Result<SearchResult> {
        self.search_with(query, opts, TopkSchedule::DEFAULT)
    }

    /// [`Index::search`] with an explicit top-k batch schedule (exhaustive
    /// mode always uses [`EXHAUSTIVE_CHUNK`] batches).
    pub(crate) fn search_with(
        &self,
        query: &Query,
        opts: &SearchOpts,
        schedule: TopkSchedule,
    ) -> Result<SearchResult> {
        self.search_impl(query, opts, schedule, &|doc| self.content(doc))
    }

    /// The body of [`Index::search_with`]; `read` reads a doc's content
    /// (a seam for fault-injection tests).
    fn search_impl<'s>(
        &'s self,
        query: &Query,
        opts: &SearchOpts,
        schedule: TopkSchedule,
        read: &(dyn Fn(u32) -> Result<&'s [u8]> + Sync),
    ) -> Result<SearchResult> {
        let started = Instant::now();
        // TODO: the budget is only checked between verification chunks, not during
        // planning or postings evaluation; a 4096-doc chunk can overshoot it.
        // TODO: `Collapse::Repo` is reserved and currently treated as `None`.
        let deadline = opts.budget.map(|b| started + b);
        let k = opts.effective_k(query);
        let mut stats = SearchStats::default();
        let Some(Prepared {
            verifier,
            cands,
            repo_mask,
        }) = self.prepare(query, &mut stats)?
        else {
            stats.elapsed = started.elapsed();
            return Ok(SearchResult::complete(Vec::new(), stats));
        };

        let schedule = if k.is_some() {
            schedule
        } else {
            TopkSchedule::fixed(EXHAUSTIVE_CHUNK)
        };
        let mut expander = self.expander()?;
        let mut doc_occs = Vec::new();
        let mut hits = Vec::new();
        let mut groups = 0usize;
        let mut matched_docs = 0u64;
        let mut bytes_scanned = 0u64;
        let mut truncation = None;
        let mut rounds = 0u64;
        let mut verified_docs = 0u64;
        'outer: for batch in schedule.batches(&cands) {
            if let Some(d) = deadline
                && Instant::now() >= d
            {
                truncation = Some(TruncationReason::Budget);
                break;
            }
            rounds += 1;
            verified_docs += batch.len() as u64;
            // Each doc is read (and its sum checked) once; the slice is
            // kept for the line text.
            let verified: Vec<Result<ReadDoc<'_>>> = batch
                .par_iter()
                .map(|&doc| {
                    let content = read(doc)?;
                    let mut lines = Vec::new();
                    verifier.matching_lines(content, &mut lines);
                    Ok((doc, content, lines))
                })
                .collect();
            for v in verified {
                let (doc, content, lines) = v?;
                bytes_scanned += content.len() as u64;
                if lines.is_empty() {
                    continue;
                }
                matched_docs += 1;
                doc_occs.clear();
                expander.occurrences(doc, &mut doc_occs)?;
                for &(rf, path) in &doc_occs {
                    let rm = self
                        .meta()
                        .refs
                        .get(rf as usize)
                        .context("ref index out of range")?;
                    if let Some(mask) = &repo_mask
                        && !mask[rm.repo as usize]
                    {
                        continue;
                    }
                    if let Some(k) = k
                        && groups >= k
                    {
                        truncation = Some(TruncationReason::KLimit);
                        break 'outer;
                    }
                    groups += 1;
                    let repo = &self.meta().repos[rm.repo as usize];
                    let path = self
                        .meta()
                        .paths
                        .get(path as usize)
                        .context("path index out of range")?;
                    for (n, range) in &lines {
                        hits.push(Hit {
                            repo: repo.clone(),
                            ref_name: rm.name.clone(),
                            path: path.clone(),
                            line_number: *n,
                            line_text: opts.include_line_text.then(|| {
                                String::from_utf8_lossy(&content[range.clone()]).into_owned()
                            }),
                        });
                    }
                }
            }
        }
        stats.matched_docs = Some(matched_docs);
        stats.bytes_scanned = Some(bytes_scanned);
        stats
            .extra
            .insert("groups".into(), serde_json::json!(groups));
        if k.is_some() {
            // The parallel work behind the answer: `verified_docs` counts
            // docs verified, including any past the cut.
            stats
                .extra
                .insert("topk_rounds".into(), serde_json::json!(rounds));
            stats
                .extra
                .insert("verified_docs".into(), serde_json::json!(verified_docs));
        }
        stats.elapsed = started.elapsed();
        Ok(match truncation {
            None => SearchResult::complete(hits, stats),
            Some(r) => SearchResult::truncated(hits, r, stats),
        })
    }

    /// Run a query and stream its answer into `sink` in canonical order
    /// ([`lanternfish_core::Engine::search_stream`]).
    ///
    /// Exhaustive mode never builds a [`Hit`]: matched documents keep only
    /// their matching line numbers (once per unique blob, however many
    /// occurrences share it), occurrences are sorted by their canonical
    /// `(repo, ref, path)` rank ([`Index::canonical_ranks`]), and each group
    /// is streamed from its blob's line list. Top-k answers are at most k
    /// groups; they go through [`Index::search`].
    pub fn search_stream(
        &self,
        query: &Query,
        opts: &SearchOpts,
        sink: &mut dyn HitSink,
    ) -> Result<SearchResult> {
        if opts.effective_k(query).is_some() {
            let mut r = self.search(query, opts)?;
            stream_hits(std::mem::take(&mut r.hits), sink)?;
            return Ok(r);
        }
        let started = Instant::now();
        let deadline = opts.budget.map(|b| started + b);
        let mut stats = SearchStats::default();
        let Some(Prepared {
            verifier,
            cands,
            repo_mask,
        }) = self.prepare(query, &mut stats)?
        else {
            stats.elapsed = started.elapsed();
            return Ok(SearchResult::complete(Vec::new(), stats));
        };
        let (ref_rank, path_rank) = self.canonical_ranks();
        let mut expander = self.expander()?;
        let mut doc_occs = Vec::new();
        // Matched docs' line numbers, and (rank, ref, path, matched index)
        // per visible occurrence.
        let mut doc_lines: Vec<Vec<u64>> = Vec::new();
        let mut occs: Vec<(u64, u32, u32, u32)> = Vec::new();
        let mut bytes_scanned = 0u64;
        let mut truncation = None;
        for batch in cands.chunks(EXHAUSTIVE_CHUNK) {
            if let Some(d) = deadline
                && Instant::now() >= d
            {
                truncation = Some(TruncationReason::Budget);
                break;
            }
            let verified: Vec<Result<(u32, u64, Vec<LineMatch>)>> = batch
                .par_iter()
                .map(|&doc| {
                    let content = self.content(doc)?;
                    let mut lines = Vec::new();
                    verifier.matching_lines(content, &mut lines);
                    Ok((doc, content.len() as u64, lines))
                })
                .collect();
            for v in verified {
                let (doc, scanned, lines) = v?;
                bytes_scanned += scanned;
                if lines.is_empty() {
                    continue;
                }
                let at = u32::try_from(doc_lines.len()).context("too many matched docs")?;
                doc_occs.clear();
                expander.occurrences(doc, &mut doc_occs)?;
                for &(rf, path) in &doc_occs {
                    let rm = self
                        .meta()
                        .refs
                        .get(rf as usize)
                        .context("ref index out of range")?;
                    if let Some(mask) = &repo_mask
                        && !mask[rm.repo as usize]
                    {
                        continue;
                    }
                    let rr = *ref_rank
                        .get(rf as usize)
                        .context("ref index out of range")?;
                    let pr = *path_rank
                        .get(path as usize)
                        .context("path index out of range")?;
                    occs.push(((u64::from(rr) << 32) | u64::from(pr), rf, path, at));
                }
                doc_lines.push(lines.into_iter().map(|(n, _)| n).collect());
            }
        }
        occs.par_sort_unstable();
        let meta = self.meta();
        for &(_, rf, path, at) in &occs {
            let rm = &meta.refs[rf as usize];
            sink.group(
                &meta.repos[rm.repo as usize],
                &rm.name,
                &meta.paths[path as usize],
                &doc_lines[at as usize],
            )?;
        }
        stats.matched_docs = Some(doc_lines.len() as u64);
        stats.bytes_scanned = Some(bytes_scanned);
        stats
            .extra
            .insert("groups".into(), serde_json::json!(occs.len()));
        stats
            .extra
            .insert("streamed".into(), serde_json::json!(true));
        stats.elapsed = started.elapsed();
        Ok(match truncation {
            None => SearchResult::complete(Vec::new(), stats),
            Some(r) => SearchResult::truncated(Vec::new(), r, stats),
        })
    }
}

/// A plan evaluated against an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    /// Candidate docs (`None` = all).
    pub cands: Option<Vec<u32>>,
    /// Gram leaves in the plan.
    pub grams: usize,
    /// The plan was [`GramQuery::All`].
    pub full_scan: bool,
}

impl Index {
    /// Plan `hir` with the scheme recorded in this index's header and
    /// evaluate it to candidates. This is the only sound way to plan against
    /// an index: G1 needs the same fold, weight table and `max_ngram_len` on
    /// the query side as on the build side.
    pub fn plan_and_eval(&self, hir: &regex_syntax::hir::Hir) -> Result<Planned> {
        match self.scheme() {
            AnyScheme::Trigram => self.plan_and_eval_unchecked(&TrigramScheme, hir),
            AnyScheme::Sparse(s) => self.plan_and_eval_unchecked(s, hir),
        }
    }

    /// As [`Index::plan_and_eval`] with an explicit scheme, which must be the
    /// index's own: same `scheme_id`, `table_hash` and `max_gram_len`. A
    /// foreign scheme (another table or max length) would plan grams the
    /// index never emitted and silently drop matching documents, so it is an
    /// error.
    pub fn plan_and_eval_with<S: GramScheme>(
        &self,
        scheme: &S,
        hir: &regex_syntax::hir::Hir,
    ) -> Result<Planned>
    where
        S::Key: GramKey,
    {
        let own = self.scheme();
        ensure!(
            scheme.scheme_id() == own.scheme_id()
                && scheme.table_hash() == own.table_hash()
                && scheme.max_gram_len() == own.max_gram_len(),
            "query scheme (id {}, table {:016x}, max_ngram_len {}) does not match the \
             index's {} (planning with it could miss matches)",
            scheme.scheme_id(),
            scheme.table_hash(),
            scheme.max_gram_len(),
            own.describe()
        );
        self.plan_and_eval_unchecked(scheme, hir)
    }

    fn plan_and_eval_unchecked<S: GramScheme>(
        &self,
        scheme: &S,
        hir: &regex_syntax::hir::Hir,
    ) -> Result<Planned>
    where
        S::Key: GramKey,
    {
        let gq = plan_with(scheme, hir);
        Ok(Planned {
            cands: self.eval(&gq)?,
            grams: gq.gram_count(),
            full_scan: gq == GramQuery::All,
        })
    }
}

/// Format a duration for CLI output (milliseconds, 3 decimals).
pub fn fmt_ms(d: Duration) -> String {
    format!("{:.3} ms", d.as_secs_f64() * 1e3)
}

#[cfg(test)]
mod tests {
    //! Differential tests of the top-k batch schedule: every schedule must
    //! give the same answer, truncation, errors and stats as today's fixed
    //! 64-doc batches, and that answer must be the first k groups of the
    //! exhaustive answer in walk order (`docs/design/topk-chunk.md`,
    //! invariants 1-6).

    use std::collections::BTreeMap;
    use std::path::Path;

    use anyhow::{Result, bail};
    use lanternfish_core::{
        BlobKey, Engine, Filters, Hit, HitSet, Query, QueryClass, SearchOpts, SearchResult,
        TruncationReason, fixtures,
    };
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    use super::{EXHAUSTIVE_CHUNK, TOPK_CHUNK, TopkSchedule};
    use crate::{Index, IndexBuilder, SpikeEngine};

    /// `extra` keys that may legitimately differ between schedules.
    const SCHEDULE_KEYS: [&str; 2] = ["topk_rounds", "verified_docs"];

    /// Everything a schedule must not change: hits in order (with line
    /// text), completeness, truncation, and the non-timing stats.
    type Answer = (
        Vec<(String, String, String, u64, Option<String>)>,
        bool,
        Option<TruncationReason>,
        [Option<u64>; 3],
        BTreeMap<String, serde_json::Value>,
    );

    fn answer(r: &SearchResult) -> Answer {
        let mut extra = r.stats.extra.clone();
        for k in SCHEDULE_KEYS {
            extra.remove(k);
        }
        (
            r.hits.iter().map(hit_key).collect(),
            r.complete,
            r.truncation_reason.clone(),
            [
                r.stats.candidates,
                r.stats.matched_docs,
                r.stats.bytes_scanned,
            ],
            extra,
        )
    }

    fn hit_key(h: &Hit) -> (String, String, String, u64, Option<String>) {
        (
            h.repo.clone(),
            h.ref_name.clone(),
            h.path.clone(),
            h.line_number,
            h.line_text.clone(),
        )
    }

    /// The schedules compared against the oracle ([`TopkSchedule::fixed`]
    /// of [`TOPK_CHUNK`], today's behaviour). The small geometric ones make
    /// growth and the cap run on a corpus of a few hundred candidates.
    fn schedules() -> Vec<TopkSchedule> {
        vec![
            TopkSchedule::DEFAULT,
            TopkSchedule::fixed(1),
            TopkSchedule::fixed(3),
            TopkSchedule::fixed(7),
            TopkSchedule::fixed(usize::MAX),
            TopkSchedule::new(TOPK_CHUNK, 2, EXHAUSTIVE_CHUNK),
            TopkSchedule::new(TOPK_CHUNK, 4, EXHAUSTIVE_CHUNK),
            TopkSchedule::new(1, 2, 16),
            TopkSchedule::new(3, 3, 50),
            TopkSchedule::new(0, 0, 0),
        ]
    }

    fn oracle() -> TopkSchedule {
        TopkSchedule::fixed(TOPK_CHUNK)
    }

    fn topk(k: usize) -> SearchOpts {
        SearchOpts {
            k: Some(k),
            include_line_text: true,
            ..Default::default()
        }
    }

    /// Hits split into groups: runs of one `(repo, ref, path)`.
    fn groups(hits: &[Hit]) -> Vec<&[Hit]> {
        let mut out = Vec::new();
        let mut start = 0;
        for i in 1..=hits.len() {
            if i == hits.len()
                || (&hits[i].repo, &hits[i].ref_name, &hits[i].path)
                    != (&hits[start].repo, &hits[start].ref_name, &hits[start].path)
            {
                if i > start {
                    out.push(&hits[start..i]);
                }
                start = i;
            }
        }
        out
    }

    /// Tallies proving the differential runs were not vacuous.
    #[derive(Debug, Default)]
    struct Tally {
        runs: usize,
        klimit: usize,
        complete: usize,
        cut_inside_blob: usize,
        big_scans: usize,
    }

    /// Run `q` at `k` under the oracle and every schedule; check they agree
    /// and that the oracle is the first `k` groups of the exhaustive answer
    /// (walk order) and sound against it as a set.
    fn check(index: &Index, q: &Query, k: usize, exh: &SearchResult, tally: &mut Tally) {
        let want = index.search_with(q, &topk(k), oracle()).unwrap();
        let exh_groups = groups(&exh.hits);
        let prefix: Vec<_> = exh_groups
            .iter()
            .take(k)
            .flat_map(|g| g.iter().map(hit_key))
            .collect();
        assert_eq!(
            want.hits.iter().map(hit_key).collect::<Vec<_>>(),
            prefix,
            "{} k={k}: not the exhaustive prefix",
            q.pattern
        );
        let more = exh_groups.len() > k;
        assert_eq!(want.complete, !more, "{} k={k}", q.pattern);
        assert_eq!(
            want.truncation_reason,
            more.then_some(TruncationReason::KLimit),
            "{} k={k}",
            q.pattern
        );
        let truth: HitSet = exh.hits.iter().cloned().collect();
        let got: HitSet = want.hits.iter().cloned().collect();
        let chk = HitSet::check_topk(&truth, &got, k);
        assert!(chk.is_sound(), "{} k={k}: {chk:?}", q.pattern);

        if more {
            tally.klimit += 1;
            if exh_groups[k - 1][0].path == exh_groups[k][0].path {
                tally.cut_inside_blob += 1;
            }
        } else {
            tally.complete += 1;
        }
        if want.stats.candidates.unwrap_or(0) > 300 {
            tally.big_scans += 1;
        }

        let want = answer(&want);
        for s in schedules() {
            let got = index.search_with(q, &topk(k), s).unwrap();
            assert_eq!(answer(&got), want, "{} k={k} {s:?}", q.pattern);
            tally.runs += 1;
        }
        check_overscan(index, q, k);
    }

    /// A schedule stat; absent (0) only when the repo filter matched no
    /// indexed repo and nothing was planned.
    fn extra_u64(r: &SearchResult, key: &str) -> u64 {
        match r.stats.extra.get(key) {
            Some(v) => v.as_u64().unwrap(),
            None => {
                assert_eq!(r.stats.candidates, Some(0), "{key} missing");
                0
            }
        }
    }

    /// The default schedule's over-scan stays within the design bound:
    /// after a consumed prefix of P docs (measured with 1-doc batches,
    /// where verified = consumed) at most `min(N, P + min(P + 64, 4096))`
    /// docs are verified, and a full scan verifies exactly N.
    fn check_overscan(index: &Index, q: &Query, k: usize) {
        let one = index
            .search_with(q, &topk(k), TopkSchedule::fixed(1))
            .unwrap();
        let p = extra_u64(&one, "verified_docs");
        assert_eq!(extra_u64(&one, "topk_rounds"), p);
        let r = index.search(q, &topk(k)).unwrap();
        let n = r.stats.candidates.unwrap_or(0);
        let v = extra_u64(&r, "verified_docs");
        let bound = n.min(p + (p + TOPK_CHUNK as u64).min(EXHAUSTIVE_CHUNK as u64));
        assert!(
            v >= p && v <= bound,
            "{} k={k}: verified {v}, prefix {p}, bound {bound}",
            q.pattern
        );
        assert!(v >= r.stats.matched_docs.unwrap_or(0));
        if r.complete {
            assert_eq!((p, v), (n, n), "{} k={k}", q.pattern);
        }
        let rounds = TopkSchedule::DEFAULT
            .batches(&vec![0; usize::try_from(v).unwrap()])
            .count() as u64;
        assert_eq!(extra_u64(&r, "topk_rounds"), rounds, "{} k={k}", q.pattern);
    }

    #[test]
    fn exhaustive_mode_adds_no_schedule_stats() {
        let c = corpus(0x709C_0003, 50);
        let r = c
            .index
            .search(&query("line", false, true), &SearchOpts::exhaustive())
            .unwrap();
        for key in SCHEDULE_KEYS {
            assert!(!r.stats.extra.contains_key(key), "{key}");
        }
    }

    /// Every k worth checking for an answer of `n` groups.
    fn ks(n: usize, rng: &mut ChaCha8Rng) -> Vec<usize> {
        let mut ks = vec![
            1,
            2,
            3,
            5,
            8,
            63,
            64,
            65,
            100,
            n.saturating_sub(1),
            n,
            n + 1,
        ];
        for _ in 0..4 {
            ks.push(rng.random_range(1..=n + 2));
        }
        ks.retain(|&k| k >= 1);
        ks.sort_unstable();
        ks.dedup();
        ks
    }

    const WORDS: [&str; 8] = [
        "alpha", "beta", "gamma", "delta", "Err", "nil", "foo_bar", "Kelvin",
    ];

    struct Corpus {
        _dir: tempfile::TempDir,
        index: Index,
    }

    /// `n` unique docs, each placed at 1-4 `(repo, ref, path)` occurrences
    /// (often the same path on several refs), with rare tokens in a few.
    fn corpus(seed: u64, n: usize) -> Corpus {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let dir = tempfile::tempdir().unwrap();
        let repos = ["h/r0", "h/r1", "h/r2"];
        let refs = ["refs/heads/main", "refs/tags/v1", "refs/heads/dev"];
        let mut b = IndexBuilder::new(dir.path(), lanternfish_core::SkipRules::LEGACY_D2).unwrap();
        for r in repos {
            b.add_repo(r);
        }
        for i in 0..n {
            let mut doc = String::new();
            for _ in 0..rng.random_range(1..8) {
                let a = WORDS[rng.random_range(0..WORDS.len())];
                let c = WORDS[rng.random_range(0..WORDS.len())];
                doc.push_str(&format!("line {a} {c}\n"));
                if rng.random_bool(0.02) {
                    doc.push_str(&format!("RARE_{} here\n", rng.random_range(0..4)));
                }
            }
            doc.push_str(&format!("doc {i}\n"));
            let key = BlobKey::sha1(&format!("{i:040x}")).unwrap();
            b.add_doc(&key, doc.as_bytes()).unwrap();
            let mut seen = Vec::new();
            for j in 0..rng.random_range(1..=4usize) {
                let repo = repos[rng.random_range(0..repos.len())];
                let rf = refs[j % refs.len()];
                let path = if rng.random_bool(0.7) {
                    format!("dir{}/f{i}.txt", i % 5)
                } else {
                    format!("alt/f{i}_{j}.txt")
                };
                if seen.contains(&(repo, rf, path.clone())) {
                    continue;
                }
                b.add_occurrence(repo, rf, &path, &key).unwrap();
                seen.push((repo, rf, path));
            }
        }
        b.finish("test", "topk").unwrap();
        let index = Index::open(dir.path(), Some("test")).unwrap();
        Corpus { _dir: dir, index }
    }

    fn query(pattern: &str, is_regex: bool, case_sensitive: bool) -> Query {
        let q = Query {
            id: "q".into(),
            class: QueryClass::C1,
            pattern: pattern.into(),
            is_regex,
            case_sensitive,
            filters: Filters::default(),
            k: None,
        };
        q.validate().unwrap();
        q
    }

    #[test]
    fn batches_follow_the_schedule_and_cover_the_input() {
        let cands: Vec<u32> = (0..10_000).collect();
        for n in [0usize, 1, 63, 64, 65, 4031, 4032, 4033, 10_000] {
            let c = &cands[..n];
            for (s, sizes) in [
                (TopkSchedule::fixed(64), vec![64usize; 200]),
                (
                    TopkSchedule::new(64, 2, 4096),
                    [64, 128, 256, 512, 1024, 2048]
                        .into_iter()
                        .chain(std::iter::repeat_n(4096, 10))
                        .collect(),
                ),
                (TopkSchedule::new(3, 3, 50), {
                    let mut v = vec![3, 9, 27];
                    v.extend(std::iter::repeat_n(50, 300));
                    v
                }),
                (TopkSchedule::new(0, 0, 0), vec![1; 10_000]),
            ] {
                let got: Vec<&[u32]> = s.batches(c).collect();
                assert_eq!(got.concat(), c, "n={n} {s:?}");
                assert!(got.iter().all(|b| !b.is_empty()), "n={n} {s:?}");
                let lens: Vec<usize> = got.iter().map(|b| b.len()).collect();
                let last = lens.len().saturating_sub(1);
                assert_eq!(lens[..last], sizes[..last], "n={n} {s:?}");
                if let Some(&l) = lens.last() {
                    assert!(l <= sizes[last], "n={n} {s:?}");
                }
            }
        }
        // Huge sizes and growth saturate instead of overflowing.
        let s = TopkSchedule::new(usize::MAX / 2, usize::MAX, usize::MAX);
        assert_eq!(s.batches(&cands).count(), 1);
        assert_eq!(TopkSchedule::new(10, 2, 5), TopkSchedule::new(10, 2, 10));
    }

    #[test]
    fn every_schedule_matches_fixed_64_on_a_synthetic_corpus() {
        let c = corpus(0x709C_0001, 700);
        let mut rng = ChaCha8Rng::seed_from_u64(7);
        let qs = [
            query("alpha", false, true),
            query("Err", false, true),
            query("kelvin", false, false),
            query("RARE_", false, true),
            query("RARE_2", false, true),
            query("[0-9]{9}", true, true),
            query(r"^line [a-z]+ gamma$", true, true),
            query(r"foo_bar\b", true, true),
            query(r"doc 1[0-9]$", true, true),
            query("e", false, true),
        ];
        let filters: [Option<&[&str]>; 4] = [
            None,
            Some(&["h/r0"]),
            Some(&["h/r1", "h/r2"]),
            Some(&["h/missing"]),
        ];
        let mut tally = Tally::default();
        for q in &qs {
            for f in filters {
                let mut q = q.clone();
                q.filters.repo = f.map(|f| f.iter().map(|s| (*s).to_owned()).collect());
                let exh = c.index.search(&q, &SearchOpts::exhaustive()).unwrap();
                assert!(exh.complete);
                for k in ks(groups(&exh.hits).len(), &mut rng) {
                    check(&c.index, &q, k, &exh, &mut tally);
                }
            }
        }
        eprintln!("{tally:?}");
        assert!(tally.klimit > 50, "{tally:?}");
        assert!(tally.complete > 50, "{tally:?}");
        assert!(tally.cut_inside_blob > 5, "{tally:?}");
        assert!(tally.big_scans > 50, "{tally:?}");
    }

    #[test]
    fn every_schedule_matches_fixed_64_on_golden_fixtures() {
        let dir = tempfile::tempdir().unwrap();
        let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
        let index_dir = dir.path().join("index");
        std::fs::create_dir_all(&index_dir).unwrap();
        SpikeEngine::legacy_d2().index(&m, &index_dir).unwrap();
        let index = Index::open(&index_dir, None).unwrap();
        let mut rng = ChaCha8Rng::seed_from_u64(11);
        let mut tally = Tally::default();
        let cases = fixtures::golden().unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let q = &case.query;
            let exh = index.search(q, &SearchOpts::exhaustive()).unwrap();
            assert!(exh.complete, "{}", q.id);
            let mut ks = ks(groups(&exh.hits).len(), &mut rng);
            ks.extend(q.k);
            for k in ks {
                check(&index, q, k, &exh, &mut tally);
            }
        }
        eprintln!("{tally:?}");
        assert!(tally.klimit > 0 && tally.complete > 0, "{tally:?}");
    }

    /// A doc that fails to read surfaces as an error under every schedule
    /// when it lies before the cut, and never when it lies past it (even
    /// though a large batch verifies it).
    #[test]
    fn read_errors_surface_only_before_the_cut() {
        let c = corpus(0x709C_0002, 700);
        let q = query("line", false, true);
        let cands = {
            let mut stats = lanternfish_core::SearchStats::default();
            c.index.prepare(&q, &mut stats).unwrap().unwrap().cands
        };
        assert!(cands.len() > 300, "{}", cands.len());
        let (first, last) = (cands[0], *cands.last().unwrap());
        let read_failing = |bad: u32| {
            let index = &c.index;
            move |doc: u32| -> Result<&[u8]> {
                if doc == bad {
                    bail!("injected read failure for doc {doc}");
                }
                index.content(doc)
            }
        };
        let k = 2;
        let clean = answer(&c.index.search_with(&q, &topk(k), oracle()).unwrap());
        assert!(!clean.1, "the k=2 answer must be cut early");
        for s in schedules() {
            let read = read_failing(last);
            let r = c
                .index
                .search_impl(&q, &topk(k), s, &read)
                .unwrap_or_else(|e| panic!("{s:?}: error past the cut surfaced: {e}"));
            assert_eq!(answer(&r), clean, "{s:?}");

            let read = read_failing(first);
            let e = c
                .index
                .search_impl(&q, &topk(k), s, &read)
                .expect_err("error before the cut must surface");
            assert!(e.to_string().contains("injected"), "{s:?}: {e}");
        }
        // Exhaustive mode reads everything, so the late failure surfaces.
        let read = read_failing(last);
        assert!(
            c.index
                .search_impl(&q, &SearchOpts::exhaustive(), oracle(), &read)
                .is_err()
        );
    }

    /// The differential check over a seeded random sample of the T0 query
    /// set against a built T0 index. Needs data outside the repo, so it is
    /// ignored by default; run it with
    /// `LANTERNFISH_T0_INDEX=<index dir> LANTERNFISH_T0_QUERIES=<dir of
    /// *.jsonl> cargo test --release -p lanternfish-index t0_sample --
    /// --ignored --nocapture` (`LANTERNFISH_T0_SAMPLE`, default 200, sets
    /// the sample size).
    #[test]
    #[ignore = "needs a T0 index and query set (LANTERNFISH_T0_INDEX, LANTERNFISH_T0_QUERIES)"]
    fn t0_sample_matches_fixed_64() {
        let (Ok(index_dir), Ok(query_dir)) = (
            std::env::var("LANTERNFISH_T0_INDEX"),
            std::env::var("LANTERNFISH_T0_QUERIES"),
        ) else {
            panic!("set LANTERNFISH_T0_INDEX and LANTERNFISH_T0_QUERIES");
        };
        let n: usize = std::env::var("LANTERNFISH_T0_SAMPLE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(200);
        let index = Index::open(Path::new(&index_dir), None).unwrap();
        let mut all: Vec<Query> = Vec::new();
        let mut files: Vec<_> = std::fs::read_dir(&query_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
            .collect();
        files.sort();
        for f in files {
            for line in std::fs::read_to_string(&f).unwrap().lines() {
                if !line.trim().is_empty() {
                    all.push(serde_json::from_str(line).unwrap());
                }
            }
        }
        // Per-class files and the combined split files repeat queries.
        let mut ids = std::collections::BTreeSet::new();
        all.retain(|q| ids.insert(q.id.clone()));
        assert!(!all.is_empty(), "no queries under {query_dir}");
        let mut rng = ChaCha8Rng::seed_from_u64(0x709C_7000);
        let mut sample: Vec<Query> = Vec::new();
        const NAMED: [&str; 2] = ["C7-dev-000096", "C9-heldout-000074"];
        // Always include the queries the design names.
        for id in NAMED {
            if let Some(i) = all.iter().position(|q| q.id == id) {
                sample.push(all.swap_remove(i));
            }
        }
        // Fix the target before drawing: `swap_remove` shrinks `all`, so
        // re-reading `all.len()` in the loop would stop at about half.
        let target = n.min(all.len() + sample.len());
        while sample.len() < target {
            let q = all.swap_remove(rng.random_range(0..all.len()));
            sample.push(q);
        }
        let mut tally = Tally::default();
        let mut errors = 0usize;
        let mut time: BTreeMap<String, std::time::Duration> = BTreeMap::new();
        for q in &sample {
            let k = q.k.unwrap_or(20);
            let want = index.search_with(q, &topk(k), oracle());
            let want = match want {
                Ok(r) => {
                    *time.entry(format!("{:?}", oracle())).or_default() += r.stats.elapsed;
                    if NAMED.contains(&q.id.as_str()) {
                        eprintln!(
                            "{} {:?}: {:?}, {} rounds",
                            q.id,
                            oracle(),
                            r.stats.elapsed,
                            r.stats.extra["topk_rounds"]
                        );
                    }
                    if r.complete {
                        tally.complete += 1;
                        // Nothing was cut: the answer is the whole
                        // exhaustive answer, in the same walk order.
                        let exh = index.search(q, &SearchOpts::exhaustive()).unwrap();
                        assert_eq!(
                            r.hits.iter().map(hit_key).collect::<Vec<_>>(),
                            exh.hits.iter().map(hit_key).collect::<Vec<_>>(),
                            "{}",
                            q.id
                        );
                    } else {
                        tally.klimit += 1;
                    }
                    Ok(answer(&r))
                }
                Err(e) => {
                    errors += 1;
                    Err(e.to_string())
                }
            };
            for s in [
                TopkSchedule::DEFAULT,
                TopkSchedule::new(TOPK_CHUNK, 4, EXHAUSTIVE_CHUNK),
                TopkSchedule::fixed(EXHAUSTIVE_CHUNK),
            ] {
                let got = index.search_with(q, &topk(k), s).map(|r| {
                    *time.entry(format!("{s:?}")).or_default() += r.stats.elapsed;
                    if NAMED.contains(&q.id.as_str()) {
                        eprintln!(
                            "{} {s:?}: {:?}, {} rounds",
                            q.id, r.stats.elapsed, r.stats.extra["topk_rounds"]
                        );
                    }
                    answer(&r)
                });
                let got = got.map_err(|e| e.to_string());
                assert!(got == want, "{} k={k} {s:?}: answers differ", q.id);
                tally.runs += 1;
            }
        }
        eprintln!(
            "T0 sample: {} queries, {tally:?}, {errors} errors; summed search time: {time:#?}",
            sample.len()
        );
        if sample.len() >= 50 {
            assert!(tally.klimit > 0 && tally.complete > 0, "{tally:?}");
        }
    }

    /// The timing arms of [`t0_topk_timing`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Arm {
        /// Top-k with today's fixed 64-doc batches (`fixed(64)`).
        Before,
        /// Top-k with [`TopkSchedule::DEFAULT`].
        After,
        /// Exhaustive, streamed into a counting sink without line text,
        /// as the bench runs it.
        Exhaustive,
    }

    /// A sink that only counts groups (the bench's exhaustive path).
    #[derive(Default)]
    struct Count(u64);

    impl lanternfish_core::HitSink for Count {
        fn group(&mut self, _: &str, _: &str, _: &str, _: &[u64]) -> Result<()> {
            self.0 += 1;
            Ok(())
        }
    }

    /// Nearest-rank quantile (rank ⌈q·n⌉, at least 1), as the bench gate
    /// computes it.
    fn nearest_rank(v: &mut [u64], q: f64) -> u64 {
        v.sort_unstable();
        let rank = ((q * v.len() as f64).ceil() as usize).clamp(1, v.len());
        v[rank - 1]
    }

    /// Engine-side timing of top-k before (`fixed(64)`) and after
    /// ([`TopkSchedule::DEFAULT`]) against exhaustive, over every query of
    /// one T0 split (`docs/status/topk-chunk.md`). Ignored by default; run
    /// it with `LANTERNFISH_T0_INDEX=<index dir>
    /// LANTERNFISH_T0_QUERY_FILE=<dev.jsonl> cargo test --release -p
    /// lanternfish-index t0_topk_timing -- --ignored --nocapture`.
    /// `LANTERNFISH_TOPK_REPS` (default 5) sets the timed repetitions and
    /// `LANTERNFISH_TOPK_TIMING_OUT` a TSV file for the raw per-run rows.
    ///
    /// One untimed pass of every arm first, then each repetition runs one
    /// full pass per arm, alternating the arm order: Before, After,
    /// Exhaustive on even repetitions and the reverse on odd ones. Time is
    /// `stats.elapsed`. Per class, p50/p99 are nearest-rank over the pooled
    /// repetitions of every query (the gate's method). The two top-k arms
    /// must give the same answer on every query.
    #[test]
    #[ignore = "needs a T0 index and query file (LANTERNFISH_T0_INDEX, LANTERNFISH_T0_QUERY_FILE)"]
    fn t0_topk_timing() {
        use std::io::Write as _;
        let (Ok(index_dir), Ok(query_file)) = (
            std::env::var("LANTERNFISH_T0_INDEX"),
            std::env::var("LANTERNFISH_T0_QUERY_FILE"),
        ) else {
            panic!("set LANTERNFISH_T0_INDEX and LANTERNFISH_T0_QUERY_FILE");
        };
        let reps: usize = std::env::var("LANTERNFISH_TOPK_REPS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5);
        let index = Index::open(Path::new(&index_dir), None).unwrap();
        let queries: Vec<Query> = std::fs::read_to_string(&query_file)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let mut ids = std::collections::BTreeSet::new();
        assert!(
            queries.iter().all(|q| ids.insert(q.id.clone())),
            "duplicate query ids in {query_file}"
        );
        let exh = SearchOpts {
            include_line_text: false,
            ..SearchOpts::exhaustive()
        };
        // One run: (elapsed µs, rounds, verified docs, outcome).
        let run = |q: &Query, arm: Arm| -> (u64, u64, u64, String, Option<Answer>) {
            let k = q.k.unwrap_or(20);
            let r = match arm {
                Arm::Before => index.search_with(q, &topk(k), oracle()),
                Arm::After => index.search_with(q, &topk(k), TopkSchedule::DEFAULT),
                Arm::Exhaustive => index.search_stream(q, &exh, &mut Count::default()),
            };
            match r {
                Ok(r) => {
                    let x = |key: &str| r.stats.extra.get(key).and_then(|v| v.as_u64());
                    let outcome = match (r.complete, &r.truncation_reason) {
                        (true, _) => "complete".to_string(),
                        (false, t) => format!("{t:?}"),
                    };
                    (
                        r.stats.elapsed.as_micros() as u64,
                        x("topk_rounds").unwrap_or(0),
                        x("verified_docs").unwrap_or(0),
                        outcome,
                        (arm != Arm::Exhaustive).then(|| answer(&r)),
                    )
                }
                Err(e) => (0, 0, 0, format!("error: {e}"), None),
            }
        };
        let orders = [
            [Arm::Before, Arm::After, Arm::Exhaustive],
            [Arm::Exhaustive, Arm::After, Arm::Before],
        ];
        // Warm-up pass (untimed); it also checks the two top-k answers.
        let mut diffs = Vec::new();
        for q in &queries {
            let b = run(q, Arm::Before);
            let a = run(q, Arm::After);
            if b.3 != a.3 || b.4 != a.4 {
                diffs.push(q.id.clone());
            }
            let _ = run(q, Arm::Exhaustive);
        }
        assert!(diffs.is_empty(), "before/after answers differ: {diffs:?}");
        let mut out = std::env::var("LANTERNFISH_TOPK_TIMING_OUT").ok().map(|p| {
            let mut f = std::io::BufWriter::new(std::fs::File::create(p).unwrap());
            writeln!(
                f,
                "id\tclass\tarm\trep\telapsed_us\trounds\tverified_docs\toutcome"
            )
            .unwrap();
            f
        });
        // (class, arm) -> pooled µs; plus rounds/verified per query (rep 0)
        // and non-complete outcomes.
        let mut lat: BTreeMap<(String, Arm), Vec<u64>> = BTreeMap::new();
        let mut rounds: BTreeMap<(String, Arm), Vec<u64>> = BTreeMap::new();
        let mut verified: BTreeMap<(String, Arm), u64> = BTreeMap::new();
        let mut outcomes: BTreeMap<(String, Arm, String), usize> = BTreeMap::new();
        for rep in 0..reps {
            for &arm in &orders[rep % 2] {
                for q in &queries {
                    let class = q.class.to_string();
                    let (us, r, v, outcome, _) = run(q, arm);
                    if let Some(f) = out.as_mut() {
                        writeln!(
                            f,
                            "{}\t{class}\t{arm:?}\t{rep}\t{us}\t{r}\t{v}\t{outcome}",
                            q.id
                        )
                        .unwrap();
                    }
                    lat.entry((class.clone(), arm)).or_default().push(us);
                    if rep == 0 {
                        rounds.entry((class.clone(), arm)).or_default().push(r);
                        *verified.entry((class.clone(), arm)).or_default() += v;
                        *outcomes.entry((class, arm, outcome)).or_default() += 1;
                    }
                }
            }
        }
        if let Some(mut f) = out {
            f.flush().unwrap();
        }
        let ms = |us: u64| us as f64 / 1e3;
        let mut classes: Vec<String> = lat.keys().map(|(c, _)| c.clone()).collect();
        classes.dedup();
        classes.sort_by_key(|c| c[1..].parse::<u32>().unwrap_or(u32::MAX));
        eprintln!(
            "| class | n | before p50 / p99 ms | after p50 / p99 ms | exhaustive p50 / p99 ms | after/before p50, p99 | after/exh p99 | rounds p99 before / after | verified Σ before / after |"
        );
        eprintln!("|---|---|---|---|---|---|---|---|---|");
        let mut all: BTreeMap<Arm, Vec<u64>> = BTreeMap::new();
        for ((_, arm), v) in &lat {
            all.entry(*arm).or_default().extend(v);
        }
        for c in classes.iter().map(Some).chain([None]) {
            let get = |arm: Arm| -> Vec<u64> {
                match c {
                    Some(c) => lat[&(c.clone(), arm)].clone(),
                    None => all[&arm].clone(),
                }
            };
            let q = |arm: Arm| {
                let mut v = get(arm);
                (nearest_rank(&mut v, 0.5), nearest_rank(&mut v, 0.99))
            };
            let (b, a, x) = (q(Arm::Before), q(Arm::After), q(Arm::Exhaustive));
            let r = |n: u64, d: u64| n as f64 / d.max(1) as f64;
            let rq = |arm: Arm| match c {
                Some(c) => nearest_rank(&mut rounds[&(c.clone(), arm)].clone(), 0.99),
                None => {
                    let mut v: Vec<u64> = rounds
                        .iter()
                        .filter(|((_, a), _)| *a == arm)
                        .flat_map(|(_, v)| v.iter().copied())
                        .collect();
                    nearest_rank(&mut v, 0.99)
                }
            };
            let vs = |arm: Arm| -> u64 {
                verified
                    .iter()
                    .filter(|((cc, a), _)| *a == arm && c.is_none_or(|c| c == cc))
                    .map(|(_, v)| v)
                    .sum()
            };
            eprintln!(
                "| {} | {} | {:.2} / {:.2} | {:.2} / {:.2} | {:.2} / {:.2} | {:.2}, {:.2} | {:.2} | {} / {} | {} / {} |",
                c.map_or("all", |c| c.as_str()),
                get(Arm::Before).len() / reps,
                ms(b.0),
                ms(b.1),
                ms(a.0),
                ms(a.1),
                ms(x.0),
                ms(x.1),
                r(a.0, b.0),
                r(a.1, b.1),
                r(a.1, x.1),
                rq(Arm::Before),
                rq(Arm::After),
                vs(Arm::Before),
                vs(Arm::After),
            );
        }
        eprintln!("outcomes (rep 0): {outcomes:?}");
    }
}

#[cfg(test)]
mod buffer_engine {
    //! The engine the buffer regex falls back to when its lazy DFA gives up.

    use lanternfish_core::{Filters, Query, QueryClass};
    use regex_automata::{Input, meta};

    use super::{Verifier, WINDOW_BYTES, buffer_config, multi_line_hir, without_newline};

    /// `n` pseudo-random `a`/`b` bytes.
    fn random_ab(seed: &mut u64, n: usize) -> Vec<u8> {
        (0..n)
            .map(|_| {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 7;
                *seed ^= *seed << 17;
                if seed.is_multiple_of(2) { b'a' } else { b'b' }
            })
            .collect()
    }

    /// Searches `content` as the verifier does, window by window and
    /// restarting at each line, until the lazy DFA has given up. Then
    /// returns how many more bytes of cache a search holds when the window
    /// has 20,000 bytes left than when it has 1,000. Both searches read the
    /// same first line, which the DFA has not seen, so both fall back.
    fn cache_growth_with_window(re: &meta::Regex, content: &[u8], new_line: &[u8]) -> usize {
        let mut cache = re.create_cache();
        for window in content.chunks(WINDOW_BYTES) {
            let mut pos = 0;
            while pos < window.len() {
                re.search_with(&mut cache, &Input::new(window).span(pos..window.len()));
                pos = memchr::memchr(b'\n', &window[pos..]).map_or(window.len(), |i| pos + i + 1);
            }
        }
        let mut held = |len: usize| {
            let mut rest = new_line.to_vec();
            rest.push(b'\n');
            rest.resize(len, b'a');
            re.search_with(&mut cache, &Input::new(&rest));
            cache.memory_usage()
        };
        let short = held(1_000);
        held(20_000).saturating_sub(short)
    }

    /// The buffer regex must not fall back to the bounded backtracker. That
    /// engine clears a visited set of NFA states times the rest of the
    /// window on every search, so many short matching lines in one window
    /// cost the square of their number. The set is part of the search
    /// cache, so its size shows which engine ran, without a clock.
    ///
    /// The lazy DFA gives up once its cache has been cleared three times
    /// and is full again after fewer than 10 searched bytes per state. 1 MB
    /// of random 30-byte lines gets there with these patterns. The same
    /// regex with the backtracker on is the control: if it shows no growth,
    /// the content no longer reaches the fallback and the test proves
    /// nothing.
    #[test]
    fn the_fallback_does_not_depend_on_the_rest_of_the_window() {
        let mut seed = 0x1234_5678u64;
        let mut content = Vec::new();
        while content.len() < 1_000_000 {
            content.extend(random_ab(&mut seed, 30));
            content.push(b'\n');
        }
        let new_line = random_ab(&mut seed, 200);
        for pattern in [r"[ab]*a[ab]{20}c|b", r"[^x]*a[^x]{40}c|b"] {
            let q = Query {
                id: "v".into(),
                class: QueryClass::C7,
                pattern: pattern.into(),
                is_regex: true,
                case_sensitive: true,
                filters: Filters::default(),
                k: None,
            };
            let with_backtracker = meta::Builder::new()
                .configure(buffer_config().backtrack(true))
                .build_from_hir(&without_newline(&multi_line_hir(&q).unwrap()))
                .unwrap();
            let control = cache_growth_with_window(&with_backtracker, &content, &new_line);
            assert!(
                control > 16 << 10,
                "{pattern}: the control grew by {control} bytes: the lazy DFA did not give up"
            );
            let product = Verifier::new(&q).unwrap().buffer.unwrap();
            let growth = cache_growth_with_window(&product, &content, &new_line);
            eprintln!("{pattern}: product {growth} bytes, control {control} bytes");
            assert!(
                growth < 1 << 10,
                "{pattern}: a search held {growth} more bytes with more of the window left \
                 (the bounded backtracker: {control})"
            );
        }
    }
}

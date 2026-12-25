//! Steps 2 to 5 of the search pipeline (design §5.2) over a stream of
//! places.
//!
//! A document of V can stand at very many places. So places are read one
//! at a time, in canonical order, and only visible, in-scope ones
//! ([`crate::snapshot::Places`]); the run holds the groups it may answer
//! ([`super::held`]) and one entry per document. The order is always
//! canonical: doc ids depend on invisible repos, so any cut (k, budget,
//! deadline) in doc-id order would leak.
//!
//! The documents are met by their first place. Under canonical order
//! without `per_repo_limit`, each place then gives its group as it comes,
//! and the run ends with the k-th and one more. Ranked order and
//! `per_repo_limit` look at every place of a matching document when it is
//! met: the order, or which repos are capped, can depend on the last.

use super::held::{Bytes, Held};
use super::*;
use crate::snapshot::{LineMatcher, Places};

/// Places between two looks at the clock.
const CHECK_PLACES: u64 = 4096;

/// The hint of `budget` entries when the matches were more than one run
/// holds.
pub const HELD_HINT: &str = "more files match than one answer can hold; narrow with scope.path, \
     file:, repo: or refs, or use mode=repo_counts";

/// The hint of `budget` entries when other searches hold the room for more
/// results.
pub const BUSY_HINT: &str = "the server is busy with other large searches and had no room for \
     more results; repeat the call, or narrow with scope.path, file:, repo: or refs, or use \
     mode=repo_counts";

/// The hint of `explain_query`'s `budget` entries.
fn explain_time_hint(budget: std::time::Duration) -> String {
    format!(
        "the time budget ({:.3} s) ran out before every place was looked at: `candidates` counts \
         the files met until then; narrow with repo: or refs",
        budget.as_secs_f64()
    )
}

/// The visible, in-scope places that pass the filters.
struct Walk<'s> {
    snap: &'s dyn IndexSnapshot,
    prog: &'s Program,
    cancel: &'s CancelToken,
    places: Box<dyn Places + 's>,
    /// Places [`Walk::next`] read, filtered ones too.
    read: u64,
    /// The same of [`Walk::of_doc`].
    looked: u64,
}

/// How [`Walk::of_doc`] ended.
enum OfDoc {
    /// Every place was given.
    All,
    /// The caller wanted no more.
    Enough,
    /// The clock ran out, or the call was cancelled.
    Stop(Stop),
}

/// A stop ends the call if it was cancelled, and cuts it otherwise.
fn halted(stop: Stop) -> Result<Cut, Fail> {
    match stop {
        Stop::Cancelled => Err(Fail::Tool(ToolError::new(ErrorCode::Cancelled))),
        Stop::Deadline => Ok(Cut::Time),
    }
}

enum Step {
    Place(Key, Occ, DocId),
    End,
    Stop(Stop),
}

fn passes(snap: &dyn IndexSnapshot, prog: &Program, o: Occ) -> anyhow::Result<bool> {
    let repo = snap.refs()[o.ref_id as usize].repo;
    Ok(prog.occ_passes(&snap.repos()[repo as usize].id, snap.path(o.path_id)?))
}

impl<'s> Walk<'s> {
    /// The next place. `Stop`: the clock ran out, or the call was
    /// cancelled, after many places; the walk can go on.
    fn next(&mut self) -> Result<Step, Fail> {
        loop {
            let Some((o, doc)) = self.places.next()? else {
                return Ok(Step::End);
            };
            self.read += 1;
            if passes(self.snap, self.prog, o)? {
                return Ok(Step::Place(self.snap.group_order_key(o)?, o, doc));
            }
            if let Some(stop) = self.look() {
                return Ok(Step::Stop(stop));
            }
        }
    }

    /// Every now and then: should the walk stop?
    fn look(&self) -> Option<Stop> {
        if self.read.is_multiple_of(CHECK_PLACES) {
            self.cancel.check()
        } else {
            None
        }
    }

    /// Every place of `doc` that passes, until `f` answers false or, after
    /// many places (of this document and those before), the walk should
    /// stop.
    fn of_doc(
        &mut self,
        doc: DocId,
        f: &mut dyn FnMut(Key, Occ) -> anyhow::Result<bool>,
    ) -> Result<OfDoc, Fail> {
        let (snap, prog, cancel) = (self.snap, self.prog, self.cancel);
        let looked = &mut self.looked;
        let mut stop = None;
        let all = self.places.of_doc(doc, &mut |o| {
            if passes(snap, prog, o)? && !f(snap.group_order_key(o)?, o)? {
                return Ok(false);
            }
            *looked += 1;
            if looked.is_multiple_of(CHECK_PLACES) {
                stop = cancel.check();
            }
            Ok(stop.is_none())
        })?;
        Ok(match (stop, all) {
            (Some(s), _) => OfDoc::Stop(s),
            (None, true) => OfDoc::All,
            (None, false) => OfDoc::Enough,
        })
    }
}

/// A document's verification.
enum Verdict {
    /// Stopped inside it: nothing is known.
    Halted,
    No,
    Yes(BTreeMap<u64, Range<usize>>),
}

/// What a matching document gives each of its groups.
struct DocHit {
    lines: Lines,
    raw_lines: RawLines,
    spans: Option<Arc<HeldSpans>>,
    count: u64,
    score: u64,
    /// Under a tally: the first matching line.
    first: (u64, Range<usize>),
}

/// Why verification stopped early.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cut {
    /// The byte budget.
    Bytes,
    /// The time budget.
    Time,
}

impl Ctx {
    /// The plans and V. Reads postings and tree entries of content the
    /// principal cannot see: never on the clock.
    fn candidates(&self, prog: &Program, refs: &RoaringBitmap) -> Result<Candidates, Fail> {
        let snap = self.snap.as_ref();
        let plans: Vec<Plan> = prog
            .atoms()
            .iter()
            .map(|q| snap.plan(q))
            .collect::<anyhow::Result<_>>()?;
        let atom_cands: Vec<Option<RoaringBitmap>> = plans
            .iter()
            .map(|p| p.cands.as_ref().map(|c| c.iter().copied().collect()))
            .collect();
        let vb = snap.docs_of_refs(refs)?;
        // V = C ∩ VB(P) ∩ scope. Everything after this line sees only V.
        let visible: RoaringBitmap = match formula_cands(prog.content(), &atom_cands) {
            None => (*vb).clone(),
            Some(c) => c & &*vb,
        };
        Ok(Candidates {
            plans,
            atom_cands,
            visible,
        })
    }

    fn walk<'s>(
        &'s self,
        prog: &'s Program,
        refs: &RoaringBitmap,
        docs: &RoaringBitmap,
        cancel: &'s CancelToken,
    ) -> Result<Walk<'s>, Fail> {
        Ok(Walk {
            snap: self.snap.as_ref(),
            prog,
            cancel,
            places: self.snap.places(docs, refs)?,
            read: 0,
            looked: 0,
        })
    }

    /// Count the documents of `docs` with a place that passes, until their
    /// bytes pass `enough` or every one was met. True: the clock ran out
    /// before.
    fn measure(
        &self,
        walk: &mut Walk<'_>,
        docs: &RoaringBitmap,
        enough: u64,
        stats: &mut SearchStats,
    ) -> Result<bool, Fail> {
        let mut left = docs.clone();
        while !left.is_empty() && stats.candidate_bytes <= enough {
            let stop = match walk.next()? {
                Step::Place(_, _, doc) => {
                    if left.remove(doc) {
                        stats.candidate_docs += 1;
                        stats.candidate_bytes += self.snap.content_len(doc)?;
                    }
                    walk.look()
                }
                Step::Stop(stop) => Some(stop),
                Step::End => break,
            };
            if let Some(stop) = stop {
                halted(stop)?;
                return Ok(!left.is_empty());
            }
        }
        Ok(false)
    }

    /// The plans, and the counters over all of V (`explain_query`). And the
    /// refs that still had places when the time budget ran out.
    pub(super) fn explain_candidates(
        &self,
        prog: &Program,
        refs: &RoaringBitmap,
        class: Class,
        cancel: &CancelToken,
        stats: &mut SearchStats,
    ) -> Result<(Vec<Plan>, Vec<Skipped>), Fail> {
        let c = self.candidates(prog, refs)?;
        let mut walk = self.walk(prog, refs, &c.visible, cancel)?;
        // From here on only visible places are read.
        let _clock = ClockRun::start(cancel, self.budgets.wall(class));
        let mut left = Vec::new();
        if self.measure(&mut walk, &c.visible, u64::MAX, stats)?
            && let Some(budget) = cancel.time_budget()
        {
            for r in walk.places.rest()? {
                left.push(self.budget_entry(r, None, explain_time_hint(budget))?.1);
            }
        }
        Ok((c.plans, left))
    }

    /// The `budget` entry of one ref.
    fn budget_entry(
        &self,
        ref_id: u32,
        count: Option<u64>,
        hint: String,
    ) -> Result<(RefHandle, Skipped), Fail> {
        let rf = self.handle_of(ref_id)?;
        let (repo, name) = self.ref_name(&rf);
        let scope = SkipScope {
            repo: Some(repo.to_string()),
            ref_name: Some(name.to_string()),
        };
        let entry = Skipped {
            count,
            ..Skipped::new("budget", scope, "scope", hint)
        };
        Ok((rf, entry))
    }

    pub(super) fn run_inner(
        &self,
        prog: &Program,
        refs: &RoaringBitmap,
        opts: &RunOpts,
        match_spans: Option<usize>,
        tally: bool,
        out: &mut SearchOutcome,
    ) -> Result<(), Fail> {
        let snap = self.snap.as_ref();
        // `open`-only inputs (ranking R2) are read only when the profile is
        // `open` and the table has `open` terms; under `strict` none of
        // them is computed.
        let open = opts.rank.filter(RankOpts::reads_open);
        let Candidates {
            plans,
            atom_cands,
            visible,
        } = self.candidates(prog, refs)?;
        // Spans from every matcher or none: refused before any document is
        // read, never answered without them.
        if match_spans.is_some() && !spans_reported(prog, &plans) {
            return Err(Fail::Tool(spans_unavailable()));
        }
        let broken = std::cell::Cell::new(false);
        // `open`'s corpus idf and `avgdl` (§3.2) over the generation's live
        // docs, before the clock like the candidates.
        let corpus = match open.filter(|r| r.weights.open_corpus) {
            Some(_) => {
                let live = snap.live_stats()?;
                let idfs = (0..plans.len())
                    .filter(|&i| prog.is_positive(i))
                    .map(|i| crate::rank::idf(live.n(), live.df(atom_cands[i].as_ref())))
                    .collect();
                Some(crate::rank::OpenCorpus {
                    idfs,
                    avgdl: live.avgdl(),
                })
            }
            None => None,
        };
        let mut walk = self.walk(prog, refs, &visible, &opts.cancel)?;
        // An exhaustive interactive search is measured first, but only when
        // V as a whole could be too broad.
        let broad = opts.k.is_none() && opts.class == Class::Interactive && {
            let mut bytes = 0u64;
            for d in &visible {
                bytes = bytes.saturating_add(snap.content_len(d)?);
            }
            bytes > self.budgets.candidate_bytes
        };
        let mut measured = match broad {
            true => Some(self.walk(prog, refs, &visible, &opts.cancel)?),
            false => None,
        };
        // The wall-time budget runs from here: everything above read
        // postings and tree entries of content the principal cannot see,
        // and its timing must not decide 200 vs `budget` (admission.rs).
        // What comes now reads visible places only, but for one step: to
        // find every place of one document at once (`Walk::of_doc`), the
        // links above it are read again, each once in a run, those from
        // hidden trees too. It pauses when this run returns, so a later
        // search of the same call plans off the clock.
        let _clock = ClockRun::start(&opts.cancel, self.budgets.wall(opts.class));
        if let Some(walk) = &mut measured {
            let enough = self.budgets.candidate_bytes;
            let mut stats = SearchStats::default();
            self.measure(walk, &visible, enough, &mut stats)?;
            if stats.candidate_bytes > enough {
                return Err(Fail::Tool(
                    ToolError::new(ErrorCode::UseBatch)
                        .detail("an exhaustive search this broad runs in the batch class")
                        .hint("pass k, narrow the scope, or use mode=repo_counts"),
                ));
            }
        }
        drop(measured);
        let verify_cap = self.budgets.verify_bytes(opts.class);
        let repo_of = |ref_id: u32| snap.refs()[ref_id as usize].repo;
        // Ranked order, phase A (ranking design §4.2): every doc of V is
        // verified in the same canonical order, with no k stop and no
        // `dominated` skip, and every verified group is scored and offered
        // to the selector. Canonical order is untouched below.
        let rank = opts.rank;
        let spans = match &rank {
            Some(_) => Some(crate::rank::Spans::new(prog)?),
            None => None,
        };
        let room = Bytes::of(self, &opts.cancel);
        let mut ranked = rank.map(|_| ranked::Ranked::new(opts.k, opts.per_repo_limit, room));
        // Nav availability is generation-wide and fixed at open (nav.md
        // §6.5): the definition term reads it, never a per-doc state.
        let nav = rank.is_some() && snap.nav_available();
        let mut caps = match rank {
            None => opts.per_repo_limit.map(RepoCaps::new),
            Some(_) => None,
        };
        // Each place is a group as it comes; otherwise a document's groups
        // are all made when it is met.
        let as_met = rank.is_none() && caps.is_none();

        // Top-k holds k + 1 groups so `k_limit` is reported exactly when
        // more than k groups match. Under `per_repo_limit` it holds the
        // surviving groups instead (`RepoCaps`).
        let mut held: Held<'_, Key> = Held::new(opts.k.map(|k| k + 1), room);
        let mut tallies: Vec<Tally> = Vec::new();
        // The documents that are done with (verified, or skipped as
        // `dominated`), and, as places come, those that matched.
        let mut done = RoaringBitmap::new();
        let mut hits: HashMap<DocId, DocHit> = HashMap::new();
        let v_len = visible.len();
        let v = Verifier {
            prog,
            plans: &plans,
            atom_cands: &atom_cands,
            cancel: &opts.cancel,
        };
        // Matching lines of each positive atom (BM25 tf), per doc.
        let mut tfs: Vec<u64> = Vec::new();
        let mut truth = vec![false; plans.len()];
        // Why verification stopped early: the byte budget, or the time
        // budget (checked per document, inside one per verifier window, and
        // every so many places). And the place it stopped at.
        let mut cut: Option<Cut> = None;
        let mut at: Option<(Key, Occ, DocId)> = None;
        // A group for each place of a document that matched.
        let mut give = |held: &mut Held<'_, Key>, hit: &DocHit, key: Key, o: Occ, doc: DocId| {
            if tally {
                match tallies.last_mut().filter(|t| t.rf.id() == o.ref_id) {
                    Some(t) => {
                        t.files += 1;
                        t.lines += hit.count;
                    }
                    None => {
                        let line = &snap.content(doc)?[hit.first.1.clone()];
                        tallies.push(Tally {
                            rf: self.handle_of(o.ref_id)?,
                            files: 1,
                            lines: hit.count,
                            first: (
                                snap.path(o.path_id)?.to_string(),
                                hit.first.0,
                                line[..line.len().min(TALLY_BYTES)].to_vec(),
                            ),
                        });
                    }
                }
                return Ok(());
            }
            let rf = self.handle_of(o.ref_id)?;
            let path = snap.path(o.path_id)?;
            held.insert(key, doc, || Group {
                rf,
                path: path.to_string(),
                lines: hit.lines.clone(),
                raw_lines: hit.raw_lines.clone(),
                match_count: hit.count,
                score: hit.score,
                spans: hit.spans.clone(),
            });
            anyhow::Ok(())
        };
        loop {
            // Under canonical order every later group has a key past the
            // last one that can be held: none can enter the first k (a
            // later group only ever displaces a group of its own repo with
            // a larger key, design §17.2), nor the bytes held.
            if as_met && held.last().is_some() {
                break;
            }
            if !as_met && done.len() == v_len {
                break;
            }
            let (key, o, doc) = match walk.next()? {
                Step::Place(key, o, doc) => (key, o, doc),
                Step::End => break,
                Step::Stop(stop) => {
                    cut = Some(halted(stop)?);
                    break;
                }
            };
            if done.contains(doc) {
                if as_met && let Some(hit) = hits.get(&doc) {
                    give(&mut held, hit, key, o, doc)?;
                }
                if let Some(stop) = walk.look() {
                    cut = Some(halted(stop)?);
                    break;
                }
                continue;
            }
            at = Some((key, o, doc));
            if rank.is_none() && held.last().is_some_and(|last| key > last) {
                break;
            }
            out.stats.candidate_docs += 1;
            let len = snap.content_len(doc)?;
            out.stats.candidate_bytes += len;
            if let Some(c) = &caps
                && c.dominated(repo_of(o.ref_id), key)
            {
                match walk.of_doc(doc, &mut |key, o| Ok(c.dominated(repo_of(o.ref_id), key)))? {
                    // Every place lies past the first N groups of a repo
                    // that already has N + 1: nothing to verify or charge.
                    OfDoc::All => {
                        done.insert(doc);
                        at = None;
                        continue;
                    }
                    OfDoc::Enough => {}
                    OfDoc::Stop(stop) => {
                        cut = Some(halted(stop)?);
                        break;
                    }
                }
            }
            if let Some(stop) = opts.cancel.check() {
                cut = Some(halted(stop)?);
                break;
            }
            let content = snap.content(doc)?;
            let len = content.len() as u64;
            if out.stats.verified_bytes + len > verify_cap {
                cut = Some(Cut::Bytes);
                break;
            }
            let mut lines = match v.verify(doc, content, &mut truth, &mut tfs) {
                // It is not verified, whatever its atoms found so far.
                Verdict::Halted => {
                    if opts.cancel.check() == Some(Stop::Cancelled) {
                        return Err(Fail::Tool(ToolError::new(ErrorCode::Cancelled)));
                    }
                    cut = Some(Cut::Time);
                    break;
                }
                Verdict::No => None,
                Verdict::Yes(lines) => Some(lines),
            };
            at = None;
            done.insert(doc);
            out.stats.verified_bytes += len;
            out.stats.verified_docs += 1;
            if let Some(r) = &rank
                && r.trace
            {
                out.verified.push(snap.blob_key(doc)?.to_string());
            }
            let Some(lines) = &mut lines else { continue };
            // The matchers whose matches are marked: the positive atoms
            // that held in this document (the atoms whose lines `lines`
            // holds).
            let marks = match_spans.map(|shown| Marks {
                matchers: v.held(&truth),
                lines: shown,
                limit: self.budgets.line_bytes,
            });
            if let (Some(r), Some(sel), Some(sp)) = (&rank, &mut ranked, &spans) {
                // Ranked: score the doc's groups (§3); the text is built
                // only for a group that enters the selector's set.
                let w = &r.weights;
                let mut doc_score =
                    crate::rank::static_score(w, crate::rank::intrinsic_noise(w, content))
                        + crate::rank::content_term(
                            w,
                            &tfs,
                            crate::rank::doc_lines(w, content),
                            corpus.as_ref(),
                            sp.flags(w, content, lines),
                        );
                if open.is_some_and(|r| r.weights.w_dup > 0) {
                    // The distinct repos among all its live occurrences,
                    // before the scope filter (ranking design §2.3).
                    // Those can be hidden: not on the clock.
                    opts.cancel.pause_clock();
                    let repos = snap.repo_count(doc);
                    opts.cancel
                        .start_clock_within(self.budgets.wall(opts.class));
                    doc_score += crate::rank::dup_term(w, repos?);
                }
                // The definition term (R2, both profiles) per grammar of
                // the group's path: nav-available generations only.
                let mut defs: Vec<(Option<Grammar>, u64)> = Vec::new();
                let mut def_term = |path: &str| -> u64 {
                    if w.w_def == 0 || !nav {
                        return 0;
                    }
                    let g = lanternfish_nav::grammar_of(path);
                    if let Some(&(_, t)) = defs.iter().find(|(x, _)| *x == g) {
                        return t;
                    }
                    let t = match g.map(|g| snap.nav(doc, g)) {
                        Some(NavLookup::Record(rec)) => {
                            let spans: Vec<Range<usize>> = rec
                                .defs
                                .iter()
                                .map(|d| d.start as usize..(d.start as usize + d.len as usize))
                                .collect();
                            if sp.in_defs(w, content, lines, &spans) {
                                w.w_def
                            } else {
                                0
                            }
                        }
                        // No grammar, nav unavailable, a missing or an
                        // invalid record: 0, never a guess.
                        _ => 0,
                    };
                    defs.push((g, t));
                    t
                };
                // The text and spans are the document's, the same for
                // every place: built at most once, when the first of its
                // groups enters the selector's set.
                let built = std::cell::OnceCell::new();
                let ended = walk.of_doc(doc, &mut |key, o| {
                    let rf = self.handle_of(o.ref_id)?;
                    let path = snap.path(o.path_id)?;
                    let rinfo = &snap.refs()[o.ref_id as usize];
                    let default = snap.repos()[rinfo.repo as usize].default_ref == Some(o.ref_id);
                    let score = doc_score
                        + sp.path_term(w, path)
                        + crate::rank::prior(w, path, default)
                        + def_term(path);
                    sel.offer(rinfo.repo, (std::cmp::Reverse(score), key), doc, || {
                        let (text, raw_lines, spans) = built
                            .get_or_init(|| {
                                line_texts(
                                    content,
                                    lines,
                                    opts.line_text,
                                    opts.shown,
                                    marks.as_ref(),
                                    &broken,
                                )
                            })
                            .clone();
                        Group {
                            rf,
                            path: path.to_string(),
                            lines: text,
                            raw_lines,
                            match_count: lines.len() as u64,
                            score,
                            spans,
                        }
                    });
                    Ok(true)
                })?;
                if let OfDoc::Stop(stop) = ended {
                    // What was offered of it is right, but it is not done
                    // with.
                    cut = Some(halted(stop)?);
                    done.remove(doc);
                    at = Some((key, o, doc));
                    break;
                }
                continue;
            }
            let mut score = 0;
            if let Some(post) = &opts.post {
                let Some(m) = post.check(content) else {
                    continue;
                };
                if m.lines.is_empty() {
                    return Err(Fail::Internal);
                }
                score = m.score;
                *lines = line_ranges(content, &m.lines);
            }
            // A post-verify check's lines are not the atoms' (`run_spans`
            // never asks for spans with one).
            let (text, raw_lines, spans) = line_texts(
                content,
                lines,
                opts.line_text && !tally,
                opts.shown,
                marks.as_ref(),
                &broken,
            );
            let hit = DocHit {
                lines: text,
                raw_lines,
                spans,
                count: lines.len() as u64,
                score,
                first: lines
                    .first_key_value()
                    .map(|(n, r)| (*n, r.clone()))
                    .unwrap_or_default(),
            };
            let Some(caps) = &mut caps else {
                give(&mut held, &hit, key, o, doc)?;
                hits.insert(doc, hit);
                continue;
            };
            let ended = walk.of_doc(doc, &mut |key, o| {
                let (survives, gone) = caps.add(repo_of(o.ref_id), key);
                if let Some(gone) = gone {
                    held.remove(&gone);
                }
                if survives {
                    give(&mut held, &hit, key, o, doc)?;
                }
                Ok(true)
            })?;
            if let OfDoc::Stop(stop) = ended {
                cut = Some(halted(stop)?);
                done.remove(doc);
                at = Some((key, o, doc));
                break;
            }
        }
        let (cut_for_room, refused, too_little) = match &ranked {
            Some(r) => (r.held().cut(), r.held().refused(), r.held().too_little()),
            None => (held.cut(), held.refused(), held.too_little()),
        };
        if too_little {
            return Err(Fail::Tool(crate::admission::no_room()));
        }
        // Stopped early for want of time or room: count what the answer
        // does not hold per (repo, ref), visible, in-scope places only,
        // less those already past their repo's cap. The places of documents
        // that matched before a stop are still answers.
        let mut per_ref: BTreeMap<u32, Option<u64>> = BTreeMap::new();
        if cut.is_some() || (ranked.is_none() && cut_for_room) {
            let enough = walk.read.saturating_add(self.budgets.counted_places);
            let mut next = at.take();
            // Without a stop of its own, the walk is only looked at for the
            // room that ran out: what comes later does not fit either.
            loop {
                let (key, o, doc) = match next.take() {
                    Some(p) => p,
                    None if walk.read >= enough => {
                        for r in walk.places.rest()? {
                            per_ref.insert(r, None);
                        }
                        break;
                    }
                    None if !as_met && done.len() == v_len => break,
                    None => match walk.next()? {
                        Step::Place(key, o, doc) => (key, o, doc),
                        Step::End => break,
                        // The time is over already.
                        Step::Stop(Stop::Deadline) => continue,
                        Step::Stop(Stop::Cancelled) => {
                            return Err(Fail::Tool(ToolError::new(ErrorCode::Cancelled)));
                        }
                    },
                };
                if done.contains(doc) {
                    if as_met && let Some(hit) = hits.get(&doc) {
                        give(&mut held, hit, key, o, doc)?;
                    }
                } else if !caps
                    .as_ref()
                    .is_some_and(|c| c.dominated(repo_of(o.ref_id), key))
                {
                    if let Some(n) = per_ref.entry(o.ref_id).or_insert(Some(0)) {
                        *n += 1;
                    }
                }
                if walk.look() == Some(Stop::Cancelled) {
                    return Err(Fail::Tool(ToolError::new(ErrorCode::Cancelled)));
                }
            }
        }
        let dropped = match &ranked {
            Some(r) => r.held().dropped().clone(),
            None => held.dropped().clone(),
        };
        if !dropped.is_empty() {
            let by_rank: HashMap<u32, u32> = refs
                .iter()
                .map(|r| {
                    let o = Occ {
                        ref_id: r,
                        path_id: 0,
                    };
                    Ok((snap.group_order_key(o)?.0, r))
                })
                .collect::<anyhow::Result<_>>()?;
            for (rank, n) in dropped {
                let r = *by_rank
                    .get(&rank)
                    .ok_or_else(|| anyhow::anyhow!("a group outside the scope"))?;
                if let Some(have) = per_ref.entry(r).or_insert(Some(0)) {
                    *have += n;
                }
            }
        }
        // The time can run out with nothing left to do: every place that
        // came later was of a document already done with.
        if !per_ref.is_empty() {
            let hint = match (cut, opts.cancel.time_budget()) {
                (Some(Cut::Time), Some(b)) => time_budget_hint(b, opts.class),
                (None, _) if refused => BUSY_HINT.to_string(),
                (None, _) => HELD_HINT.to_string(),
                _ => BUDGET_HINT.to_string(),
            };
            for (ref_id, count) in per_ref {
                let (rf, entry) = self.budget_entry(ref_id, count, hint.clone())?;
                out.skipped.push(entry);
                out.inexact.push(rf);
            }
            out.complete = false;
            out.truncation = Some(Truncation::Budget);
            out.timed_out |= cut == Some(Cut::Time) || refused;
            out.no_room = refused;
        }
        let capped_repos: Option<Vec<u32>> = match (&caps, &ranked) {
            (Some(c), _) => Some(c.capped().collect()),
            (None, Some(r)) if opts.per_repo_limit.is_some() => Some(r.capped().collect()),
            _ => None,
        };
        if let Some(capped_repos) = capped_repos {
            // A repo is capped once an (N+1)-th group of it was verified,
            // as k_limit needs a verified (k+1)-th group.
            let mut capped: Vec<&str> = capped_repos
                .into_iter()
                .map(|r| self.snap.repos()[r as usize].id.as_str())
                .collect();
            capped.sort_unstable();
            for repo in capped {
                out.skipped.push(Skipped::new(
                    "repo_cap",
                    SkipScope {
                        repo: Some(repo.to_string()),
                        ref_name: None,
                    },
                    "scope.repos",
                    "per_repo_limit reached; search this repo alone for the rest".to_string(),
                ));
                out.repo_capped = true;
            }
        }
        // Rank order (score desc, key asc), or canonical.
        let (mut groups, taken) = match ranked {
            Some(r) => r.into_groups(),
            None => held.into_groups(),
        };
        if let Some(k) = opts.k
            && groups.len() > k
        {
            groups.truncate(k);
            out.complete = false;
            out.past_k = true;
            if out.truncation.is_none() {
                out.truncation = Some(Truncation::KLimit);
            }
        }
        if out.repo_capped {
            out.complete = false;
            if out.truncation.is_none() {
                out.truncation = Some(Truncation::RepoCap);
            }
        }
        if broken.get() {
            return Err(Fail::Internal);
        }
        out.groups = groups;
        out.taken = taken;
        out.tally = tallies;
        Ok(())
    }

    fn handle_of(&self, ref_id: u32) -> anyhow::Result<RefHandle> {
        self.view
            .handle(ref_id)
            .ok_or_else(|| anyhow::anyhow!("occurrence outside the view"))
    }
}

/// Runs a program's atoms over a document.
struct Verifier<'a> {
    prog: &'a Program,
    plans: &'a [Plan],
    atom_cands: &'a [Option<RoaringBitmap>],
    cancel: &'a CancelToken,
}

impl<'a> Verifier<'a> {
    /// `truth` and `tfs` are the atoms' results: which held, and the
    /// matching lines of each positive one.
    fn verify(
        &self,
        doc: DocId,
        content: &[u8],
        truth: &mut [bool],
        tfs: &mut Vec<u64>,
    ) -> Verdict {
        let stop = || self.cancel.check().is_some();
        let mut lines: BTreeMap<u64, Range<usize>> = BTreeMap::new();
        let mut buf = Vec::new();
        tfs.clear();
        for (i, plan) in self.plans.iter().enumerate() {
            truth[i] = false;
            if self.prog.is_positive(i) {
                tfs.push(0);
            }
            if self.atom_cands[i]
                .as_ref()
                .is_some_and(|c| !c.contains(doc))
            {
                continue;
            }
            buf.clear();
            if !plan.matcher.matching_lines_until(content, &mut buf, &stop) {
                return Verdict::Halted;
            }
            truth[i] = !buf.is_empty();
            if self.prog.is_positive(i) {
                if let Some(t) = tfs.last_mut() {
                    *t = buf.len() as u64;
                }
                for (n, r) in buf.drain(..) {
                    lines.entry(n).or_insert(r);
                }
            }
        }
        if !self.prog.eval(truth) || lines.is_empty() {
            return Verdict::No;
        }
        Verdict::Yes(lines)
    }

    /// The matchers of the positive atoms that held.
    fn held(&self, truth: &[bool]) -> Vec<&'a dyn LineMatcher> {
        self.plans
            .iter()
            .enumerate()
            .filter(|(i, _)| self.prog.is_positive(*i) && truth[*i])
            .map(|(_, p)| p.matcher.as_ref())
            .collect()
    }
}

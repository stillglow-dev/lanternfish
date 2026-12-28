//! Commit metadata search on the history-enabled default arm.
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use super::commits::CommitFilter;
use super::spill::RepoRun;
use super::*;
use crate::admission::CancelToken;
use crate::on_incomplete::Continuation;
use crate::qs::{Defaults, HistoryMode, HistoryQuery, QueryPlan};
use crate::search_code::{SearchCodeArgs, Syntax};
use lanternfish_core::git::history::spill::{SpilledRun, TimedOid};
use std::cmp::Reverse;

pub(crate) const FILTER_DESCRIPTIONS: [(&str, &str); 4] = [
    (
        "author",
        "Regular expression over the displayed author identity.",
    ),
    (
        "before",
        "Inclusive upper limit on the committer date in ISO 8601 format.",
    ),
    (
        "after",
        "Inclusive lower limit on the committer date in ISO 8601 format.",
    ),
    (
        "message",
        "Regular expression over the commit message. Requires history content search.",
    ),
];

pub(crate) struct Request {
    args: SearchCodeArgs,
    query: HistoryQuery,
    filter: CommitFilter,
    k: usize,
    cursor: Option<String>,
}

fn unsupported(detail: &str, hint: &str) -> ToolError {
    ToolError::new(ErrorCode::UnsupportedQuery)
        .detail(detail)
        .hint(hint)
}

pub(crate) fn request(tool: &str, raw: &Value) -> Result<Option<Request>, ToolError> {
    let Some(obj) = raw.as_object() else {
        return Ok(None);
    };
    const KEYS: [&str; 5] = ["history", "author", "message", "before", "after"];
    let structured = KEYS.iter().any(|key| obj.contains_key(*key));
    let zoekt = raw.get("syntax").and_then(Value::as_str) == Some("zoekt");
    if !structured && !zoekt {
        return Ok(None);
    }
    let mode = match obj.get("history") {
        None => None,
        Some(v) if v == "commits" => Some(HistoryMode::Commits),
        Some(v) if v == "diffs" => Some(HistoryMode::Diffs),
        Some(_) => return Err(invalid("history must be commits or diffs")),
    };
    let q = raw.get("query").and_then(Value::as_str).unwrap_or_default();
    let defaults = Defaults {
        regex: obj.get("regex").and_then(Value::as_bool).unwrap_or(true),
        case_sensitive: obj.get("case_sensitive").and_then(Value::as_bool),
    };
    if mode == Some(HistoryMode::Diffs) {
        return Err(unsupported(
            "history content search is unavailable",
            CONTENT_SEARCH_OFF,
        ));
    }
    // The ordinary search path owns validation of unrelated arguments and its
    // transport-specific extras, including their original error precedence.
    if !structured
        && ![
            "type:",
            "author:",
            "message:",
            "before:",
            "after:",
            "committer:",
            "until:",
            "since:",
            "msg:",
            "m:",
        ]
        .iter()
        .any(|s| q.contains(s))
    {
        return Ok(None);
    }
    if !zoekt && mode.is_none() {
        return Err(unsupported(
            "metadata filters require a history mode",
            "set history to commits",
        ));
    }
    if !zoekt && !q.is_empty() {
        return Err(unsupported(
            "a commit metadata search has no content pattern",
            "use an empty query or syntax zoekt with metadata filters",
        ));
    }
    let QueryPlan::History(mut query) = crate::qs::parse_with_history(q, defaults, mode)? else {
        return if structured {
            Err(unsupported(
                "metadata filters require a history mode",
                "add type:commit or set history to commits",
            ))
        } else {
            Ok(None)
        };
    };
    if obj.contains_key("message") {
        return Err(unsupported(
            "history content search is unavailable",
            CONTENT_SEARCH_OFF,
        ));
    }
    if obj.contains_key("mode") {
        return Err(invalid("mode and a history mode are both set").hint("drop mode"));
    }
    for key in ["rank_eval", "spans", "per_repo_limit", "lines_per_file"] {
        if obj.contains_key(key) {
            return Err(invalid(format!("{key} does not apply to history search"))
                .hint(format!("drop {key}")));
        }
    }
    if obj.get("order").is_some_and(|v| v != "canonical") {
        return Err(invalid("history search orders commits by time").hint("drop order"));
    }
    for (key, slot) in [
        ("before", &mut query.before),
        ("after", &mut query.after),
        ("author", &mut query.author),
    ] {
        if let Some(v) = obj.get(key) {
            let v = v
                .as_str()
                .ok_or_else(|| invalid(format!("{key} must be a string")))?;
            if slot.replace(v.to_owned()).is_some() {
                return Err(
                    invalid(format!("{key} in the query and the argument are both set"))
                        .hint("use one spelling"),
                );
            }
        }
    }
    let mut rest = obj.clone();
    for key in KEYS {
        rest.remove(key);
    }
    let cursor = if tool == "search_code" {
        rest.remove("cursor")
            .filter(|v| !v.is_null())
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("cursor must be a string"))
            })
            .transpose()?
    } else {
        None
    };
    let args: SearchCodeArgs = parse(&Value::Object(rest))?;
    if args.scope.as_ref().is_some_and(|s| s.path.is_some()) {
        return Err(invalid("scope.path does not apply to commit metadata").hint("drop scope.path"));
    }
    if args.context.is_some_and(|n| n != 0) {
        return Err(invalid("context applies to matching lines").hint("drop context"));
    }
    if args.refs.is_some() && query.rev.is_some() {
        return Err(
            invalid("rev: in the query and the refs parameter are both set")
                .hint("use one spelling"),
        );
    }
    crate::search_code::check_lists(
        args.scope.as_ref().and_then(|s| s.repos.as_deref()),
        args.refs.as_deref(),
    )?;
    if args.k == Some(None) {
        return Err(invalid("k must be a positive integer in history mode")
            .hint("omit k for the default page size"));
    }
    let k = args.k.flatten().unwrap_or(crate::search_code::DEFAULT_K);
    if !(1..=crate::search_code::MAX_K).contains(&k) {
        return Err(invalid(format!(
            "k must be 1..={}",
            crate::search_code::MAX_K
        )));
    }
    let filter = CommitFilter::new(
        query.before.as_deref(),
        query.after.as_deref(),
        query.author.as_deref(),
        query.case_sensitive,
    )?;
    Ok(Some(Request {
        args,
        query,
        filter,
        k,
        cursor,
    }))
}

fn coverage_entry(repo: &str, walked: usize, total: Option<usize>) -> Value {
    json!({"repo": repo, "commits_walked": walked, "commits_in_scope": total})
}

impl Request {
    /// The note on the query as written, or on the `author` argument.
    fn query_note(&self) -> Option<&'static str> {
        crate::meta::query_note(&self.args.query).or_else(|| {
            self.query
                .author
                .as_deref()
                .and_then(crate::meta::query_note)
        })
    }

    fn digest(&self, show_emails: bool) -> [u8; 32] {
        let mut h = blake3::Hasher::new_derive_key("lanternfish-search-history-commits-v1");
        field(&mut h, self.args.query.as_bytes());
        for setting in [self.args.case_sensitive, self.args.regex] {
            let tag = match setting {
                None => b'-',
                Some(true) => b'1',
                Some(false) => b'0',
            };
            field(&mut h, &[tag]);
        }
        field(
            &mut h,
            &[
                u8::from(show_emails),
                u8::from(self.query.case_sensitive),
                u8::from(self.args.syntax == Syntax::Zoekt),
            ],
        );
        opt_field(&mut h, self.query.author.as_deref());
        opt_field(&mut h, self.query.before.as_deref());
        opt_field(&mut h, self.query.after.as_deref());
        for list in [
            self.args.scope.as_ref().and_then(|s| s.repos.as_ref()),
            self.args.refs.as_ref(),
        ] {
            match list {
                Some(items) => {
                    field(&mut h, &(items.len() as u64).to_le_bytes());
                    for item in items {
                        field(&mut h, item.as_bytes());
                    }
                }
                None => field(&mut h, b"-"),
            }
        }
        *h.finalize().as_bytes()
    }
}

#[derive(Serialize, Deserialize)]
struct Frontier {
    tips: String,
    after: Option<Position>,
    rows: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Position {
    time: i64,
    repo: String,
    id: String,
}

struct Run {
    repo: String,
    /// This repository's index in the chain's stored runs (and in `starts`).
    slot: usize,
    /// Commits of this repository walked before this page. Zero means no
    /// earlier page reported anything from it.
    consumed_before: usize,
    walker: HistoryWalker,
    walk: Arc<SpilledRun>,
    consumed: usize,
    offset: usize,
    keys: Vec<TimedOid>,
}

impl Run {
    fn key(&mut self, pos: usize) -> Result<&TimedOid, ToolError> {
        if pos < self.offset || pos >= self.offset + self.keys.len() {
            let end = pos.saturating_add(128).min(self.walk.len());
            let (keys, _) = self
                .walk
                .read(&self.walker, pos..end)
                .map_err(|_| expired(CHAIN_ENDED))?;
            self.offset = pos;
            self.keys = keys;
        }
        Ok(&self.keys[pos - self.offset])
    }

    /// Each repository is sorted by time descending, then full id ascending.
    /// Binary search the global frontier without rescanning its history.
    fn seek(&mut self, after: &Position) -> Result<(), ToolError> {
        let mut lo = 0;
        let mut hi = self.walk.len();
        let repo_order = self.repo.cmp(&after.repo);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let k = self.key(mid)?;
            let order = Reverse(k.time)
                .cmp(&Reverse(after.time))
                .then(repo_order)
                .then_with(|| k.id.as_str().cmp(&after.id));
            if order.is_le() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        self.consumed = lo;
        Ok(())
    }
}

#[derive(Serialize)]
struct Row<'a> {
    repo: &'a str,
    #[serde(flatten)]
    commit: CommitRow,
}

fn skip_repo(repo: &str, reason: &'static str, hint: &'static str) -> Skipped {
    Skipped::new(
        reason,
        SkipScope {
            repo: Some(repo.to_owned()),
            ref_name: None,
        },
        "",
        hint.to_owned(),
    )
}

// Each run is already in time/id order. The repo index follows repo-name order.
// For a tie within one repo the key index therefore follows commit-id order.
type Head = (std::cmp::Reverse<i64>, usize, usize);

fn push_head(
    queue: &mut BTreeSet<Head>,
    run: &mut Run,
    repo: usize,
    pos: usize,
) -> Result<(), ToolError> {
    if pos < run.walk.len() {
        queue.insert((Reverse(run.key(pos)?.time), repo, pos));
    }
    Ok(())
}

const SEARCH_NARROW_HINT: &str = "name repos or a before:/after: window to narrow";
const OUTPUT_CAP_HINT: &str = "the Git output for this visible history exceeds the server byte limit; narrow the repository or revision scope";

/// A batch too large for one Git response can still contain individually
/// readable commits. Split it in order, down to one object when necessary.
fn bounded_metadata(
    walker: &HistoryWalker,
    ids: &[Oid],
    reach: &lanternfish_core::git::history::Reachable,
) -> Result<
    (
        Vec<lanternfish_core::git::history::MaybeMeta>,
        BTreeSet<Oid>,
    ),
    HistoryError,
> {
    let mut work = vec![ids];
    let mut rows = Vec::new();
    let mut oversized = BTreeSet::new();
    while let Some(slice) = work.pop() {
        match walker.commits(slice, reach) {
            Ok(batch) => rows.extend(batch),
            Err(HistoryError::OutputCap) if slice.len() > 1 => {
                let (left, right) = slice.split_at(slice.len() / 2);
                work.push(right);
                work.push(left);
            }
            Err(HistoryError::OutputCap) => {
                if let Some(id) = slice.first() {
                    oversized.insert(id.clone());
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok((rows, oversized))
}

fn bind_search_roots(hasher: &mut blake3::Hasher, visible: &str, roots: &BTreeSet<Oid>) {
    field(hasher, visible.as_bytes());
    hasher.update(&(roots.len() as u64).to_le_bytes());
    for root in roots {
        field(hasher, root.as_str().as_bytes());
    }
}

fn search_refusal(
    ctx: &Ctx,
    note: Option<&'static str>,
    reason: spill::Refusal,
) -> Result<Value, ToolError> {
    let mut env = spill_refusal(ctx, reason, Vec::<Value>::new());
    env.query_note = note;
    let mut answer = serde_json::to_value(env).map_err(|_| ToolError::internal())?;
    answer["meta"] = json!({"merges":"no diff"});
    answer["history"] = json!([]);
    if answer.to_string().len() > ctx.budgets().response_bytes {
        return Err(ToolError::new(ErrorCode::InvalidArgument)
            .detail("the selected history scope exceeds the response byte budget")
            .hint("narrow the repository scope")
            .noted(note.is_some()));
    }
    Ok(answer)
}

/// Bytes kept free in a page's text for what its last lines may say in
/// more words than the header they were counted with (a total that is not
/// available, what ended the page).
const LATE_WORDS: usize = 128;

/// Room kept in the JSON of a fitted page for one entry of a stop that
/// comes after its rows were counted, besides the repository's name.
const LATE_JSON: usize = 512;

/// Room kept on a fitted page, in the text and in the JSON, for the names
/// of the further cuts (`truncation_reason.also`), which are put back
/// after the rows are chosen: the page holds them whatever they are.
const ALSO_ROOM: usize = 96;

/// The bytes the entry `s` adds to the JSON of an answer that has another.
fn entry_json_len(s: &Skipped) -> usize {
    serde_json::to_string(s).map_or(crate::page::PAGE_BYTES, |t| t.len() + 1)
}

/// The entry for `count` commits of `repo` that could not be read.
fn unread(repo: &str, count: u64) -> Skipped {
    let mut s = skip_repo(repo, "history_unavailable", UNAVAILABLE_HINT);
    s.count = Some(count);
    s
}

/// The entry for `count` commits of `repo` whose data is too large.
fn oversize(repo: &str, count: u64) -> Skipped {
    let mut s = skip_repo(repo, "budget", OUTPUT_CAP_HINT);
    s.count = Some(count);
    s
}

impl Request {
    pub(crate) fn run(
        self,
        core: &Core,
        p: &Principal,
        tool: &str,
        cancel: &CancelToken,
        text_args: Option<&Value>,
        page: Option<crate::page::Asked<'_>>,
    ) -> Result<(Value, Continuation), ToolError> {
        let cfg = core.history_config();
        let digest = self.digest(cfg.show_emails);
        let (ctx, resume) = match self.cursor.as_deref() {
            Some(c) => {
                let (ctx, raw) =
                    core.begin_cursor(p, c, "search_code", &digest, self.args.snapshot.as_deref())?;
                let r: Frontier = serde_json::from_str(&raw).map_err(|_| ToolError::internal())?;
                (ctx, Some(r))
            }
            None => (core.begin_history(p, self.args.snapshot.as_deref())?, None),
        };
        let chain = ctx.history_chain.as_ref().ok_or_else(ToolError::internal)?;
        self.serve(core, p, tool, cancel, &ctx, resume, text_args, page)
            .inspect_err(|e| {
                if e.code == ErrorCode::Cancelled {
                    return;
                }
                chain
                    .search
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn serve(
        &self,
        core: &Core,
        p: &Principal,
        tool: &str,
        cancel: &CancelToken,
        ctx: &Ctx,
        resume: Option<Frontier>,
        text_args: Option<&Value>,
        page: Option<crate::page::Asked<'_>>,
    ) -> Result<(Value, Continuation), ToolError> {
        let none = |v: Value| (v, Continuation::default());
        // One page of the answer ([`crate::page`]): its rows are counted
        // against the page in the text and in the JSON, which is always
        // sent with an answer over commits, and the cursor is the way on.
        // Without `page` (a frozen arm, the web UI) the limits are the
        // text's and the response's, as they were.
        let text_args = text_args.or(page.map(|(args, _)| args));
        let fitted = page.is_some();
        let text_limit = if fitted {
            crate::page::PAGE_BYTES
        } else {
            crate::tools::MAX_TEXT_BYTES
        };
        let note = self.query_note();
        let cfg = core.history_config();
        let digest = self.digest(cfg.show_emails);
        let scope = ctx.scope_where(
            self.args.scope.as_ref().and_then(|s| s.repos.as_deref()),
            self.query.rev.as_deref().or(self.args.refs.as_deref()),
            &|repo| self.query.filters.iter().all(|f| f.matches(repo, "")),
        )?;
        let mut groups = BTreeMap::<&str, BTreeSet<Oid>>::new();
        for rf in scope.refs() {
            let tip = Oid::parse(ctx.indexed_commit(rf)).map_err(|_| ToolError::internal())?;
            groups.entry(ctx.ref_name(rf).0).or_default().insert(tip);
        }
        if tool == "explain_query" {
            let refs = scope.refs().len();
            let mut env = Envelope::of(
                ctx,
                scope.skipped.is_empty(),
                None,
                scope.skipped,
                json!({
                    "mode":"commits", "class":"batch", "order":"history", "scope":{"repos":groups.len(), "refs":refs},
                    "author":self.query.author, "before": self.query.before, "after": self.query.after,
                    "case_sensitive":self.query.case_sensitive, "walk_commits":LIST_WALK_COMMITS
                }),
            );
            env.order = ORDER_HISTORY;
            env.query_note = note;
            return serde_json::to_value(env)
                .map(none)
                .map_err(|_| ToolError::internal());
        }
        let mut tips = blake3::Hasher::new_derive_key("lanternfish-search-history-visible-tips-v2");
        let mut starts = Vec::new();
        let response_limit = ctx.budgets().response_bytes;
        let mut minimum_coverage = 2usize;
        for (repo, roots) in groups {
            minimum_coverage = minimum_coverage
                .saturating_add(coverage_entry(repo, 0, Some(0)).to_string().len() + 1);
            if resume.is_none() && minimum_coverage > response_limit {
                return search_refusal(ctx, note, spill::Refusal::ResponseBytes).map(none);
            }
            let handle = ctx.resolve_repo(repo)?;
            bind_search_roots(&mut tips, &tips_digest(ctx, &handle), &roots);
            starts.push((repo, handle, roots.into_iter().collect::<Vec<_>>()));
        }
        let tips = tips.finalize().to_hex().to_string();
        if resume.as_ref().is_some_and(|r| r.tips != tips) {
            return Err(expired(CHAIN_ENDED));
        }
        if minimum_coverage > response_limit {
            return search_refusal(ctx, note, spill::Refusal::ResponseBytes).map(none);
        }
        let limits = Limits::new(timeout(ctx, true), cfg.max_output_bytes);
        cancel.start_clock_within(Some(
            limits.deadline.saturating_duration_since(Instant::now()),
        ));
        let mut skipped = scope.skipped;
        let chain = ctx.history_chain.as_ref().ok_or_else(ToolError::internal)?;
        let slot = || chain.search.lock().unwrap_or_else(|e| e.into_inner());
        // An empty visible scope never consumes a spill slot or spawns Git.
        if starts.is_empty() {
            let mut env = Envelope::of(ctx, skipped.is_empty(), None, skipped, Vec::<Value>::new());
            env.order = ORDER_HISTORY;
            env.query_note = note;
            let mut answer = serde_json::to_value(env).map_err(|_| ToolError::internal())?;
            answer["meta"] = json!({"merges":"no diff"});
            answer["history"] = json!([]);
            if answer.to_string().len() > response_limit {
                return search_refusal(ctx, note, spill::Refusal::ResponseBytes).map(none);
            }
            return Ok(none(answer));
        }
        let storage = if resume.is_some() {
            slot().clone().ok_or_else(|| expired(CHAIN_ENDED))?
        } else {
            match core.history_spills.new_search(&p.id, cfg) {
                Ok(s) => {
                    *slot() = Some(s.clone());
                    s
                }
                Err(e) => return search_refusal(ctx, note, e).map(none),
            }
        };
        let mut enumeration_rows = 0usize;
        let mut enum_budget = false;
        let (first_here, sealed) = {
            let mut state = storage.0.lock().unwrap_or_else(|e| e.into_inner());
            // Every repository from here on has never been enumerated, on this
            // page or an earlier one: a failure is its first encounter.
            let first_here = state.runs.len();
            for (index, (_, handle, roots)) in starts.iter().enumerate().skip(first_here) {
                match cancel.check() {
                    Some(crate::admission::Stop::Cancelled) => {
                        return Err(ToolError::new(ErrorCode::Cancelled));
                    }
                    Some(crate::admission::Stop::Deadline) => {
                        enum_budget = true;
                        break;
                    }
                    None => {}
                }
                let walker = configured_walker(cfg, ctx.history_repo_mirror(handle)?, limits);
                match walker.enumerate(roots) {
                    Ok(walk) => {
                        enumeration_rows = enumeration_rows.saturating_add(walk.len());
                        if let Err(e) = state.append(&walk, cfg) {
                            slot().take();
                            return search_refusal(ctx, note, e).map(none);
                        }
                    }
                    // This per-command limit cannot change on another page.
                    Err(HistoryError::OutputCap) => state
                        .runs
                        .push(RepoRun::Unavailable("budget", OUTPUT_CAP_HINT)),
                    Err(e) => match stop_of(e) {
                        Stop::Error(e) => return Err(e),
                        // The first repository of a page had the whole
                        // deadline to itself. Retrying it on the next page
                        // would time out again, forever: report it instead.
                        Stop::Skip("budget", _) if index == first_here => {
                            state
                                .runs
                                .push(RepoRun::Unavailable("budget", SEARCH_NARROW_HINT));
                            enum_budget = true;
                            break;
                        }
                        Stop::Skip("budget", _) => {
                            enum_budget = true;
                            break;
                        }
                        // On a resumed page too: this repository was never
                        // reported before, so it is skipped, not the chain.
                        Stop::Skip(reason, hint) => {
                            state.runs.push(RepoRun::Unavailable(reason, hint))
                        }
                    },
                }
                if enumeration_rows.div_ceil(10) >= LIST_WALK_COMMITS {
                    enum_budget = true;
                    break;
                }
            }
            (first_here, state.runs.clone())
        };
        let mut runs = Vec::new();
        let mut coverage = BTreeMap::new();
        let rows_before = resume.as_ref().map_or(0, |r| r.rows);
        let mut frontier = resume.as_ref().and_then(|r| r.after.clone());
        for (slot, ((name, handle, _), stored)) in starts.iter().zip(&sealed).enumerate() {
            match stored {
                RepoRun::Unavailable(reason, hint) => {
                    skipped.push(skip_repo(name, reason, hint));
                    coverage.insert(*name, (0, None));
                }
                RepoRun::Empty => {
                    coverage.insert(*name, (0, Some(0)));
                }
                RepoRun::Ready(walk) => {
                    let walker = configured_walker(cfg, ctx.history_repo_mirror(handle)?, limits);
                    let mut run = Run {
                        repo: (*name).to_owned(),
                        slot,
                        consumed_before: 0,
                        walker,
                        walk: walk.clone(),
                        consumed: 0,
                        offset: 0,
                        keys: Vec::new(),
                    };
                    if let Some(f) = &frontier {
                        run.seek(f)?;
                    }
                    run.consumed_before = run.consumed;
                    coverage.insert(*name, (run.consumed, Some(walk.len())));
                    runs.push(run);
                }
            }
        }
        // R130: the indices in `skipped` of the entries the cursor
        // continues (the page boundary), as opposed to every other entry.
        let mut continued = BTreeSet::<usize>::new();
        for (name, _, _) in starts.iter().skip(sealed.len()) {
            // Never enumerated yet: the next page enumerates it first.
            continued.insert(skipped.len());
            skipped.push(skip_repo(name, "budget", SEARCH_NARROW_HINT));
            coverage.insert(*name, (0, None));
        }
        let mut budget = enum_budget;
        let mut queue = BTreeSet::new();
        if !budget {
            for (i, r) in runs.iter_mut().enumerate() {
                let start = r.consumed;
                push_head(&mut queue, r, i, start)?;
            }
        }
        let mut rows = Vec::new();
        // A normal page boundary discloses each unfinished repository.
        // Reserve that envelope as well as its cursor before filling rows.
        let mut page_skips = skipped.clone();
        for run in runs.iter().filter(|run| run.consumed < run.walk.len()) {
            let mut skip = skip_repo(&run.repo, "budget", SEARCH_NARROW_HINT);
            skip.walked_until = Some(i64::MIN);
            page_skips.push(skip);
        }
        let page_end = TruncationReason {
            kind: Truncation::Budget,
            hint: Some("pass cursor to continue the history walk".into()),
            // Rows are chosen without it: see where the answer is finished.
            also: Vec::new(),
        };
        let mut template =
            Envelope::of(ctx, false, Some(page_end), page_skips, Vec::<Value>::new());
        template.order = ORDER_HISTORY;
        template.query_note = note;
        template.before = resume.as_ref().map(|r| r.rows);
        let mut header = serde_json::to_value(template).map_err(|_| ToolError::internal())?;
        header["meta"] = json!({"merges":"no diff"});
        header["history"] = json!([]);
        let mut bytes = header.to_string().len().saturating_add(CURSOR_RESERVE);
        // The JSON of a fitted page is counted against the page as well:
        // `bytes`, which the response's limit is held to as it was, and
        // what that count leaves out.
        let mut beside = 0usize;
        if fitted {
            // What the text below keeps room for, in the JSON: the entry of
            // a repository that stops for good in place of the one its
            // next page would continue, one entry of a late stop, and the
            // names of the further cuts.
            let entry = |s: &Skipped| entry_json_len(s);
            let mut more: Vec<usize> = runs
                .iter()
                .filter(|run| run.consumed < run.walk.len())
                .map(|run| {
                    let unfinished = skip_repo(&run.repo, "budget", SEARCH_NARROW_HINT);
                    let stopped = skip_repo(&run.repo, "history_unavailable", UNAVAILABLE_HINT);
                    let late = skip_repo(&run.repo, "budget", BUDGET_HINT);
                    entry(&stopped)
                        .max(entry(&late))
                        .saturating_sub(entry(&unfinished))
                })
                .collect();
            more.sort_unstable_by_key(|n| Reverse(*n));
            more.truncate(crate::meta::MAX_SKIPPED);
            let longest = runs.iter().map(|run| run.repo.len()).max().unwrap_or(0);
            beside = more.iter().sum::<usize>() + LATE_JSON + longest + ALSO_ROOM;
        }
        // Does the JSON of a fitted page hold `n` more bytes?
        let on_page = |bytes: usize, beside: usize, n: usize| {
            !fitted || bytes + beside + n <= crate::page::PAGE_BYTES
        };
        for (repo, (_, total)) in &coverage {
            bytes = bytes.saturating_add(
                coverage_entry(repo, total.unwrap_or(0), *total)
                    .to_string()
                    .len()
                    + 1,
            );
        }
        // The same count for the text the rows are shown as.
        let mut shown = text_args.map_or(0, |args| {
            let mut page = header.clone();
            page["cursor"] = json!(crate::search_code::cursor_placeholder());
            page["history"] = coverage
                .iter()
                .map(|(repo, (_, total))| coverage_entry(repo, total.unwrap_or(0), *total))
                .collect();
            // A repository that stops for good has another entry than the
            // one its next page would continue; at most this many are shown.
            let entry = |s: &Skipped| crate::tools::entry_text_len(args, s);
            let mut more: Vec<usize> = runs
                .iter()
                .filter(|run| run.consumed < run.walk.len())
                .map(|run| {
                    let unfinished = skip_repo(&run.repo, "budget", SEARCH_NARROW_HINT);
                    let stopped = skip_repo(&run.repo, "history_unavailable", UNAVAILABLE_HINT);
                    let late = skip_repo(&run.repo, "budget", BUDGET_HINT);
                    entry(&stopped)
                        .max(entry(&late))
                        .saturating_sub(entry(&unfinished))
                })
                .collect();
            more.sort_unstable_by_key(|n| Reverse(*n));
            more.truncate(crate::meta::MAX_SKIPPED);
            crate::tools::text_len(tool, args, &page) + more.iter().sum::<usize>() + LATE_WORDS
        });
        if fitted {
            shown += ALSO_ROOM;
        }
        let mut walked = enumeration_rows.div_ceil(10);
        let mut capped = false;
        let mut k_cut = false;
        let mut unparsed = BTreeMap::<usize, u64>::new();
        let mut too_large = BTreeMap::<usize, u64>::new();
        // Runs whose history could not be read on their first encounter:
        // stopped for the rest of the chain (design history §2.1 case 4).
        let mut dead = BTreeSet::<usize>::new();
        'page: while !queue.is_empty() && !budget {
            match cancel.check() {
                Some(crate::admission::Stop::Cancelled) => {
                    return Err(ToolError::new(ErrorCode::Cancelled));
                }
                Some(crate::admission::Stop::Deadline) => {
                    budget = true;
                    break;
                }
                None => {}
            }
            if walked == LIST_WALK_COMMITS {
                budget = true;
                break;
            }
            let mut batch = Vec::new();
            let mut ids = BTreeMap::<usize, Vec<(usize, Oid)>>::new();
            let mut fetch_order = Vec::new();
            while batch.len() < 128.min(LIST_WALK_COMMITS - walked) {
                let Some((_, i, pos)) = queue.pop_first() else {
                    break;
                };
                let k = runs[i].key(pos)?.clone();
                if self.filter.matches_date(k.time) {
                    let group = ids.entry(i).or_default();
                    if group.is_empty() {
                        fetch_order.push((i, batch.len()));
                    }
                    group.push((pos, k.id.clone()));
                }
                batch.push((i, pos, k));
                push_head(&mut queue, &mut runs[i], i, pos + 1)?;
            }
            let mut metas = BTreeMap::new();
            let mut oversized = BTreeSet::new();
            for (i, first_needed) in fetch_order {
                let r = &runs[i];
                match cancel.check() {
                    Some(crate::admission::Stop::Cancelled) => {
                        return Err(ToolError::new(ErrorCode::Cancelled));
                    }
                    Some(crate::admission::Stop::Deadline) => {
                        budget = true;
                        batch.truncate(first_needed);
                        break;
                    }
                    None => {}
                }
                let ids = ids.remove(&i).ok_or_else(ToolError::internal)?;
                let first = ids.first().ok_or_else(ToolError::internal)?.0;
                let end = ids.last().ok_or_else(ToolError::internal)?.0 + 1;
                let (_, reach) = r
                    .walk
                    .read(&r.walker, first..end)
                    .map_err(|_| expired(CHAIN_ENDED))?;
                let ids: Vec<_> = ids.into_iter().map(|(_, id)| id).collect();
                match bounded_metadata(&r.walker, &ids, &reach) {
                    Ok((ms, missing)) => {
                        oversized.extend(missing.into_iter().map(|id| (i, id)));
                        for (id, m) in ms {
                            metas.insert((i, id), m);
                        }
                    }
                    Err(e) => match stop_of(e) {
                        Stop::Error(e) => return Err(e),
                        Stop::Skip("budget", hint) => {
                            skipped.push(skip_repo(&r.repo, "budget", hint));
                            budget = true;
                            batch.truncate(first_needed);
                            break;
                        }
                        // An earlier page already reported commits of this
                        // repository: missing objects mid-chain end it (§3.4).
                        Stop::Skip(_, _) if r.consumed_before > 0 => {
                            return Err(expired(CHAIN_ENDED));
                        }
                        // Never reported before: stop this repository for the
                        // whole chain, so a later page does not meet it again.
                        Stop::Skip(reason, hint) => {
                            skipped.push(skip_repo(&r.repo, reason, hint));
                            storage.0.lock().unwrap_or_else(|e| e.into_inner()).runs[r.slot] =
                                RepoRun::Unavailable(reason, hint);
                            dead.insert(i);
                            queue.retain(|(_, repo, _)| *repo != i);
                        }
                    },
                }
            }
            for (i, pos, key) in batch {
                if dead.contains(&i) {
                    continue;
                }
                let r = &runs[i];
                let at = (i, key.id.clone());
                // The first such commit of a repository adds an entry to the
                // text, which takes its room like a row.
                if let Some(args) = text_args {
                    let entry = |s: Skipped| crate::tools::entry_text_len(args, &s);
                    let most = LIST_WALK_COMMITS as u64;
                    let mut late = 0;
                    if oversized.contains(&at) && !too_large.contains_key(&i) {
                        late += entry(oversize(&r.repo, most));
                    }
                    if matches!(metas.get(&at), Some(None)) && !unparsed.contains_key(&i) {
                        late += entry(unread(&r.repo, most));
                    }
                    // In the JSON of a fitted page too.
                    let mut late_json = 0;
                    if fitted {
                        if oversized.contains(&at) && !too_large.contains_key(&i) {
                            late_json += entry_json_len(&oversize(&r.repo, most));
                        }
                        if matches!(metas.get(&at), Some(None)) && !unparsed.contains_key(&i) {
                            late_json += entry_json_len(&unread(&r.repo, most));
                        }
                    }
                    let full = shown + late > text_limit || !on_page(bytes, beside, late_json);
                    if late > 0 && full && !rows.is_empty() {
                        capped = true;
                        break 'page;
                    }
                    shown += late;
                    beside += late_json;
                }
                if oversized.remove(&at) {
                    *too_large.entry(i).or_default() += 1;
                }
                match metas.remove(&at) {
                    Some(Some(m)) if self.filter.matches_author(&m, cfg.show_emails) => {
                        if rows.len() >= self.k {
                            k_cut = true;
                            break 'page;
                        }
                        let row = serde_json::to_value(Row {
                            repo: &r.repo,
                            commit: commit_row(
                                &key.id,
                                &m,
                                cfg.show_emails,
                                ctx.budgets().line_bytes,
                            ),
                        })
                        .map_err(|_| ToolError::internal())?;
                        let size = serde_json::to_vec(&row)
                            .map_err(|_| ToolError::internal())?
                            .len()
                            + 1;
                        let in_text = text_args
                            .map_or(0, |args| crate::tools::row_text_len(tool, args, &row));
                        let full = bytes + size > ctx.budgets().response_bytes
                            || shown + in_text > text_limit
                            || !on_page(bytes, beside, size);
                        if full && !rows.is_empty() {
                            capped = true;
                            break 'page;
                        }
                        bytes += size;
                        shown += in_text;
                        rows.push(row);
                    }
                    Some(None) => *unparsed.entry(i).or_default() += 1,
                    _ => {}
                }
                frontier = Some(Position {
                    time: key.time,
                    repo: r.repo.clone(),
                    id: key.id.as_str().to_owned(),
                });
                runs[i].consumed = pos + 1;
                walked += 1;
            }
        }
        for (i, n) in unparsed {
            skipped.push(unread(&runs[i].repo, n));
        }
        for (i, n) in too_large {
            skipped.push(oversize(&runs[i].repo, n));
        }
        let live = |i: usize, r: &Run| !dead.contains(&i) && r.consumed < r.walk.len();
        let more = sealed.len() < starts.len() || runs.iter().enumerate().any(|(i, r)| live(i, r));
        // A paginated run reports its own inclusive position even when another
        // repository supplied the global cursor. Enumeration alone has no such time.
        let budget = budget || skipped.iter().any(|s| s.reason == "budget");
        for (i, run) in runs.iter_mut().enumerate() {
            if dead.contains(&i) {
                coverage.insert(starts[run.slot].0, (0, None));
                continue;
            }
            if run.consumed < run.walk.len() {
                let mut skip = skip_repo(&run.repo, "budget", SEARCH_NARROW_HINT);
                if let Some(pos) = run.consumed.checked_sub(1) {
                    skip.walked_until = Some(run.key(pos)?.time);
                }
                // Live and unfinished: the next page resumes it.
                continued.insert(skipped.len());
                skipped.push(skip);
            }
            if let Some(item) = coverage.get_mut(run.repo.as_str()) {
                item.0 = run.consumed;
            }
        }
        let cursor_record = if more {
            let f = Frontier {
                tips,
                after: frontier,
                rows: rows_before + rows.len() as u64,
            };
            let record = serde_json::to_string(&f).map_err(|_| ToolError::internal())?;
            Some(record)
        } else {
            None
        };
        let why = (more || budget).then(|| {
            let kind = if budget {
                Truncation::Budget
            } else if capped {
                Truncation::Cap
            } else {
                Truncation::KLimit
            };
            let hint = if more {
                "pass cursor to continue the history walk"
            } else {
                BUDGET_HINT
            };
            TruncationReason::new(kind, hint)
                .and(Truncation::KLimit, k_cut)
                .and(Truncation::Cap, capped)
        });
        // A page that enumerated, retired and walked nothing would hand on
        // a cursor that restarts where it began: in error mode an agent
        // could follow such pages forever. It continues nothing, so error
        // mode refuses it with the narrowing hint; disclose mode answers it.
        let progressed = sealed.len() > first_here
            || !dead.is_empty()
            || runs.iter().any(|r| r.consumed > r.consumed_before);
        let continuation = if more && progressed {
            continuation_of(&skipped, &continued)
        } else {
            Continuation::default()
        };
        // R130 review HIGH 1: the overflow is judged over the exact list
        // `Envelope` capped, the view's disclosures included.
        // It is made without the rows, as the header they were counted with:
        // the searched repositories are in scope already, and a repository
        // that a commit's subject names is not part of this answer.
        let (mut env, uncapped) = Envelope::of_uncapped(
            ctx,
            why.is_none() && skipped.is_empty(),
            why,
            skipped,
            Vec::<Value>::new(),
        );
        env.results = rows;
        env.order = ORDER_HISTORY;
        env.query_note = note;
        let continuation = with_overflow(continuation, &uncapped, &env.skipped);
        env.before = resume.as_ref().map(|r| r.rows);
        // An ordinary k cut still has an exact top k. Any other shortfall
        // (including a capped disclosure list) keeps the conservative answer.
        if env.skipped.iter().any(|s| s.reason != "budget") {
            env.exact_topk = false;
        }
        let long_row = more && env.results.len() == 1 && shown > crate::tools::MAX_TEXT_BYTES;
        let mut answer = serde_json::to_value(env).map_err(|_| ToolError::internal())?;
        answer["meta"] = json!({"merges":"no diff"});
        answer["history"] = Value::Array(
            coverage
                .into_iter()
                .map(|(repo, (consumed, total))| coverage_entry(repo, consumed, total))
                .collect(),
        );
        if let Some(args) = text_args.filter(|_| long_row) {
            // `shown` counts more than the text may hold: look at the text.
            let mut page = answer.clone();
            page["cursor"] = json!(crate::search_code::cursor_placeholder());
            if !crate::tools::text_fits(tool, args, &page)
                && let Some(Value::String(hint)) = answer.pointer_mut("/truncation_reason/hint")
            {
                hint.push_str(crate::tools::ONE_ROW_CUT);
            }
        }
        // `also` never costs the page a row or its cursor: the page is
        // judged without it, and it is put back if the finished answer has
        // room.
        let also = answer
            .get_mut("truncation_reason")
            .and_then(Value::as_object_mut)
            .and_then(|t| t.remove("also"));
        let cursor_reserve = if more { CURSOR_RESERVE } else { 0 };
        if answer.to_string().len().saturating_add(cursor_reserve) > response_limit {
            // This terminal answer has no cursor. Release even a resumed
            // chain so the reader can immediately retry with a narrower scope.
            slot().take();
            return search_refusal(ctx, note, spill::Refusal::ResponseBytes).map(none);
        }
        if let Some(record) = cursor_record {
            answer["cursor"] = core
                .put_cursor(p, ctx, "search_code", digest, record)?
                .into();
        } else {
            slot().take();
        }
        if let Some(also) = also {
            let mut named = answer.clone();
            named["truncation_reason"]["also"] = also;
            if named.to_string().len() <= response_limit {
                answer = named;
            }
        }
        Ok((answer, continuation))
    }
}

/// R130: the repositories whose `budget` entries in `skipped` are all
/// continuations (indices in `continued`): a repository with any other
/// `budget` entry on the page is left out, so its aggregated entry stays
/// a shortfall.
fn continuation_of(skipped: &[Skipped], continued: &BTreeSet<usize>) -> Continuation {
    let mut repos = BTreeSet::new();
    let mut short = BTreeSet::new();
    for (i, s) in skipped.iter().enumerate() {
        if s.reason != "budget" {
            continue;
        }
        match &s.scope.repo {
            Some(r) if continued.contains(&i) && s.scope.ref_name.is_none() => {
                repos.insert(r.clone());
            }
            Some(r) => {
                short.insert(r.clone());
            }
            // A budget entry scoped to no repository vouches for none.
            None => return Continuation::default(),
        }
    }
    repos.retain(|r| !short.contains(r));
    Continuation {
        repos,
        overflow_continued: false,
    }
}

/// R130: does the `overflow` `finish_skipped` put in `shown` hide only
/// continuation entries of `cont`, or entries that describe the scope
/// without making it short (R147, D101: the rule `check_page` applies to
/// shown entries)? `raw` must be the exact list it capped
/// (with the view's disclosures, [`Envelope::of_uncapped`]). A list holding
/// any view shortfall never vouches, shown or not (belt and braces: an
/// overflow can never stand in front of one).
fn with_overflow(mut cont: Continuation, raw: &[Skipped], shown: &[Skipped]) -> Continuation {
    if !shown.iter().any(|s| s.reason == "overflow") {
        return cont;
    }
    if crate::meta::has_view_shortfall(raw) {
        cont.overflow_continued = false;
        return cont;
    }
    let shown: BTreeSet<_> = shown.iter().map(|s| (&s.scope, s.reason)).collect();
    cont.overflow_continued = raw
        .iter()
        .filter(|s| !shown.contains(&(&s.scope, s.reason)))
        .all(|s| {
            // R147 (D101): an entry that describes the scope vouches as
            // `check_page` reads it when shown; an absence shortfall
            // (`refs_unnameable`) never does.
            (crate::on_incomplete::describes_scope(s.reason)
                && !crate::meta::ABSENCE_SHORTFALL_REASONS.contains(&s.reason))
                || (s.reason == "budget"
                    && s.scope.ref_name.is_none()
                    && s.scope
                        .repo
                        .as_ref()
                        .is_some_and(|r| cont.repos.contains(r)))
        });
    cont
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sk(repo: Option<&str>, reason: &'static str, r#ref: Option<&str>) -> Skipped {
        Skipped::new(
            reason,
            SkipScope {
                repo: repo.map(str::to_owned),
                ref_name: r#ref.map(str::to_owned),
            },
            "",
            "h".to_owned(),
        )
    }

    /// R130: only repositories whose every `budget` entry the cursor
    /// continues are named; an overflow vouches only when what it hides is
    /// all such entries.
    #[test]
    fn continuation_names_only_repositories_no_other_budget_entry_names() {
        let v = vec![
            sk(Some("a"), "budget", None),
            sk(Some("b"), "budget", None),
            sk(Some("b"), "budget", None),
            sk(Some("c"), "budget", None),
            sk(Some("d"), "history_unavailable", None),
        ];
        // `b`'s second entry is a real shortfall (say, too large to read).
        let c = continuation_of(&v, &BTreeSet::from([0, 1, 3]));
        let want: BTreeSet<String> = ["a", "c"].map(str::to_owned).into();
        assert_eq!(c.repos, want);
        // A ref-scoped or repository-less budget entry vouches for nothing.
        let v = vec![sk(Some("a"), "budget", Some("refs/heads/x"))];
        assert!(continuation_of(&v, &BTreeSet::from([0])).repos.is_empty());
        let v = vec![sk(Some("a"), "budget", None), sk(None, "budget", None)];
        assert!(continuation_of(&v, &BTreeSet::from([0])).repos.is_empty());

        // Overflow: 60 continued repositories, then a shortfall of `zz`.
        let mut raw: Vec<_> = (0..60)
            .map(|i| sk(Some(&format!("r{i:02}")), "budget", None))
            .collect();
        let all: BTreeSet<usize> = (0..60).collect();
        let c = continuation_of(&raw, &all);
        let shown = crate::meta::finish_skipped(raw.clone());
        assert!(shown.iter().any(|s| s.reason == "overflow"));
        assert!(with_overflow(c.clone(), &raw, &shown).overflow_continued);
        raw.push(sk(Some("zz"), "budget", None));
        let c = continuation_of(&raw, &all);
        let shown = crate::meta::finish_skipped(raw.clone());
        assert!(!shown.iter().any(|s| s.scope.repo.as_deref() == Some("zz")));
        assert!(!with_overflow(c, &raw, &shown).overflow_continued);
        // Review HIGH 1: a view disclosure (`sync_error` on `zz`) behind
        // the overflow never vouches.
        raw.pop();
        raw.push(sk(Some("zz"), "sync_error", None));
        let c = continuation_of(&raw, &all);
        let shown = crate::meta::finish_skipped(raw.clone());
        assert!(!shown.iter().any(|s| s.reason == "sync_error"));
        assert!(!with_overflow(c, &raw, &shown).overflow_continued);
        // No overflow: nothing to vouch for.
        let raw = vec![sk(Some("a"), "budget", None)];
        let c = continuation_of(&raw, &BTreeSet::from([0]));
        let shown = crate::meta::finish_skipped(raw.clone());
        assert!(!with_overflow(c, &raw, &shown).overflow_continued);
    }

    /// R147 (R130 review-2 LOW 1): an entry that describes the scope
    /// without making the answer short (`repo_unavailable`, path-only,
    /// `no_visible_default`), hidden behind the overflow, vouches as it
    /// would when shown. A hidden `refs_unnameable` (an absence shortfall)
    /// or any view shortfall still does not.
    #[test]
    fn an_overflow_vouches_past_entries_that_describe_the_scope() {
        let all: BTreeSet<usize> = (0..60).collect();
        let judge = |reason: &'static str| {
            let mut raw: Vec<_> = (0..60)
                .map(|i| sk(Some(&format!("r{i:02}")), "budget", None))
                .collect();
            raw.push(sk(Some("zz"), reason, None));
            let c = continuation_of(&raw, &all);
            let shown = crate::meta::finish_skipped(raw.clone());
            assert!(shown.iter().any(|s| s.reason == "overflow"), "{reason}");
            assert!(
                !shown.iter().any(|s| s.scope.repo.as_deref() == Some("zz")),
                "{reason} must sort behind the overflow"
            );
            with_overflow(c, &raw, &shown).overflow_continued
        };
        for reason in ["repo_unavailable", "no_visible_default"]
            .into_iter()
            .chain(crate::meta::PATH_ONLY_REASONS)
        {
            assert!(judge(reason), "{reason} must vouch");
        }
        // Negative controls: an absence shortfall, a view shortfall, an
        // unclassified reason and a non-continuation `budget` entry.
        for reason in ["refs_unnameable", "sync_error", "perm_stale", "unknown_ref"] {
            assert!(!judge(reason), "{reason} must not vouch");
        }
        assert!(!judge("not_a_reason"));
        assert!(!judge("budget"));
    }

    #[test]
    fn cursor_binds_selected_roots_within_the_same_visible_tips() {
        let first = Oid::parse(&"1".repeat(40)).unwrap();
        let second = Oid::parse(&"2".repeat(40)).unwrap();
        let digest = |roots: &[Oid]| {
            let mut hasher = blake3::Hasher::new();
            bind_search_roots(
                &mut hasher,
                "same visible repository tips",
                &roots.iter().cloned().collect(),
            );
            hasher.finalize()
        };
        assert_ne!(
            digest(std::slice::from_ref(&first)),
            digest(std::slice::from_ref(&second))
        );
        assert_eq!(
            digest(&[first.clone(), second.clone()]),
            digest(&[second, first])
        );
    }
}

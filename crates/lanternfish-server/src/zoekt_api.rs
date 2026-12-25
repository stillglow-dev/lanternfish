//! `POST /api/search`: a Zoekt-shaped endpoint for harness parity (design
//! §17.6, as built §21).
//!
//! ```json
//! {"Q": "case:yes (repo:\"^fixtures/alpha$\") content:\"health\"", "Opts": {"MaxDocDisplayCount": 0}}
//! ```
//!
//! - **Same core, same pipeline.** `Q` is parsed as the D8 subset
//!   ([`crate::qs`], `syntax: "zoekt"`) and run by [`Ctx::run`] over
//!   **every visible ref** (`refs/**`), ACL before k, one entry per
//!   `(repo, ref, path)` (no collapsing).
//! - **`Opts`.** `MaxDocDisplayCount` 0 or absent is exhaustive, n is k = n
//!   groups (no [`crate::search_code::MAX_K`] limit here). `MaxWallTime`
//!   (nanoseconds) is a budget on **verification only**: its clock starts
//!   once V = C ∩ VB(P) ∩ scope is known, so planning over postings the
//!   caller cannot see never decides 200 vs `budget`
//!   ([`CancelToken`]). `ChunkMatches: true` is refused (the
//!   reply only has `LineMatches`); `select:` in `Q` is refused (Zoekt has
//!   no such mode). Other fields are accepted and ignored.
//! - **No short lists (error mode, the default).** The Zoekt shape has no
//!   `complete`, so every shortfall is HTTP 422 with `{"Error":
//!   "incomplete: …", "Lanternfish": {…, "skipped": […]}}`. The one
//!   exception is a `k_limit` stop the request asked for: 200, with
//!   `FileCount` = files + 1 (a verified "at least one more", never a
//!   total the core did not verify). `FilesSkipped`, `ShardsSkipped` and
//!   `FilesSkippedDueToCancellation` are always 0 on a 200.
//! - **Disclosed partial results (opt-in, `docs/design/api-search-partial.md`).**
//!   `Opts.Lanternfish.Partial` or `?partial=` (`"error"` | `"disclose"`)
//!   and the deployment's [`ApiSearchPolicy`] settle a mode before any
//!   index work ([`resolve`]). In `disclose` mode a request whose only
//!   shortfalls are disclosed skips (not-indexed refs and repos,
//!   `perm_stale`, `sync_error`, the D37 states in the query's scope)
//!   answers 200 with the results that exist and a `Lanternfish` block
//!   (`complete: false`, `skipped`, `index_lag_s`); `ShardsSkipped` is the
//!   number of distinct visible repos those skips name. A `budget` stop
//!   (byte budget or `MaxWallTime`) stays the error-mode 422 byte for byte:
//!   the caller did not ask for it, and it cuts mid canonical order.
//! - **Status from the finished outcome.** The answer is built in memory
//!   and only then is the status chosen; there is no response-size cap
//!   (the verification budget bounds the outcome). The reply has a
//!   `Content-Length`: the harness client speaks HTTP/1.0, which has no
//!   chunked encoding.
//! - **Lines** are `base64(line + "\n")`, the line as the file's own bytes,
//!   as Zoekt sends them: base64 can carry bytes that are not valid UTF-8,
//!   so nothing is replaced and nothing needs saying (the other tools show
//!   text, and mark it `text_lossy`).
//! - **Context lines** (`Opts.NumContextLines`, D47 item 2): 0 to
//!   [`crate::search_code::MAX_CONTEXT`], the bound of `search_code`'s
//!   `context`; anything else is refused (400), never clamped. With n > 0
//!   each `LineMatch` gets Zoekt's own fields, `Before` and `After`:
//!   base64 of the n whole lines before and after it, each `text + "\n"`
//!   like `Line`, clipped at the file's ends and possibly holding other
//!   matching lines (Zoekt's semantics, which its clients parse; not
//!   `search_code`'s, which drops matched lines from context and cuts long
//!   lines). With 0 or absent the reply is byte for byte as before. The
//!   lines come from the group's own document after ACL; a deadline while
//!   reading them is the `budget` 422.
//! - The class is always batch: this is harness traffic. A request over
//!   the caller's batch in-flight cap ([`crate::admission::InFlight`]) is
//!   `429` with `{"Error": "overloaded: …"}` (the transport adds
//!   `Retry-After`), after the request is checked and before any index
//!   work. So is a search whose results or reply find no room in the memory
//!   that all callers share, once the search has begun.

use std::time::Duration;

use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::admission::{CancelToken, Class, ClockRun, Stop};
use crate::core::{Core, RunOpts, SearchOutcome, Taken};
use crate::error::{ErrorCode, ToolError};
use crate::meta::{
    SkipScope, Skipped, Truncation, finish_skipped, is_informational, with_view_disclosures,
};
use crate::principal::Principal;
use crate::qs::{self, Defaults};
use crate::query_log::LogOutcome;
use crate::tools;

/// The route.
pub const PATH: &str = "/api/search";

/// The `skipped[]` hint when the deadline came while context lines were
/// read (D47 item 2).
pub const CONTEXT_BUDGET_HINT: &str = "the deadline came while context lines were read; ask fewer NumContextLines, \
     a larger MaxWallTime, or a narrower query";

/// The request.
#[derive(Debug, Clone, Deserialize)]
pub struct ApiRequest {
    /// The query string.
    #[serde(rename = "Q")]
    pub q: String,
    /// Zoekt search options (mostly ignored).
    #[serde(rename = "Opts", default)]
    pub opts: ApiOpts,
}

/// The honored part of Zoekt's `SearchOptions`; other fields are ignored.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ApiOpts {
    /// 0: exhaustive; n: k = n groups.
    #[serde(rename = "MaxDocDisplayCount")]
    pub max_doc_display_count: u64,
    /// Deadline in nanoseconds; 0: none.
    #[serde(rename = "MaxWallTime")]
    pub max_wall_time: u64,
    /// Refused when true.
    #[serde(rename = "ChunkMatches")]
    pub chunk_matches: bool,
    /// Context lines before and after each matching line, 0 to
    /// [`crate::search_code::MAX_CONTEXT`] (D47 item 2); others are refused.
    #[serde(rename = "NumContextLines")]
    pub num_context_lines: i64,
    /// lanternfish's own options (`{"Partial": "error" | "disclose"}`);
    /// `Some(Value::Null)` for an explicit `null`, which is refused.
    #[serde(rename = "Lanternfish", deserialize_with = "present")]
    pub lanternfish: Option<Value>,
}

/// Any value present, `null` included (plain `Option` reads `null` as
/// absent, which would turn a refused value into the default).
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// How `/api/search` answers a request with a disclosable shortfall.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PartialMode {
    /// 422 for every shortfall (the default; the "no short lists" contract).
    #[default]
    Error,
    /// 200 with the results that exist, `Lanternfish.complete: false` and
    /// every skip named; a `budget` stop is still a 422.
    Disclose,
}

impl PartialMode {
    /// The wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            PartialMode::Error => "error",
            PartialMode::Disclose => "disclose",
        }
    }

    /// The exact, lowercase spelling; anything else is `None`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "error" => Some(PartialMode::Error),
            "disclose" => Some(PartialMode::Disclose),
            _ => None,
        }
    }
}

/// The deployment's partial-results policy (`[serve.api_search]`, or the
/// standalone server's `--api-search-*` flags).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApiSearchPolicy {
    /// The mode when the request names none.
    pub on_incomplete: PartialMode,
    /// May a request ask for `disclose` when `on_incomplete` is `error`?
    /// A request may always be stricter than the default.
    pub allow_partial_request: bool,
}

impl Default for ApiSearchPolicy {
    fn default() -> Self {
        ApiSearchPolicy {
            on_incomplete: PartialMode::Error,
            allow_partial_request: true,
        }
    }
}

/// The mode `Opts.Lanternfish` names (`None`: absent).
fn body_mode(lf: Option<&Value>) -> Result<Option<PartialMode>, String> {
    let Some(lf) = lf else {
        return Ok(None);
    };
    let Some(obj) = lf.as_object() else {
        return Err(
            "Opts.Lanternfish must be an object, {\"Partial\": \"error\" | \"disclose\"}".into(),
        );
    };
    if let Some(k) = obj.keys().find(|k| k.as_str() != "Partial") {
        return Err(format!(
            "Opts.Lanternfish has an unknown key {k:?}; the only key is \"Partial\""
        ));
    }
    match obj.get("Partial") {
        None => Ok(None),
        Some(v) => match v.as_str().and_then(PartialMode::parse) {
            Some(m) => Ok(Some(m)),
            None => Err(format!(
                "Opts.Lanternfish.Partial must be \"error\" or \"disclose\", not {v}"
            )),
        },
    }
}

/// The mode the URI query's `partial` parameter names (`None`: absent).
/// Other parameters stay ignored, undecoded: only a piece whose name
/// decodes to `partial` is read, and its value strictly
/// (`application/x-www-form-urlencoded`). A repeated or empty `partial` is
/// refused.
fn query_mode(query: Option<&str>) -> Result<Option<PartialMode>, String> {
    let mut found = None;
    for piece in query.unwrap_or("").split('&') {
        let (k, v) = match piece.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (piece, None),
        };
        if crate::web::url::decode_component(k).ok().as_deref() != Some("partial") {
            continue;
        }
        if found.is_some() {
            return Err("?partial= is given more than once".into());
        }
        let v = match v.map(crate::web::url::decode_component) {
            None => String::new(),
            Some(Ok(v)) => v,
            Some(Err(_)) => {
                return Err("?partial= is not valid x-www-form-urlencoded UTF-8".into());
            }
        };
        match PartialMode::parse(&v) {
            Some(m) => found = Some(m),
            None => {
                return Err(format!(
                    "?partial= must be \"error\" or \"disclose\", not {v:?}"
                ));
            }
        }
    }
    Ok(found)
}

/// The effective mode (design `api-search-partial.md` §1.3): a function
/// of the request and the configuration only, decided before any index
/// work, so a refusal says nothing about the data. Body and query agreeing
/// is that value; disagreeing is refused (neither silently wins). A
/// request may always be stricter than the default; asking for `disclose`
/// where the default is `error` and requests may not relax it is refused,
/// never silently downgraded.
pub fn resolve(
    policy: &ApiSearchPolicy,
    body: Option<PartialMode>,
    query: Option<PartialMode>,
) -> Result<PartialMode, String> {
    let requested = match (body, query) {
        (Some(b), Some(q)) if b != q => {
            return Err(format!(
                "Opts.Lanternfish.Partial ({:?}) and ?partial= ({:?}) disagree",
                b.as_str(),
                q.as_str()
            ));
        }
        (b, q) => b.or(q),
    };
    match requested {
        None => Ok(policy.on_incomplete),
        Some(PartialMode::Error) => Ok(PartialMode::Error),
        Some(PartialMode::Disclose)
            if policy.on_incomplete == PartialMode::Error && !policy.allow_partial_request =>
        {
            Err(
                "partial results are not enabled on this server: \"disclose\" \
                 (Opts.Lanternfish.Partial or ?partial=) is refused (its default is \"error\")"
                    .into(),
            )
        }
        Some(PartialMode::Disclose) => Ok(PartialMode::Disclose),
    }
}

/// One reply: the status, the JSON body, and what the query log records.
#[derive(Debug, Clone)]
pub struct ApiReply {
    /// HTTP status.
    pub status: u16,
    /// The JSON body.
    pub body: Vec<u8>,
    /// The outcome for the query log.
    pub outcome: LogOutcome,
    /// The request's logged arguments (`null` when the body did not parse).
    pub log_args: Value,
    /// The shared room `body` takes, given back when it was sent.
    pub taken: Taken,
}

#[derive(Serialize)]
struct Reply<'a> {
    #[serde(rename = "Result")]
    result: ZResult<'a>,
    /// Disclose mode only (always there, complete or not); absent in
    /// error mode, so its 200 is byte for byte as before.
    #[serde(rename = "Lanternfish", skip_serializing_if = "Option::is_none")]
    lanternfish: Option<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ZResult<'a> {
    files: Vec<ZFile<'a>>,
    file_count: u64,
    match_count: u64,
    files_skipped: u64,
    shards_skipped: u64,
    files_skipped_due_to_cancellation: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ZFile<'a> {
    file_name: &'a str,
    repository: &'a str,
    branches: [&'a str; 1],
    version: &'a str,
    line_matches: Vec<ZLine<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ZLine<'a> {
    line: Base64<'a>,
    line_number: u64,
    /// `NumContextLines` > 0 only (absent otherwise, so a reply without
    /// context is byte for byte as before): base64 of the lines before.
    #[serde(skip_serializing_if = "Option::is_none")]
    before: Option<Base64<'a>>,
    /// As `before`, for the lines after.
    #[serde(skip_serializing_if = "Option::is_none")]
    after: Option<Base64<'a>>,
    file_name: bool,
}

/// Bytes, and a `\n` when it is a line without its own, that become base64
/// as the reply is written: the reply is the only copy of them.
#[derive(Clone, Copy)]
struct Base64<'a> {
    bytes: &'a [u8],
    newline: bool,
}

impl Base64<'_> {
    /// Bytes of the base64.
    fn len(self) -> usize {
        (self.bytes.len() + usize::from(self.newline)).div_ceil(3) * 4
    }
}

impl Serialize for Base64<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if !self.newline {
            return s.serialize_str(&base64(self.bytes));
        }
        let mut b = Vec::with_capacity(self.bytes.len() + 1);
        b.extend_from_slice(self.bytes);
        b.push(b'\n');
        s.serialize_str(&base64(&b))
    }
}

/// Standard base64 with padding.
pub fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(char::from(A[(n >> 18) as usize & 63]));
        out.push(char::from(A[(n >> 12) as usize & 63]));
        out.push(if c.len() > 1 {
            char::from(A[(n >> 6) as usize & 63])
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            char::from(A[n as usize & 63])
        } else {
            '='
        });
    }
    out
}

/// The hint here of every refused `rev:` term: this endpoint takes none,
/// so it never names one.
const DROP_REV: &str = "drop the rev: term: /api/search always searches every visible, \
     indexed branch and tag; to choose refs use search_code with refs";

fn error_reply(e: &ToolError, log_args: Value) -> ApiReply {
    let mut msg = e.code.as_str().to_string();
    if let Some(d) = &e.detail {
        msg.push_str(": ");
        msg.push_str(d);
    }
    if let Some(h) = &e.hint {
        msg.push_str(" (");
        msg.push_str(h);
        msg.push(')');
    }
    ApiReply {
        status: tools::http_status(e.code),
        body: serde_json::to_vec(&json!({"Error": msg})).unwrap_or_default(),
        outcome: LogOutcome::error(e.code),
        log_args,
        taken: Taken::default(),
    }
}

fn bad(detail: &str, log_args: Value) -> ApiReply {
    error_reply(
        &ToolError::new(ErrorCode::InvalidArgument).detail(detail),
        log_args,
    )
}

/// The wall-time budget of `opts` (none when 0).
fn budget(opts: &ApiOpts) -> Option<Duration> {
    (opts.max_wall_time > 0).then(|| Duration::from_nanos(opts.max_wall_time))
}

/// A cancel token for `body`'s `MaxWallTime` (none when absent or the
/// body does not parse). The transport sets it on client disconnect. The
/// budget clock starts post-ACL ([`CancelToken`]), not here.
pub fn cancel_token(body: &[u8]) -> CancelToken {
    match serde_json::from_slice::<ApiRequest>(body)
        .ok()
        .and_then(|r| budget(&r.opts))
    {
        Some(b) => CancelToken::with_budget(b),
        None => CancelToken::new(),
    }
}

/// Answer one `/api/search` body for `p` under the default policy, with
/// no URI query.
pub fn api_search(core: &Core, p: &Principal, body: &[u8], cancel: CancelToken) -> ApiReply {
    api_search_with(core, p, body, None, &ApiSearchPolicy::default(), cancel)
}

/// Answer one `/api/search` request for `p`: its body, its URI query
/// string (only `partial` is read), under the deployment's `policy`.
pub fn api_search_with(
    core: &Core,
    p: &Principal,
    body: &[u8],
    query: Option<&str>,
    policy: &ApiSearchPolicy,
    cancel: CancelToken,
) -> ApiReply {
    let req: ApiRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => {
            return bad(
                &format!("the body must be {{\"Q\": <query string>, \"Opts\": {{…}}}}: {e}"),
                Value::Null,
            );
        }
    };
    let mut log_args = json!({
        "Q": req.q,
        "MaxDocDisplayCount": req.opts.max_doc_display_count,
        "MaxWallTime": req.opts.max_wall_time,
    });
    // Settled before anything else is checked or run.
    let mode = match body_mode(req.opts.lanternfish.as_ref())
        .and_then(|b| Ok((b, query_mode(query)?)))
        .and_then(|(b, q)| resolve(policy, b, q))
    {
        Ok(m) => m,
        Err(d) => return bad(&d, log_args),
    };
    log_args["Partial"] = json!(mode.as_str());
    if req.opts.chunk_matches {
        return bad(
            "ChunkMatches is not supported; this endpoint answers LineMatches only",
            log_args,
        );
    }
    // Zoekt's context lines (D47 item 2), within `search_code`'s bound.
    // Out of range is refused, never clamped: fewer lines than asked would
    // be a silent shortfall. Logged only when asked, so other lines are
    // unchanged.
    let max_ctx = crate::search_code::MAX_CONTEXT as i64;
    let n_ctx = req.opts.num_context_lines;
    if n_ctx != 0 {
        log_args["NumContextLines"] = json!(n_ctx);
    }
    if !(0..=max_ctx).contains(&n_ctx) {
        return bad(&format!("NumContextLines must be 0 to {max_ctx}"), log_args);
    }
    let n_ctx = n_ctx as usize;
    let k = match req.opts.max_doc_display_count {
        0 => None,
        n => Some(usize::try_from(n).unwrap_or(usize::MAX)),
    };
    let parsed = match qs::parse(
        &req.q,
        Defaults {
            regex: true,
            case_sensitive: None,
        },
    ) {
        Ok(p) => p,
        Err(e) => {
            return error_reply(&qs::rev_refusal_with(e, DROP_REV), log_args);
        }
    };
    if parsed.select.is_some() {
        return error_reply(
            &ToolError::new(ErrorCode::InvalidQuery)
                .detail("select: is not supported on /api/search")
                .hint("use search_code with mode=files or repo_counts"),
            log_args,
        );
    }
    // D63 item 6: Zoekt has no `rev:`, and this endpoint has no `refs`
    // parameter and always searches `refs/**`.
    if parsed.rev.is_some() {
        return error_reply(
            &ToolError::new(ErrorCode::InvalidQuery)
                .detail("rev: is not supported on /api/search")
                .hint(DROP_REV),
            log_args,
        );
    }
    let program = parsed.program;
    let outcome = (|| {
        // The caller's in-flight cap (D46 item 1), batch like the search,
        // after the request is checked and before any index work.
        let _slot =
            core.in_flight()
                .admit(&p.id, crate::admission::Surface::Agent, Class::Batch)?;
        let ctx = core.begin(p, None)?;
        let all = ["refs/**".to_string()];
        let scope = ctx.scope_where(None, Some(&all), &|r| program.repo_may_pass(r))?;
        let opts = RunOpts {
            k,
            class: Class::Batch,
            line_text: true,
            shown: None,
            cancel,
            per_repo_limit: None,
            post: None,
            rank: None,
        };
        let mut o = ctx.run(&program, &scope, &opts)?;
        // R107: a match among files at non-UTF-8 paths (never indexed,
        // never nameable) is a shortfall, so the 422, never a short list.
        // Path-only files are not listed here (they never were).
        crate::search_code::path_only_skips(
            &ctx,
            &program,
            &scope,
            &opts.cancel,
            false,
            None,
            &mut o,
        )?;
        let shape = Shape {
            k,
            mode,
            context: n_ctx,
        };
        render(&ctx, &shape, o, &opts.cancel, log_args.clone())
    })();
    match outcome {
        Ok(r) => r,
        Err(e) => error_reply(&e, log_args),
    }
}

/// What a request asked of the reply.
struct Shape {
    k: Option<usize>,
    mode: PartialMode,
    /// `NumContextLines` (0 to [`crate::search_code::MAX_CONTEXT`]).
    context: usize,
}

/// The `Before` and `After` of each matching line of each group, as Zoekt
/// fills them (`index/contentprovider.go`): the `n` whole lines before and
/// after the line, clipped at the file's ends, other matching lines
/// included, each as the file's own bytes and a `\n`, like `Line`. They are
/// parts of the group's own document, the content its lines were verified
/// against, after ACL. `Err(stop)` when the deadline or a cancel came
/// first; an unreadable document is an error, never missing context.
type Windows<'a> = Vec<Vec<(Base64<'a>, Base64<'a>)>>;

/// Why there are no [`Windows`].
enum Short {
    Stop(Stop),
    /// More than the room for them.
    Room,
}

/// The most the fixed part of a line of the reply takes, and of a file.
const LINE_BYTES: usize = 64;
const FILE_BYTES: usize = 256;
/// What `Before` and `After` add to a line's fixed part, and take in memory.
const CONTEXT_BYTES: usize = 32 + std::mem::size_of::<(Base64<'_>, Base64<'_>)>();

/// The bytes of line `n` of `g` as the reply has them.
fn own_line<'a>(g: &'a crate::core::Group, n: u64, text: &'a str) -> Base64<'a> {
    Base64 {
        bytes: g.raw_line(n).unwrap_or(text.as_bytes()),
        newline: true,
    }
}

/// About how much of the reply `groups` are, without context: a file's
/// lines, its own bytes, are repeated at every place it stands at.
fn reply_bytes(ctx: &crate::core::Ctx, groups: &[crate::core::Group]) -> usize {
    groups
        .iter()
        .map(|g| {
            let (repo, rf) = ctx.ref_name(&g.rf);
            let lines: usize = g
                .lines
                .iter()
                .map(|(n, t)| LINE_BYTES + own_line(g, n, t).len())
                .sum();
            // Escaped, a name can be six times as long.
            let names: usize = [repo, rf, &g.path]
                .iter()
                .map(|n| serde_json::to_vec(n).map_or(0, |v| v.len()))
                .sum();
            FILE_BYTES + names + lines
        })
        .fold(0, usize::saturating_add)
}

fn context_windows<'a>(
    ctx: &'a crate::core::Ctx,
    groups: &[crate::core::Group],
    n: usize,
    mut room: usize,
    cancel: &CancelToken,
) -> Result<Result<Windows<'a>, Short>, ToolError> {
    // Re-reading verified (visible) files is post-ACL work: the call's
    // time budget runs again for it, as for `search_code`'s context.
    let _clock = ClockRun::start(cancel, ctx.budgets().wall(Class::Batch));
    let mut out = Vec::with_capacity(groups.len());
    for g in groups {
        if let Some(stop) = cancel.check() {
            return Ok(Err(Short::Stop(stop)));
        }
        let content = ctx.doc_content(ctx.group_doc(g)?)?;
        // Where each line starts, and where the last one ends.
        let mut starts: Vec<usize> = lanternfish_core::split_lines(content)
            .map(|(_, l)| l.as_ptr() as usize - content.as_ptr() as usize)
            .collect();
        let total = starts.len();
        starts.push(content.len());
        let join = |from: usize, to: usize| {
            let bytes = match from < to {
                true => &content[starts[from]..starts[to]],
                false => &[][..],
            };
            Base64 {
                bytes,
                // Only the last line can lack its own.
                newline: !bytes.is_empty() && bytes.last() != Some(&b'\n'),
            }
        };
        let mut of = Vec::with_capacity(g.lines.len());
        for (no, _) in g.lines.iter() {
            // `no` is 1-based; line `no` is `lines[no - 1]`.
            let i = (no as usize).saturating_sub(1).min(total);
            let w = (
                join(i.saturating_sub(n), i),
                join((i + 1).min(total), (i + 1 + n).min(total)),
            );
            match room.checked_sub(CONTEXT_BYTES + w.0.len() + w.1.len()) {
                Some(left) => room = left,
                None => return Ok(Err(Short::Room)),
            }
            of.push(w);
        }
        out.push(of);
    }
    Ok(Ok(out))
}

fn render(
    ctx: &crate::core::Ctx,
    shape: &Shape,
    mut o: SearchOutcome,
    cancel: &CancelToken,
    log_args: Value,
) -> Result<ApiReply, ToolError> {
    let (k, mode) = (shape.k, shape.mode);
    // Context first, while the outcome can still answer 200 (an engine
    // stop of its own is a 422 whatever the context). A deadline here is
    // a `budget` stop like any other: the reply is the 422, never lines
    // without their context.
    // So is a reply past the bytes one answer may hold.
    // Cut for want of shared room: nothing is sent, and it may fit later.
    if o.no_room {
        return Err(crate::admission::no_room());
    }
    let mut windows: Option<Windows<'_>> = None;
    // The reply is held beside the results until it is sent.
    let mut size = 0;
    if matches!(o.truncation, None | Some(Truncation::KLimit)) {
        let most = ctx.budgets().held_bytes;
        size = reply_bytes(ctx, &o.groups);
        let room = most.checked_sub(size);
        let short = match room {
            None => Some(("Q", crate::core::HELD_HINT)),
            Some(_) if shape.context == 0 => None,
            Some(room) => match context_windows(ctx, &o.groups, shape.context, room, cancel)? {
                Ok(w) => {
                    let all = w.iter().flatten();
                    size += all
                        .map(|(a, b)| CONTEXT_BYTES + a.len() + b.len())
                        .sum::<usize>();
                    windows = Some(w);
                    None
                }
                Err(Short::Stop(Stop::Cancelled)) => {
                    return Err(ToolError::new(ErrorCode::Cancelled));
                }
                Err(Short::Stop(Stop::Deadline)) => Some(("NumContextLines", CONTEXT_BUDGET_HINT)),
                Err(Short::Room) => Some(("NumContextLines", crate::core::HELD_HINT)),
            },
        };
        if let Some((param, hint)) = short {
            o.complete = false;
            o.truncation = Some(Truncation::Budget);
            o.skipped.push(Skipped::new(
                "budget",
                SkipScope::default(),
                param,
                hint.to_string(),
            ));
        }
    }
    // A host-level `perm_stale` disclosure is a shortfall here too (as in
    // `Envelope::of`): the view may hold less than the principal can read,
    // so the endpoint answers 422 rather than a list that may be short.
    // So is a visible repo's `sync_error` (TM-G8).
    // A visible ref or repo not indexed yet is one too (TM-G10).
    let all_skipped = with_view_disclosures(o.skipped, ctx);
    let perm_stale = crate::meta::has_view_shortfall(&all_skipped);
    // R121: the scope is `refs/**`, a ref glob. On an answer with no
    // files, refs that cannot be named (`refs_unnameable`, of visible
    // repos only) were never searched: a shortfall, not informational.
    let absent = o.groups.is_empty();
    let is_informational = |r: &str| {
        is_informational(r) && !(absent && crate::meta::ABSENCE_SHORTFALL_REASONS.contains(&r))
    };
    // Before the 50-entry cap: its overflow entry is not informational.
    let only_informational = all_skipped.iter().all(|s| is_informational(s.reason));
    // Disclose mode's `ShardsSkipped`: the distinct repos the entries that
    // make error mode answer 422 name (every one a visible repo or the
    // caller's string), counted before the cap so `overflow` never
    // undercounts. `perm_stale` names no repo and adds none.
    let shards_skipped = all_skipped
        .iter()
        .filter(|s| !is_informational(s.reason))
        .filter_map(|s| s.scope.repo.as_deref())
        .collect::<BTreeSet<_>>()
        .len() as u64;
    let skipped = finish_skipped(all_skipped);
    let requested_k_stop = k.is_some() && o.truncation == Some(Truncation::KLimit);
    // D37: an informational entry (a repo its code host made unavailable)
    // names a state without making the list short.
    let ok = only_informational && !perm_stale && (o.complete || requested_k_stop);
    // Disclose mode answers 200 unless the engine stopped on its own (a
    // `budget` stop, which is not disclosable: see the module docs).
    let disclosed = mode == PartialMode::Disclose && (o.truncation.is_none() || requested_k_stop);
    let truncation = o.truncation.map(|t| {
        serde_json::to_value(t)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    });
    if !ok && !disclosed {
        // A requested k stop is not the shortfall; name what is.
        let cut = truncation.clone().filter(|_| !requested_k_stop);
        let what = cut.unwrap_or_else(|| {
            skipped
                .iter()
                .find(|s| !is_informational(s.reason))
                .map_or("incomplete", |s| s.reason)
                .to_string()
        });
        let mut body = json!({
            "Error": format!(
                "incomplete: {what}; this endpoint never returns a short list (see Lanternfish.skipped)"
            ),
            "Lanternfish": {
                "complete": o.complete && only_informational && !perm_stale,
                "truncation": truncation,
                "skipped": skipped,
            },
        });
        // Only where the view tracks the index (TM-G10), so static
        // deployments answer byte for byte as before.
        if let Some(lag) = ctx.index_lag_s() {
            body["Lanternfish"]["index_lag_s"] = json!(lag);
        }
        return Ok(ApiReply {
            status: 422,
            body: serde_json::to_vec(&body).unwrap_or_default(),
            outcome: LogOutcome {
                complete: Some(false),
                truncation: Some(what),
                rows: Some(o.groups.len() as u64),
                error: None,
            },
            log_args,
            taken: Taken::default(),
        });
    }
    let mut taken = ctx.take_reply(size)?;
    let mut match_count = 0u64;
    let files: Vec<ZFile<'_>> = o
        .groups
        .iter()
        .enumerate()
        .map(|(gi, g)| {
            let (repo, rf) = ctx.ref_name(&g.rf);
            match_count += g.lines.len() as u64;
            let win = windows.as_ref().and_then(|w| w.get(gi));
            ZFile {
                file_name: &g.path,
                repository: repo,
                branches: [rf],
                version: ctx.indexed_commit(&g.rf),
                line_matches: g
                    .lines
                    .iter()
                    .enumerate()
                    .map(|(li, (n, t))| {
                        let (before, after) = match win.and_then(|w| w.get(li)) {
                            Some((x, y)) => (Some(*x), Some(*y)),
                            None => (None, None),
                        };
                        ZLine {
                            // The file's own bytes, which base64 can carry.
                            line: own_line(g, n, t),
                            line_number: n,
                            before,
                            after,
                            file_name: false,
                        }
                    })
                    .collect(),
            }
        })
        .collect();
    let rows = files.len() as u64;
    let file_count = rows + u64::from(requested_k_stop);
    let (lanternfish, shards_skipped, outcome) = if mode == PartialMode::Disclose {
        // Never `true` while an entry error mode would refuse is listed
        // (`perm_stale` among them).
        let complete = o.complete && only_informational && !perm_stale;
        // The log names what made it short: the first such entry, else
        // the requested k stop.
        let short = skipped
            .iter()
            .find(|s| !is_informational(s.reason))
            .map(|s| s.reason.to_string())
            .or_else(|| truncation.clone());
        let mut lf = json!({
            "complete": complete,
            "truncation": truncation,
            "skipped": skipped,
        });
        if let Some(lag) = ctx.index_lag_s() {
            lf["index_lag_s"] = json!(lag);
        }
        let outcome = LogOutcome {
            complete: Some(complete),
            truncation: if complete { None } else { short },
            rows: Some(rows),
            error: None,
        };
        (Some(lf), shards_skipped, outcome)
    } else {
        let outcome = LogOutcome {
            complete: Some(!requested_k_stop),
            truncation,
            rows: Some(rows),
            error: None,
        };
        (None, 0, outcome)
    };
    let reply = Reply {
        result: ZResult {
            files,
            file_count,
            match_count,
            files_skipped: 0,
            shards_skipped,
            files_skipped_due_to_cancellation: 0,
        },
        lanternfish,
    };
    // At once: a buffer that grows would be held twice.
    let mut body = Vec::with_capacity(size + 1024);
    match serde_json::to_writer(&mut body, &reply) {
        Ok(()) => {
            // `size` was a little more than it takes.
            taken.keep(body.len());
            Ok(ApiReply {
                status: 200,
                body,
                outcome,
                log_args,
                taken,
            })
        }
        Err(_) => Err(ToolError::internal()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(i.as_bytes()), o);
        }
        assert_eq!(base64(&[0xff, 0xfe, 0x00]), "//4A");
    }

    #[test]
    fn huge_wall_time_does_not_overflow() {
        let o = ApiOpts {
            max_wall_time: u64::MAX,
            ..Default::default()
        };
        assert!(budget(&o).is_some());
        assert!(budget(&ApiOpts::default()).is_none());
        let t = cancel_token(br#"{"Q": "e", "Opts": {"MaxWallTime": 18446744073709551615}}"#);
        t.start_clock();
        assert_eq!(t.check(), None);
    }
}

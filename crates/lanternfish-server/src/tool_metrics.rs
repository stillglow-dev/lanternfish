//! Per-tool request metrics for the operator listener: calls by tool,
//! transport and outcome, a duration histogram by tool, and incomplete
//! answers by reason. Local only: the daemon renders [`ToolMetrics::render`]
//! on its ops `/metrics` (Prometheus text, hand-written like the other
//! `lf_*` families); nothing is exported or pushed, and the dev binary has
//! no listener for it.
//!
//! - **Where.** Every call is measured on the blocking thread that runs it:
//!   in [`crate::http::call_logged`] (`/v1/tools/{tool}`, `/mcp` and the web
//!   UI's tool calls) and in the `/api/search` route (which runs the engine
//!   directly, not through [`crate::tools::call`]). A dropped request
//!   (client gone) cancels the work but not the measurement, so a
//!   cancelled call is counted once, as `cancelled`; a panic in a tool is
//!   counted once, as `internal`, by [`Call`]'s drop.
//! - **Fixed labels only.** `tool` is a name this server serves (its
//!   arm's tools, the web UI's tools, and `search` for `/api/search`),
//!   `transport` one of [`TRANSPORTS`], `outcome` `ok` or a stable
//!   [`ErrorCode`], `reason` one of [`REASONS`]. A tool name outside the
//!   table and an `unknown_tool` refusal are not counted, so a caller's
//!   string never becomes a label value. Requests refused before a tool
//!   runs (401, a forbidden origin, a body over the limit, a body that is
//!   not JSON) are not tool calls and are not counted here. Nothing is
//!   labelled by principal, token, repository, ref, path or query.
//! - **No lock.** Counters are atomics in tables sized at construction;
//!   recording never blocks and nothing is held across a call.
//! - **Series.** A series is rendered once its value is non-zero. The
//!   bound is `tools x 4 transports x 28 outcomes` for calls (the outcome
//!   codes are not grouped: in practice a handful of combinations occur),
//!   `tools x 6` for incomplete answers, `tools x 15` for the histogram
//!   and `tools x 4 transports x 2 classes` for in-flight refusals.
//! - **In-flight refusals.** A call refused over its principal's cap
//!   ([`crate::admission::InFlight`]) counts in [`CALLS`] with outcome
//!   `overloaded` and in [`REFUSED`] by its [`Class`], and is not timed in
//!   [`DURATION`] (it ran nothing). The other calls that answer
//!   `overloaded` count in the same places ([`REFUSED`]). Which principal
//!   hit its cap is in the query log (when on, as a keyed hash), never in a
//!   label; nor is whether the web UI's or the agents' cap was hit, beyond
//!   `transport="ui"`.
//! - **Replies not sent.** A reply that finds no room among those that wait
//!   to be read becomes a 429 after its call was counted, with the outcome
//!   the call had. [`REPLIES_REFUSED`] counts these, without a label.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::admission::Class;
use crate::error::{ErrorCode, ToolError};
use crate::query_log::LogOutcome;
use crate::tools::ToolOutput;
use crate::toolset::Toolset;

/// The `transport` label values: the query log's names (`http`, `mcp`,
/// `ui` for the web UI's tool calls, `api_search` for `/api/search`).
pub const TRANSPORTS: [&str; 4] = ["http", "mcp", "ui", "api_search"];

/// The `tool` label of `/api/search` calls (the query log's name).
pub const API_SEARCH_TOOL: &str = "search";

/// The `reason` label values of [`INCOMPLETE`]: the envelope's
/// `truncation_reason.kind`, `skipped` for `complete: false` without one
/// (a `skipped[]` shortfall), and `other` for a kind this table does not
/// know (never dropped).
pub const REASONS: [&str; 6] = ["k_limit", "budget", "cap", "repo_cap", "skipped", "other"];

/// Histogram upper bounds in seconds (search latencies: a few ms for a
/// selective query to tens of seconds for an exhaustive batch one).
pub const BUCKETS_S: [f64; 14] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// Calls by tool, transport and outcome.
pub const CALLS: &str = "lf_tool_calls_total";
/// Call duration by tool (every counted call except one refused as
/// `overloaded`, which ran nothing or was refused for want of room).
pub const DURATION: &str = "lf_tool_call_duration_seconds";
/// Incomplete answers by tool and reason.
pub const INCOMPLETE: &str = "lf_tool_incomplete_total";
/// Calls refused over the caller's in-flight cap, large searches refused for
/// want of room, and pages of `list_commits` that waited too long for another
/// page of the same listing, by tool, transport and class.
pub const REFUSED: &str = "lf_tool_in_flight_refused_total";

/// Replies to signed-in callers that were made and not sent, because the
/// replies that wait to be read left no room: tool calls (counted in
/// [`CALLS`] with the outcome they had), errors and web pages.
pub const REPLIES_REFUSED: &str = "lf_replies_refused_total";

/// `ok` plus every error code.
const OUTCOMES: usize = 1 + ErrorCode::ALL.len();
/// Bucket slots per tool: one per bound plus `+Inf`.
const SLOTS: usize = BUCKETS_S.len() + 1;

fn outcome_name(i: usize) -> &'static str {
    match i {
        0 => "ok",
        i => ErrorCode::ALL[i - 1].as_str(),
    }
}

/// What a finished call contributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// An answer; `incomplete` is its [`REASONS`] entry when
    /// `complete` is false.
    Ok {
        /// Why not complete.
        incomplete: Option<&'static str>,
    },
    /// A tool error.
    Error(ErrorCode),
}

/// The fixed [`REASONS`] entry of an incomplete answer's truncation
/// kind (`None`: no kind given).
fn reason_of(kind: Option<&str>) -> &'static str {
    match kind {
        None => "skipped",
        Some(k) => REASONS[..4]
            .iter()
            .find(|r| **r == k)
            .copied()
            .unwrap_or("other"),
    }
}

impl Outcome {
    /// The outcome of a dispatched tool call.
    pub fn of(r: &Result<ToolOutput, ToolError>) -> Self {
        match r {
            Err(e) => Outcome::Error(e.code),
            Ok(o) => {
                let s = &o.structured;
                let incomplete =
                    (s.get("complete").and_then(Value::as_bool) == Some(false)).then(|| {
                        reason_of(s.pointer("/truncation_reason/kind").and_then(Value::as_str))
                    });
                Outcome::Ok { incomplete }
            }
        }
    }

    /// The outcome of an `/api/search` reply, from its log outcome. A
    /// `422` (the endpoint's refusal of a short list) is an answer that
    /// says it is incomplete. The log names the truncation kind or the
    /// first skip reason; a name that is not a truncation kind is a
    /// `skipped[]` shortfall.
    pub fn of_api(o: &LogOutcome) -> Self {
        if let Some(code) = o.error {
            return Outcome::Error(
                ErrorCode::ALL
                    .into_iter()
                    .find(|c| c.as_str() == code)
                    .unwrap_or(ErrorCode::Internal),
            );
        }
        let incomplete = (o.complete == Some(false)).then(|| match o.truncation.as_deref() {
            Some(k) if REASONS[..4].contains(&k) => reason_of(Some(k)),
            _ => "skipped",
        });
        Outcome::Ok { incomplete }
    }
}

/// The counters of one server.
#[derive(Debug)]
pub struct ToolMetrics {
    tools: Vec<&'static str>,
    /// `[tool][transport][outcome]`.
    calls: Box<[AtomicU64]>,
    /// `[tool][reason]`.
    incomplete: Box<[AtomicU64]>,
    /// `[tool][slot]`, not cumulative.
    buckets: Box<[AtomicU64]>,
    /// `[tool]`, microseconds.
    sum_us: Box<[AtomicU64]>,
    /// `[tool][transport][class]`.
    refused: Box<[AtomicU64]>,
    replies_refused: AtomicU64,
}

fn zeros(n: usize) -> Box<[AtomicU64]> {
    (0..n).map(|_| AtomicU64::new(0)).collect()
}

impl ToolMetrics {
    /// Counters for exactly `tools` (deduplicated, order kept) plus
    /// [`API_SEARCH_TOOL`].
    pub fn new(tools: impl IntoIterator<Item = &'static str>) -> Self {
        let mut t: Vec<&'static str> = Vec::new();
        for n in tools.into_iter().chain([API_SEARCH_TOOL]) {
            if !t.contains(&n) {
                t.push(n);
            }
        }
        let n = t.len();
        ToolMetrics {
            tools: t,
            calls: zeros(n * TRANSPORTS.len() * OUTCOMES),
            incomplete: zeros(n * REASONS.len()),
            buckets: zeros(n * SLOTS),
            sum_us: zeros(n),
            refused: zeros(n * TRANSPORTS.len() * Class::ALL.len()),
            replies_refused: AtomicU64::new(0),
        }
    }

    /// Counters for what `set` serves: its tools and the web UI's.
    pub fn for_toolset(set: &Toolset) -> Self {
        Self::new(set.names().into_iter().chain(crate::tools::UI_TOOLS))
    }

    /// Start measuring a call of `tool` on `transport`; `None` (not
    /// measured) when either is outside the fixed tables.
    pub fn start(&self, transport: &str, tool: &str) -> Option<Call<'_>> {
        let transport = TRANSPORTS.iter().position(|t| *t == transport)?;
        let tool = self.tools.iter().position(|t| *t == tool)?;
        Some(Call {
            m: self,
            tool,
            transport,
            started: Instant::now(),
            done: false,
        })
    }

    fn record(&self, tool: usize, transport: usize, o: Outcome, elapsed: Duration) {
        let outcome = match o {
            // A name outside the table never reaches here; a served name
            // the transport refuses (the UI's list, `lf_nav_outline` over
            // `/v1`) is the same "no such tool" and is not counted either.
            Outcome::Error(ErrorCode::UnknownTool) => return,
            Outcome::Error(c) => 1 + c.index(),
            Outcome::Ok { incomplete } => {
                if let Some(r) = incomplete {
                    let r = REASONS.iter().position(|x| *x == r).unwrap_or(5);
                    self.incomplete[tool * REASONS.len() + r].fetch_add(1, Ordering::Relaxed);
                }
                0
            }
        };
        debug_assert!(outcome < OUTCOMES, "ErrorCode::ALL is missing a code");
        if let Some(c) = self
            .calls
            .get((tool * TRANSPORTS.len() + transport) * OUTCOMES + outcome)
        {
            c.fetch_add(1, Ordering::Relaxed);
        }
        // A call refused over its principal's in-flight cap ran nothing:
        // its microseconds would only pull the histogram down. It is
        // counted above and in the refusal family, not timed.
        if o == Outcome::Error(ErrorCode::Overloaded) {
            return;
        }
        let s = elapsed.as_secs_f64();
        let slot = BUCKETS_S
            .iter()
            .position(|b| s <= *b)
            .unwrap_or(BUCKETS_S.len());
        self.buckets[tool * SLOTS + slot].fetch_add(1, Ordering::Relaxed);
        self.sum_us[tool].fetch_add(
            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Count a reply that was made and not sent for want of room.
    pub(crate) fn reply_refused(&self) {
        self.replies_refused.fetch_add(1, Ordering::Relaxed);
    }

    /// Replies that were made and not sent for want of room.
    pub fn replies_refused(&self) -> u64 {
        self.replies_refused.load(Ordering::Relaxed)
    }

    /// The five families as Prometheus text: `# HELP` and `# TYPE`
    /// always, series once non-zero.
    pub fn render(&self) -> String {
        let mut s = String::new();
        let get = |v: &[AtomicU64], i: usize| v[i].load(Ordering::Relaxed);
        s.push_str(&format!(
            "# HELP {CALLS} Tool calls by tool, transport and outcome (ok, or the stable error code).\n\
             # TYPE {CALLS} counter\n"
        ));
        for (ti, tool) in self.tools.iter().enumerate() {
            for (pi, transport) in TRANSPORTS.iter().enumerate() {
                for oi in 0..OUTCOMES {
                    let n = get(&self.calls, (ti * TRANSPORTS.len() + pi) * OUTCOMES + oi);
                    if n > 0 {
                        let _ = writeln!(
                            s,
                            "{CALLS}{{tool=\"{tool}\",transport=\"{transport}\",outcome=\"{}\"}} {n}",
                            outcome_name(oi)
                        );
                    }
                }
            }
        }
        s.push_str(&format!(
            "# HELP {DURATION} Tool call duration on the thread that runs it, every outcome except overloaded.\n\
             # TYPE {DURATION} histogram\n"
        ));
        for (ti, tool) in self.tools.iter().enumerate() {
            let counts: Vec<u64> = (0..SLOTS)
                .map(|k| get(&self.buckets, ti * SLOTS + k))
                .collect();
            let total: u64 = counts.iter().sum();
            if total == 0 {
                continue;
            }
            let mut cum = 0;
            for (k, n) in counts.iter().enumerate() {
                cum += n;
                let le = BUCKETS_S
                    .get(k)
                    .map_or("+Inf".to_string(), |b| b.to_string());
                let _ = writeln!(s, "{DURATION}_bucket{{tool=\"{tool}\",le=\"{le}\"}} {cum}");
            }
            let sum = get(&self.sum_us, ti) as f64 / 1e6;
            let _ = writeln!(s, "{DURATION}_sum{{tool=\"{tool}\"}} {sum}");
            let _ = writeln!(s, "{DURATION}_count{{tool=\"{tool}\"}} {total}");
        }
        s.push_str(&format!(
            "# HELP {INCOMPLETE} Answers with complete:false by tool and reason (truncation kind; skipped: a skipped[] shortfall).\n\
             # TYPE {INCOMPLETE} counter\n"
        ));
        for (ti, tool) in self.tools.iter().enumerate() {
            for (ri, reason) in REASONS.iter().enumerate() {
                let n = get(&self.incomplete, ti * REASONS.len() + ri);
                if n > 0 {
                    let _ = writeln!(s, "{INCOMPLETE}{{tool=\"{tool}\",reason=\"{reason}\"}} {n}");
                }
            }
        }
        s.push_str(&format!(
            "# HELP {REFUSED} Calls refused because the caller already had its cap of running calls of the class, large searches refused for want of room, and pages of list_commits that waited too long for another page of the same listing (outcome overloaded).\n\
             # TYPE {REFUSED} counter\n"
        ));
        for (ti, tool) in self.tools.iter().enumerate() {
            for (pi, transport) in TRANSPORTS.iter().enumerate() {
                for class in Class::ALL {
                    let i = (ti * TRANSPORTS.len() + pi) * Class::ALL.len() + class.index();
                    let n = get(&self.refused, i);
                    if n > 0 {
                        let _ = writeln!(
                            s,
                            "{REFUSED}{{tool=\"{tool}\",transport=\"{transport}\",class=\"{}\"}} {n}",
                            class.as_str()
                        );
                    }
                }
            }
        }
        s.push_str(&format!(
            "# HELP {REPLIES_REFUSED} Replies made but not sent for want of room (429); a tool call keeps the outcome it had.\n\
             # TYPE {REPLIES_REFUSED} counter\n"
        ));
        let n = self.replies_refused();
        if n > 0 {
            let _ = writeln!(s, "{REPLIES_REFUSED} {n}");
        }
        s
    }
}

/// One call being measured. [`Call::finish`] records its outcome; dropped
/// unfinished (a panic in the tool), it records `internal`.
#[derive(Debug)]
pub struct Call<'a> {
    m: &'a ToolMetrics,
    tool: usize,
    transport: usize,
    started: Instant,
    done: bool,
}

impl Call<'_> {
    /// Count this call, of `class`, in [`REFUSED`] (its outcome,
    /// `overloaded`, is recorded by [`Call::finish`]).
    pub fn refused(&self, class: Class) {
        let i = (self.tool * TRANSPORTS.len() + self.transport) * Class::ALL.len() + class.index();
        self.m.refused[i].fetch_add(1, Ordering::Relaxed);
    }

    /// Record the call's outcome and duration.
    pub fn finish(mut self, o: Outcome) {
        self.done = true;
        self.m
            .record(self.tool, self.transport, o, self.started.elapsed());
    }

    /// Record nothing: the request was not a call after all.
    pub fn discard(mut self) {
        self.done = true;
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.m.record(
                self.tool,
                self.transport,
                Outcome::Error(ErrorCode::Internal),
                self.started.elapsed(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
        text.lines().find(|l| l.starts_with(prefix))
    }

    #[test]
    fn labels_come_from_the_fixed_tables() {
        let m = ToolMetrics::new(["search_code", "read_file"]);
        assert!(m.start("http", "no_such_tool").is_none());
        assert!(m.start("carrier_pigeon", "search_code").is_none());
        let empty = m.render();
        m.start("http", "search_code")
            .unwrap()
            .finish(Outcome::Error(ErrorCode::UnknownTool));
        assert_eq!(m.render(), empty, "unknown_tool is never counted");
        m.start("mcp", "search_code")
            .unwrap()
            .finish(Outcome::Ok { incomplete: None });
        m.start("mcp", "search_code")
            .unwrap()
            .finish(Outcome::Error(ErrorCode::UnknownRepo));
        m.start("api_search", API_SEARCH_TOOL)
            .unwrap()
            .finish(Outcome::Ok {
                incomplete: Some("k_limit"),
            });
        let t = m.render();
        assert!(t.contains(
            "lf_tool_calls_total{tool=\"search_code\",transport=\"mcp\",outcome=\"ok\"} 1\n"
        ));
        assert!(t.contains(
            "lf_tool_calls_total{tool=\"search_code\",transport=\"mcp\",outcome=\"unknown_repo\"} 1\n"
        ));
        assert!(t.contains(
            "lf_tool_calls_total{tool=\"search\",transport=\"api_search\",outcome=\"ok\"} 1\n"
        ));
        assert!(t.contains("lf_tool_incomplete_total{tool=\"search\",reason=\"k_limit\"} 1\n"));
        assert_eq!(
            line(
                &t,
                "lf_tool_call_duration_seconds_count{tool=\"search_code\"}"
            ),
            Some("lf_tool_call_duration_seconds_count{tool=\"search_code\"} 2")
        );
        assert_eq!(
            line(
                &t,
                "lf_tool_call_duration_seconds_bucket{tool=\"search_code\",le=\"+Inf\"}"
            ),
            Some("lf_tool_call_duration_seconds_bucket{tool=\"search_code\",le=\"+Inf\"} 2")
        );
        assert!(!t.contains("read_file"), "no series before a call");
        for f in [CALLS, DURATION, INCOMPLETE, REFUSED] {
            assert!(t.contains(&format!("# TYPE {f} ")));
        }
    }

    #[test]
    fn a_dropped_call_counts_once_as_internal() {
        let m = ToolMetrics::new(["glob"]);
        drop(m.start("ui", "glob").unwrap());
        let t = m.render();
        assert!(t.contains(
            "lf_tool_calls_total{tool=\"glob\",transport=\"ui\",outcome=\"internal\"} 1\n"
        ));
        assert!(t.contains("lf_tool_call_duration_seconds_count{tool=\"glob\"} 1\n"));
    }

    #[test]
    fn every_outcome_and_reason_renders_its_fixed_name() {
        let m = ToolMetrics::new(["glob"]);
        for c in ErrorCode::ALL {
            m.start("http", "glob").unwrap().finish(Outcome::Error(c));
        }
        for r in REASONS {
            m.start("http", "glob").unwrap().finish(Outcome::Ok {
                incomplete: Some(r),
            });
        }
        let t = m.render();
        for c in ErrorCode::ALL
            .into_iter()
            .filter(|c| *c != ErrorCode::UnknownTool)
        {
            assert!(
                t.contains(&format!("outcome=\"{}\"}} 1\n", c.as_str())),
                "{c:?}"
            );
        }
        for r in REASONS {
            assert!(t.contains(&format!("reason=\"{r}\"}} 1\n")), "{r}");
        }
        // Neither unknown_tool nor overloaded is timed.
        let n = ErrorCode::ALL.len() - 2 + REASONS.len();
        assert!(t.contains(&format!(
            "lf_tool_call_duration_seconds_count{{tool=\"glob\"}} {n}\n"
        )));
    }

    #[test]
    fn refusals_count_by_class() {
        let m = ToolMetrics::new(["search_code"]);
        for (transport, class) in [
            ("mcp", Class::Interactive),
            ("mcp", Class::Interactive),
            ("api_search", Class::Batch),
        ] {
            let tool = if transport == "api_search" {
                API_SEARCH_TOOL
            } else {
                "search_code"
            };
            let call = m.start(transport, tool).unwrap();
            call.refused(class);
            call.finish(Outcome::Error(ErrorCode::Overloaded));
        }
        let t = m.render();
        assert!(t.contains(
            "lf_tool_in_flight_refused_total{tool=\"search_code\",transport=\"mcp\",class=\"interactive\"} 2\n"
        ));
        assert!(t.contains(
            "lf_tool_in_flight_refused_total{tool=\"search\",transport=\"api_search\",class=\"batch\"} 1\n"
        ));
        assert!(t.contains(
            "lf_tool_calls_total{tool=\"search_code\",transport=\"mcp\",outcome=\"overloaded\"} 2\n"
        ));
        // Refusals are counted, never timed.
        assert!(!t.contains("lf_tool_call_duration_seconds_count{"), "{t}");
        assert!(!t.contains("lf_tool_call_duration_seconds_bucket{"), "{t}");
    }

    #[test]
    fn buckets_are_cumulative_and_bounded() {
        let m = ToolMetrics::new(["glob"]);
        m.record(
            0,
            0,
            Outcome::Ok { incomplete: None },
            Duration::from_millis(3),
        );
        m.record(
            0,
            0,
            Outcome::Ok { incomplete: None },
            Duration::from_secs(60),
        );
        let t = m.render();
        assert!(t.contains("{tool=\"glob\",le=\"0.0025\"} 0\n"));
        assert!(t.contains("{tool=\"glob\",le=\"0.005\"} 1\n"));
        assert!(t.contains("{tool=\"glob\",le=\"30\"} 1\n"));
        assert!(t.contains("{tool=\"glob\",le=\"+Inf\"} 2\n"));
        assert!(t.contains("lf_tool_call_duration_seconds_sum{tool=\"glob\"} 60.003\n"));
    }

    #[test]
    fn truncation_kinds_map_to_fixed_reasons() {
        assert_eq!(reason_of(None), "skipped");
        assert_eq!(reason_of(Some("budget")), "budget");
        assert_eq!(reason_of(Some("something_new")), "other");
        let api = |trunc: Option<&str>| {
            Outcome::of_api(&LogOutcome {
                complete: Some(false),
                truncation: trunc.map(str::to_string),
                rows: Some(0),
                error: None,
            })
        };
        assert_eq!(
            api(Some("cap")),
            Outcome::Ok {
                incomplete: Some("cap")
            }
        );
        assert_eq!(
            api(Some("perm_stale")),
            Outcome::Ok {
                incomplete: Some("skipped")
            }
        );
        assert_eq!(
            api(None),
            Outcome::Ok {
                incomplete: Some("skipped")
            }
        );
        assert_eq!(
            Outcome::of_api(&LogOutcome::error(ErrorCode::InvalidQuery)),
            Outcome::Error(ErrorCode::InvalidQuery)
        );
    }
}

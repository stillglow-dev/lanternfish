//! R67 (`status/rollback.md` §4 item 4): when a view fails, every tool
//! answers the uniform `internal` it always did, and the cause goes to the
//! operator log: one line per site and kind per interval, carrying only
//! fixed fields. Never the query, a repo name or the principal.
//!
//! Its own test program: the operator-log sink and its bound are
//! process-wide.

use std::sync::{Arc, Mutex};

use lanternfish_core::{Engine, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::ManualClock;
use lanternfish_server::core::Core;
use lanternfish_server::error::ToolError;
use lanternfish_server::oplog::{self, Cause, Line};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::{Visibility, VisibleView};
use serde_json::json;

static LINES: Mutex<Vec<Line>> = Mutex::new(Vec::new());

/// A store that cannot be read: the error text names a repo, as a real
/// one can (`corrupt row: repo key …`).
#[derive(Debug)]
struct Broken {
    classify: bool,
}

impl Visibility for Broken {
    fn view(&self, _p: &Principal, _snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        anyhow::bail!("corrupt row: repo key \"fixtures/alpha-hidden\"")
    }
    fn failure_cause(&self, e: &anyhow::Error) -> Cause {
        if self.classify {
            let _ = e;
            Cause::kind("store_corrupt_row")
        } else {
            Cause::kind("other")
        }
    }
}

#[test]
fn a_failed_view_logs_one_bounded_cause_and_the_answer_is_unchanged() {
    oplog::set_sink(Box::new(|l| LINES.lock().unwrap().push(l.clone())));
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
    let want = serde_json::to_string(&ToolError::internal().to_json()).unwrap();

    for classify in [true, false] {
        let core = Core::new(
            Arc::new(StaticSource::new(snap.clone())),
            Arc::new(Broken { classify }),
            Arc::new(ManualClock::fixed()),
        );
        for (who, tool, args) in [
            (
                "alice",
                "search_code",
                json!({"query": "lft_query_text_secret"}),
            ),
            ("bob", "list_repos", json!({})),
            (
                "alice",
                "read_file",
                json!({"repo": "fixtures/alpha", "path": "README.md"}),
            ),
            ("carol", "search_code", json!({"query": "another_query"})),
        ] {
            let got = tools::call(
                &core,
                &Principal::user(who),
                tool,
                &args,
                CancelToken::new(),
            )
            .map(drop)
            .unwrap_err();
            assert_eq!(
                serde_json::to_string(&got.to_json()).unwrap(),
                want,
                "{tool}: the answer is the uniform internal error"
            );
        }
    }
    oplog::flush();
    let lines = LINES.lock().unwrap().clone();
    assert_eq!(
        lines,
        [
            Line {
                site: "core.view",
                kind: "store_corrupt_row",
                text: None,
                suppressed: 0,
            },
            Line {
                site: "core.view",
                kind: "other",
                text: None,
                suppressed: 0,
            },
        ],
        "one line per (site, kind) within the interval, fixed fields only"
    );
    let all = format!("{lines:?}");
    for secret in ["lft_query_text_secret", "alpha-hidden", "alice", "README"] {
        assert!(!all.contains(secret), "{secret} in {all}");
    }
}

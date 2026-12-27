//! Per-principal in-flight caps (D46 item 1, design §8.1,
//! [`lanternfish_server::admission::InFlight`]) over the served router on
//! `127.0.0.1:0`, with real calls held open by a tree source that blocks
//! until the test opens its gate (`list_tree` lists a tree: interactive;
//! `list_refs` with `contains_commit` walks ancestry: batch).
//!
//! - **The cap holds under real concurrency:** with a principal's cap of
//!   calls running, one more is refused on every transport (`/v1`, `/mcp`,
//!   the web UI, `/api/search`) with `overloaded`: retryable (`429` and
//!   `Retry-After` over HTTP, `retry_after_ms` in the error), well-formed,
//!   and before any work (the tree source sees no new call).
//! - **Only the caller's own calls count:** another principal, and the same
//!   principal's other class, are served meanwhile.
//! - **The web UI counts apart:** its calls have their own counters with
//!   the same caps, shared by every UI session of the principal and apart
//!   from the principal's `/v1`, MCP and `/api/search` calls.
//! - **Uniform:** at the cap, the refusal is byte-identical whatever the
//!   arguments name (a visible repo, a hidden one, a nonexistent one, an
//!   invalid argument).
//! - **The slot comes back on every exit path:** an answer, a tool error,
//!   an invalid argument, a deadline, a cancellation, a panic in the tool;
//!   a client that hangs up keeps its slot until the work has stopped (the
//!   held work sees the cancellation first, so the server did notice).
//! - **Logged and measured:** a refusal logs the class its cap used and is
//!   counted but not timed.
//! - **Off by default** in the library and the standalone server: the
//!   other suites (canonical answers, goldens) run with no cap.

#[path = "support/web.rs"]
mod web;

use std::io::Write;
use std::net::TcpStream;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use lanternfish_server::admission::{CancelToken, Class, InFlightCaps, Stop, Surface};
use lanternfish_server::alt::{AltBackend, BackendPlan, Found, SearchBackend};
use lanternfish_server::clock::ManualClock;
use lanternfish_server::core::{Core, CoreConfig, Ctx, RunOpts, Scope};
use lanternfish_server::http::{HttpConfig, call_logged, router};
use lanternfish_server::principal::{Principal, PrincipalId};
use lanternfish_server::program::Program;
use lanternfish_server::query_log::QueryLog;
use lanternfish_server::snapshot::{RepoInfo, StaticSource};
use lanternfish_server::trees::{MirrorTrees, TreeListing, TreeSource};
use lanternfish_server::web::UiConfig;
use serde_json::{Value, json};
use web::*;

/// The repo whose tree listings wait at the gate.
const GATED_REPO: &str = "fixtures/edge";

/// A [`MirrorTrees`] whose listings of [`GATED_REPO`] and whose ancestry
/// checks wait while the gate is closed, counting the calls waiting; with
/// `panic_next` set the next listing panics. Searches scoped to
/// `fixtures/alpha` never wait.
#[derive(Debug, Default)]
struct Gate {
    inner: MirrorTrees,
    state: Mutex<(bool, usize)>,
    cv: Condvar,
    panic_next: AtomicBool,
}

impl Gate {
    fn pass(&self) {
        let mut s = self.state.lock().unwrap();
        if s.0 {
            s.1 += 1;
            self.cv.notify_all();
            s = self.cv.wait_while(s, |s| s.0).unwrap();
            s.1 -= 1;
            self.cv.notify_all();
        }
    }

    fn close(&self) {
        self.state.lock().unwrap().0 = true;
    }

    fn open(&self) {
        self.state.lock().unwrap().0 = false;
        self.cv.notify_all();
    }

    fn waiting(&self) -> usize {
        self.state.lock().unwrap().1
    }

    /// Wait until exactly `n` calls wait at the gate.
    fn await_waiting(&self, n: usize) {
        let s = self.state.lock().unwrap();
        let (s, t) = self
            .cv
            .wait_timeout_while(s, Duration::from_secs(60), |s| s.1 != n)
            .unwrap();
        assert!(!t.timed_out(), "{} calls at the gate, want {n}", s.1);
    }
}

impl TreeSource for Gate {
    fn list(
        &self,
        repo: &RepoInfo,
        tree: &str,
        rules: &lanternfish_core::SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> Result<Arc<TreeListing>> {
        if self.panic_next.swap(false, Ordering::SeqCst) {
            panic!("tree listing panicked (test)");
        }
        if repo.id == GATED_REPO {
            self.pass();
        }
        self.inner.list(repo, tree, rules, indexed)
    }

    fn read_blob(&self, repo: &RepoInfo, oid: &str) -> Result<Option<Vec<u8>>> {
        self.inner.read_blob(repo, oid)
    }

    fn contains(
        &self,
        repo: &RepoInfo,
        commit: &str,
        tips: &[&str],
        cancel: &lanternfish_server::admission::CancelToken,
    ) -> Result<Vec<Option<bool>>> {
        self.pass();
        self.inner.contains(repo, commit, tips, cancel)
    }
}

fn caps(interactive: u32, batch: u32) -> Option<InFlightCaps> {
    Some(InFlightCaps {
        interactive: NonZeroU32::new(interactive).unwrap(),
        batch: NonZeroU32::new(batch).unwrap(),
    })
}

/// The fixtures core (alice sees everything, bob not `fixtures/alpha-fork`)
/// over `gate`, with `in_flight` caps.
fn gated_core(gate: Arc<Gate>, in_flight: Option<InFlightCaps>) -> Arc<Core> {
    Arc::new(Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        visibility(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            trees: Some(gate),
            in_flight,
            ..CoreConfig::default()
        },
    ))
}

/// Serve `core` with the UI on.
fn start(core: Arc<Core>) -> Srv {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let ui = UiConfig::new(&format!("http://{addr}")).unwrap();
    let host = ui.public_url.authority().to_string();
    let origin = ui.public_url.origin().to_string();
    let cfg = HttpConfig {
        ui: Some(ui),
        ..HttpConfig::default()
    };
    let app = router(core, tokens(), &cfg);
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    Srv { addr, host, origin }
}

fn headers<'a>(s: &'a Srv, auth: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("Host", &s.host),
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
        ("MCP-Protocol-Version", "2025-06-18"),
        ("Authorization", auth),
    ]
}

fn post(s: &Srv, path: &str, token: &str, body: &[u8]) -> Resp {
    let auth = format!("Bearer {token}");
    raw(&s.addr, "POST", path, &headers(s, &auth), body)
}

fn tool(s: &Srv, token: &str, name: &str, args: &Value) -> Resp {
    post(
        s,
        &format!("/v1/tools/{name}"),
        token,
        args.to_string().as_bytes(),
    )
}

fn mcp(s: &Srv, token: &str, name: &str, args: &Value) -> Value {
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": args}});
    let r = post(s, "/mcp", token, req.to_string().as_bytes());
    assert_eq!(r.status, 200, "{}", r.text());
    serde_json::from_slice(&r.body).unwrap()
}

fn api_search(s: &Srv, token: &str) -> Resp {
    post(
        s,
        "/api/search",
        token,
        br#"{"Q": "repo:^fixtures/alpha$ healthHandler", "Opts": {"MaxDocDisplayCount": 5}}"#,
    )
}

fn json_of(r: &Resp) -> Value {
    serde_json::from_slice(&r.body).unwrap_or_else(|_| panic!("{}", r.text()))
}

fn read_args() -> Value {
    json!({"repo": "fixtures/alpha", "path": "src/main.go"})
}

/// A call that waits at a closed gate (interactive).
fn held_args() -> Value {
    json!({"repo": GATED_REPO})
}

/// A web UI search that never waits at the gate. Rescoped (R107): an
/// unscoped search lists every ref's tree for files at non-UTF-8 paths,
/// [`GATED_REPO`]'s too.
const UI_SEARCH: &str = "/search?q=repo%3A%5Efixtures%2Falpha%24+healthHandler";

/// A search that never waits at the gate.
fn search_args() -> Value {
    json!({"query": "healthHandler", "scope": {"repos": ["fixtures/alpha"]}})
}

/// A commit id of the fixtures (any full id will do: ancestry is checked
/// against every tip whether or not it exists).
fn a_commit() -> String {
    fixture().manifest.repos[0].refs[0].commit.clone()
}

fn alice() -> PrincipalId {
    PrincipalId::new("alice")
}

/// The `/v1` refusal: 429, `Retry-After`, the one error object.
fn assert_v1_refusal(r: &Resp, class: &str, cap: u32) -> Value {
    assert_eq!(r.status, 429, "{}", r.text());
    assert_eq!(r.header("retry-after"), Some("1"));
    assert_eq!(r.header("content-type"), Some("application/json"));
    let e = json_of(r);
    assert_eq!(e["error"]["code"], "overloaded", "{e}");
    assert_eq!(e["error"]["retry_after_ms"], 1000, "{e}");
    let detail = e["error"]["detail"].as_str().unwrap();
    assert!(
        detail.contains(&format!("{cap} {class} calls running")),
        "{detail}"
    );
    assert!(e["error"]["hint"].as_str().is_some(), "{e}");
    assert_eq!(
        e["error"].as_object().unwrap().len(),
        4,
        "code, detail, hint, retry_after_ms only: {e}"
    );
    e
}

/// Fire `n` calls of `name` as `token` on threads; they block at the gate.
fn hold(
    s: &Srv,
    token: &str,
    name: &str,
    args: Value,
    n: usize,
) -> Vec<std::thread::JoinHandle<Resp>> {
    (0..n)
        .map(|_| {
            let (addr, host) = (s.addr.clone(), s.host.clone());
            let (token, name, args) = (token.to_string(), name.to_string(), args.clone());
            std::thread::spawn(move || {
                let srv = Srv {
                    addr,
                    host,
                    origin: String::new(),
                };
                tool(&srv, &token, &name, &args)
            })
        })
        .collect()
}

/// Load the web UI's tree page of [`GATED_REPO`] `n` times with `cookie`
/// on threads; each blocks at the gate in its `list_tree` call.
fn hold_ui(s: &Srv, cookie: &str, n: usize) -> Vec<std::thread::JoinHandle<Resp>> {
    (0..n)
        .map(|_| {
            let (addr, host, cookie) = (s.addr.clone(), s.host.clone(), cookie.to_string());
            std::thread::spawn(move || {
                let srv = Srv {
                    addr,
                    host,
                    origin: String::new(),
                };
                srv.get(&format!("/tree?repo={GATED_REPO}"), Some(&cookie), &[])
            })
        })
        .collect()
}

fn ui_refused(r: &Resp) -> bool {
    let page = r.text();
    page.contains("Too many requests at once") && page.contains("<code>overloaded</code>")
}

#[test]
fn the_cap_holds_on_every_transport_and_only_for_the_caller() {
    let gate = Arc::new(Gate::default());
    let core = gated_core(gate.clone(), caps(2, 1));
    let s = start(core.clone());
    let cookie = s.sign_in(ALICE);
    gate.close();

    // alice: 2 interactive calls running (her cap), held at the gate.
    let interactive = hold(&s, ALICE, "list_tree", held_args(), 2);
    gate.await_waiting(2);
    assert_eq!(
        core.in_flight()
            .running(&alice(), Surface::Agent, Class::Interactive),
        2
    );

    // /v1: refused before any work (nothing more reaches the gate).
    let r = tool(&s, ALICE, "read_file", &read_args());
    let refusal = assert_v1_refusal(&r, "interactive", 2);
    let r = tool(&s, ALICE, "search_code", &search_args());
    assert_eq!(json_of(&r), refusal, "the same refusal for every tool");
    assert_eq!(gate.waiting(), 2);

    // /mcp: the same error, as a tool error the model can read.
    let m = mcp(&s, ALICE, "read_file", &read_args());
    assert_eq!(m["result"]["isError"], true, "{m}");
    assert_eq!(m["result"]["structuredContent"], refusal, "{m}");
    let text = m["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), refusal);

    // The web UI counts apart from alice's agents: served.
    let r = s.get(UI_SEARCH, Some(&cookie), &[]);
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(!r.text().contains("Too many requests at once"));

    // alice's batch class is separate: /api/search runs.
    let r = api_search(&s, ALICE);
    assert_eq!(r.status, 200, "{}", r.text());

    // bob is not affected by alice's running calls.
    let r = tool(&s, BOB, "search_code", &search_args());
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(api_search(&s, BOB).status, 200);

    // alice's batch cap (1): a held ancestry check, then /api/search and
    // a batch tool call are refused.
    let batch = hold(
        &s,
        ALICE,
        "list_refs",
        json!({"repo": "fixtures/alpha", "contains_commit": a_commit()}),
        1,
    );
    gate.await_waiting(3);
    let r = api_search(&s, ALICE);
    assert_eq!(r.status, 429, "{}", r.text());
    assert_eq!(r.header("retry-after"), Some("1"));
    let e = json_of(&r);
    let msg = e["Error"].as_str().unwrap();
    assert!(
        msg.starts_with("overloaded: too many requests: you already have 1 batch calls running"),
        "{msg}"
    );
    assert_eq!(e.as_object().unwrap().len(), 1, "{e}");
    let r = tool(
        &s,
        ALICE,
        "search_code",
        &json!({"query": "healthHandler", "mode": "repo_counts"}),
    );
    assert_v1_refusal(&r, "batch", 1);
    assert_eq!(gate.waiting(), 3, "refusals do no work");

    // Opening the gate lets the held calls answer; every slot comes back.
    gate.open();
    for h in interactive.into_iter().chain(batch) {
        let r = h.join().unwrap();
        assert_eq!(r.status, 200, "{}", r.text());
    }
    assert_eq!(core.in_flight().principals(), 0);
    assert_eq!(tool(&s, ALICE, "read_file", &read_args()).status, 200);
    assert_eq!(api_search(&s, ALICE).status, 200);

    // Metrics: the refusals by transport and class, and as outcomes.
    let t = core.tool_metrics().render();
    for (tool, transport, class, n) in [
        ("read_file", "http", "interactive", 1),
        ("search_code", "http", "interactive", 1),
        ("read_file", "mcp", "interactive", 1),
        ("search", "api_search", "batch", 1),
        ("search_code", "http", "batch", 1),
    ] {
        let line = format!(
            "lf_tool_in_flight_refused_total{{tool=\"{tool}\",transport=\"{transport}\",class=\"{class}\"}} {n}\n"
        );
        assert!(t.contains(&line), "{line}{t}");
    }
    assert!(
        t.contains(
            "lf_tool_calls_total{tool=\"read_file\",transport=\"mcp\",outcome=\"overloaded\"} 1\n"
        ),
        "{t}"
    );
    assert!(!t.contains("alice") && !t.contains("bob"), "{t}");
    assert!(!t.contains("transport=\"ui\",class="), "{t}");
}

/// At the cap the refusal does not depend on what the arguments name.
#[test]
fn the_refusal_is_uniform_over_the_arguments() {
    let gate = Arc::new(Gate::default());
    let core = gated_core(gate, caps(1, 1));
    let s = start(core.clone());
    let bob = PrincipalId::new("bob");
    let _held = core
        .in_flight()
        .admit(&bob, Surface::Agent, Class::Interactive)
        .unwrap();
    let bodies: Vec<Vec<u8>> = [
        json!({"repo": "fixtures/alpha", "path": "src/main.go"}),
        json!({"repo": "fixtures/alpha-fork", "path": "src/main.go"}),
        json!({"repo": "fixtures/nope", "path": "src/main.go"}),
        json!({"repo": "fixtures/alpha", "path": "../x"}),
        json!({"repo": "fixtures/alpha", "no_such_argument": 1}),
    ]
    .iter()
    .map(|a| {
        let r = tool(&s, BOB, "read_file", a);
        assert_eq!(r.status, 429, "{a}: {}", r.text());
        r.body
    })
    .collect();
    assert!(bodies.windows(2).all(|w| w[0] == w[1]));
    // An unserved name answers as at any load (the gate comes first).
    let r = tool(&s, BOB, "no_such_tool", &json!({}));
    assert_eq!(r.status, 404, "{}", r.text());
    assert_eq!(json_of(&r)["error"]["code"], "unknown_tool");
}

/// Through [`call_logged`] (the body of every transport): each exit path
/// gives the slot back, so the next call is admitted.
#[test]
fn every_exit_path_releases_the_slot() {
    let gate = Arc::new(Gate::default());
    let core = gated_core(gate.clone(), caps(1, 1));
    let p = Principal::user("alice");
    let call = |tool: &str, args: Value, cancel: CancelToken| {
        call_logged(&core, None, "http", &p, tool, &args, cancel)
    };
    let free = |what: &str| {
        assert_eq!(core.in_flight().principals(), 0, "{what}");
    };
    let code =
        |r: Result<_, lanternfish_server::error::ToolError>| r.err().map(|e| e.code.as_str());

    assert_eq!(
        code(call("read_file", read_args(), CancelToken::new())),
        None
    );
    free("an answer");
    assert_eq!(
        code(call(
            "read_file",
            json!({"repo": "fixtures/nope", "path": "x"}),
            CancelToken::new()
        )),
        Some("unknown_repo")
    );
    free("a tool error");
    assert_eq!(
        code(call("read_file", json!({"bogus": 1}), CancelToken::new())),
        Some("invalid_argument")
    );
    free("an invalid argument");
    let r = call(
        "search_code",
        json!({"query": "e", "k": null}),
        CancelToken::with_budget(Duration::ZERO),
    )
    .unwrap();
    assert_eq!(r.structured["complete"], false, "{}", r.structured);
    assert_eq!(r.structured["truncation_reason"]["kind"], "budget");
    free("a deadline");
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let _ = call("search_code", json!({"query": "e", "k": null}), cancelled);
    free("a cancellation");
    gate.panic_next.store(true, Ordering::SeqCst);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        call("read_file", read_args(), CancelToken::new())
    }));
    assert!(r.is_err(), "the tool panicked");
    free("a panic");
    assert_eq!(
        code(call("read_file", read_args(), CancelToken::new())),
        None
    );
    free("the next call");
}

/// A search backend whose searches wait until the test opens it, while
/// watching the request's cancel token: `saw_cancel` is set once the token
/// is cancelled (the server noticed the client hang up), and the work still
/// waits, so the slot must still be held.
#[derive(Debug, Default)]
struct HeldSearch {
    /// (searches entered, cancellation seen, open)
    state: Mutex<(usize, bool, bool)>,
    cv: Condvar,
}

impl HeldSearch {
    fn wait_for(&self, what: &str, f: impl Fn(&(usize, bool, bool)) -> bool) {
        let s = self.state.lock().unwrap();
        let (s, t) = self
            .cv
            .wait_timeout_while(s, Duration::from_secs(60), |s| !f(s))
            .unwrap();
        assert!(!t.timed_out(), "{what}: {s:?}");
    }

    fn open(&self) {
        self.state.lock().unwrap().2 = true;
        self.cv.notify_all();
    }
}

impl SearchBackend for HeldSearch {
    fn name(&self) -> &'static str {
        "held-test"
    }

    fn served_refs(&self) -> Vec<(String, String, String)> {
        Vec::new()
    }

    fn identity_config(&self) -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }

    fn find(
        &self,
        _ctx: &Ctx,
        _prog: &Program,
        _scope: &Scope,
        opts: &RunOpts,
        _deadline: Duration,
    ) -> Result<Found, lanternfish_server::error::ToolError> {
        let mut s = self.state.lock().unwrap();
        s.0 += 1;
        self.cv.notify_all();
        while !s.2 {
            if !s.1 && opts.cancel.check() == Some(Stop::Cancelled) {
                s.1 = true;
                self.cv.notify_all();
            }
            s = self.cv.wait_timeout(s, Duration::from_millis(5)).unwrap().0;
        }
        Ok(Found::default())
    }

    fn explain(
        &self,
        _ctx: &Ctx,
        _prog: &Program,
        _scope: &Scope,
        _deadline: Duration,
    ) -> Result<BackendPlan, lanternfish_server::error::ToolError> {
        Ok(BackendPlan::default())
    }
}

/// Over the transport: a panic in the tool answers 500 and frees the slot;
/// a client that hangs up keeps its slot until its work has stopped (a
/// hang-up must not let a principal start more than its cap). The held
/// search sees the cancellation before the slot is checked, so the server
/// has dropped the request's future by then: a slot tied to that future
/// would already be free.
#[test]
fn a_panic_and_a_hang_up_over_the_transport() {
    let gate = Arc::new(Gate::default());
    let held = Arc::new(HeldSearch::default());
    let core = Arc::new(Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        visibility(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            trees: Some(gate.clone()),
            backend: Some(AltBackend::new(held.clone())),
            in_flight: caps(1, 1),
            ..CoreConfig::default()
        },
    ));
    let s = start(core.clone());

    gate.panic_next.store(true, Ordering::SeqCst);
    let r = tool(&s, ALICE, "read_file", &read_args());
    assert_eq!(r.status, 500, "{}", r.text());
    assert_eq!(core.in_flight().principals(), 0);

    let body = search_args().to_string();
    let mut c = TcpStream::connect(&s.addr).unwrap();
    write!(
        c,
        "POST /v1/tools/search_code HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {ALICE}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        s.host,
        body.len()
    )
    .unwrap();
    held.wait_for("the search started", |s| s.0 == 1);
    assert!(
        !held.state.lock().unwrap().1,
        "not cancelled before the hang-up"
    );
    drop(c);
    held.wait_for("the server cancelled the work", |s| s.1);
    assert_eq!(
        core.in_flight()
            .running(&alice(), Surface::Agent, Class::Interactive),
        1,
        "the cancelled work still runs, so its slot is held"
    );
    assert_v1_refusal(
        &tool(&s, ALICE, "read_file", &read_args()),
        "interactive",
        1,
    );
    held.open();
    let t0 = Instant::now();
    while core.in_flight().principals() != 0 {
        assert!(t0.elapsed() < Duration::from_secs(60), "slot not released");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(tool(&s, ALICE, "read_file", &read_args()).status, 200);
}

/// The web UI's calls count under their own key: at the UI's cap the same
/// principal's agents are served, at the agents' cap the UI is served, and
/// two UI sessions of one principal share the UI's cap.
#[test]
fn the_web_ui_counts_apart_from_the_agents() {
    let gate = Arc::new(Gate::default());
    let core = gated_core(gate.clone(), caps(2, 1));
    let s = start(core.clone());
    let one = s.sign_in(ALICE);
    let two = s.sign_in(ALICE);
    assert_ne!(one, two, "two sessions");
    gate.close();

    // Session one fills alice's UI cap (2 interactive).
    let ui = hold_ui(&s, &one, 2);
    gate.await_waiting(2);
    assert_eq!(
        core.in_flight()
            .running(&alice(), Surface::Ui, Class::Interactive),
        2
    );
    assert_eq!(
        core.in_flight()
            .running(&alice(), Surface::Agent, Class::Interactive),
        0
    );
    // Session two shares it: refused, and no more work starts.
    let r = s.get("/search?q=healthHandler", Some(&two), &[]);
    assert!(ui_refused(&r), "{}", r.text());
    let r = s.get("/search?q=healthHandler", Some(&one), &[]);
    assert!(ui_refused(&r), "{}", r.text());
    // alice's agents are not affected, on any transport.
    assert_eq!(tool(&s, ALICE, "read_file", &read_args()).status, 200);
    let m = mcp(&s, ALICE, "read_file", &read_args());
    assert_ne!(m["result"]["isError"], true, "{m}");
    assert_eq!(api_search(&s, ALICE).status, 200);
    // Nor are their own 2 interactive slots: both can be held at once.
    let agents = hold(&s, ALICE, "list_tree", held_args(), 2);
    gate.await_waiting(4);
    assert_eq!(
        core.in_flight()
            .running(&alice(), Surface::Agent, Class::Interactive),
        2
    );
    assert_v1_refusal(
        &tool(&s, ALICE, "read_file", &read_args()),
        "interactive",
        2,
    );
    assert_eq!(gate.waiting(), 4, "refusals do no work");

    // The reverse: the UI's slots come back while the agents stay at cap,
    // and the UI is served from both sessions.
    gate.open();
    for h in ui.into_iter().chain(agents) {
        assert_eq!(h.join().unwrap().status, 200);
    }
    assert_eq!(core.in_flight().principals(), 0);
    gate.close();
    let agents = hold(&s, ALICE, "list_tree", held_args(), 2);
    gate.await_waiting(2);
    assert_v1_refusal(
        &tool(&s, ALICE, "read_file", &read_args()),
        "interactive",
        2,
    );
    for cookie in [&one, &two] {
        let r = s.get(UI_SEARCH, Some(cookie), &[]);
        assert_eq!(r.status, 200, "{}", r.text());
        assert!(!ui_refused(&r), "{}", r.text());
    }
    assert_eq!(
        core.in_flight()
            .running(&alice(), Surface::Ui, Class::Interactive),
        0
    );
    gate.open();
    for h in agents {
        assert_eq!(h.join().unwrap().status, 200);
    }
    assert_eq!(core.in_flight().principals(), 0);

    // Metrics: the UI's refusals under transport ui, no principal and no
    // other key anywhere.
    let t = core.tool_metrics().render();
    let line = "lf_tool_in_flight_refused_total{tool=\"search_code\",transport=\"ui\",class=\"interactive\"} 2\n";
    assert!(t.contains(line), "{line}{t}");
    assert!(
        !t.contains("alice") && !t.contains("Ui") && !t.contains("Agent"),
        "{t}"
    );
}

/// A refusal is logged with the class its cap used (here `batch`, where the
/// log's own guess for `list_refs` is `interactive`), and is counted but
/// not timed in the duration histogram.
#[test]
fn a_refusal_logs_the_cap_class_and_is_not_timed() {
    use std::os::unix::fs::PermissionsExt;
    let gate = Arc::new(Gate::default());
    let core = gated_core(gate, caps(1, 1));
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let key = dir.path().join("k");
    std::fs::write(&key, [7u8; 32]).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let path = dir.path().join("q.log");
    let log = QueryLog::open(&path, &key, 1 << 20, Arc::new(ManualClock::fixed())).unwrap();
    let p = Principal::user("alice");
    let args = json!({"repo": "fixtures/alpha", "contains_commit": a_commit()});
    let call = || {
        call_logged(
            &core,
            Some(&log),
            "http",
            &p,
            "list_refs",
            &args,
            CancelToken::new(),
        )
    };

    let held = core
        .in_flight()
        .admit(&alice(), Surface::Agent, Class::Batch)
        .unwrap();
    let e = call().unwrap_err();
    assert_eq!(e.code.as_str(), "overloaded");
    let t = core.tool_metrics().render();
    assert!(
        t.contains(
            "lf_tool_calls_total{tool=\"list_refs\",transport=\"http\",outcome=\"overloaded\"} 1\n"
        ),
        "{t}"
    );
    assert!(
        !t.contains("lf_tool_call_duration_seconds_count{tool=\"list_refs\"}"),
        "a refusal is not timed: {t}"
    );
    drop(held);
    call().unwrap();
    let t = core.tool_metrics().render();
    assert!(
        t.contains("lf_tool_call_duration_seconds_count{tool=\"list_refs\"} 1\n"),
        "the admitted call is timed: {t}"
    );

    let lines: Vec<Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["error"], "overloaded", "{}", lines[0]);
    assert_eq!(lines[0]["class"], "batch", "the cap hit: {}", lines[0]);
    assert_eq!(lines[1]["error"], Value::Null, "{}", lines[1]);
    assert_eq!(lines[1]["class"], "interactive", "unchanged: {}", lines[1]);
}

/// With no caps (the library's and the standalone server's default) many
/// calls of one principal run at once.
#[test]
fn off_by_default() {
    let gate = Arc::new(Gate::default());
    let core = gated_core(gate.clone(), None);
    let s = start(core.clone());
    gate.close();
    let held = hold(&s, ALICE, "list_tree", held_args(), 20);
    gate.await_waiting(20);
    assert_eq!(tool(&s, ALICE, "search_code", &search_args()).status, 200);
    gate.open();
    for h in held {
        assert_eq!(h.join().unwrap().status, 200);
    }
    assert_eq!(core.in_flight().principals(), 0);
}

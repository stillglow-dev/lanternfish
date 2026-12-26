//! What large answers hold in memory: a search holds the lines it can show,
//! not every line that matches, and what it holds past its own part comes
//! from a room that all requests share and is given back.
//!
//! Heap bytes are counted with a global allocator, per thread, so the tests
//! can run at once.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};

use axum::body::HttpBody;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{BUSY_HINT, Core, CoreConfig, RunOpts, Shown};
use lanternfish_server::http::{HttpConfig, router};
use lanternfish_server::principal::Principal;
use lanternfish_server::search_code::compile;
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::AllVisible;
use lanternfish_server::web::UiConfig;
use lanternfish_server::zoekt_api::{self, ApiReply};
use serde_json::{Value, json};

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/web.rs"]
mod web;

struct Counting;

thread_local! {
    static CURRENT: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn count(bytes: isize) {
    // A thread that ends has no counters left: not counted.
    let _ = CURRENT.try_with(|c| {
        c.set(c.get() + bytes);
        let _ = PEAK.try_with(|p| p.set(p.get().max(c.get())));
    });
}

// SAFETY: forwards to the system allocator; only counts bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(-(layout.size() as isize));
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// The most bytes held at once during `f`, over those held before.
fn peak<T>(f: impl FnOnce() -> T) -> (usize, T) {
    let before = CURRENT.get();
    PEAK.set(before);
    let out = f();
    ((PEAK.get() - before) as usize, out)
}

fn index(dir: &tempfile::TempDir, files: Vec<(&'static str, String)>) -> Arc<dyn IndexSnapshot> {
    let specs = vec![("h/r", "main", vec![("main", files)])];
    let m = corpus::make_corpus(dir.path(), "t", specs);
    corpus::build_index(&m, &dir.path().join("idx"))
}

fn server(snap: &Arc<dyn IndexSnapshot>, budgets: Budgets) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            budgets,
            ..Default::default()
        },
    )
}

fn call(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    tools::call(core, &Principal::user(who), tool, args, CancelToken::new())
        .unwrap_or_else(|e| panic!("{tool} {args}: {}", e.to_json()))
        .structured
}

const LINES: usize = 60_000;

/// Files that match on every one of their short lines, far more than an
/// answer shows.
fn many_lines(dir: &tempfile::TempDir, files: usize) -> Arc<dyn IndexSnapshot> {
    let files = (0..files)
        .map(|i| {
            let name: &'static str = format!("f{i:02}.txt").leak();
            (name, format!("own {i}\n{}", "x\n".repeat(LINES)))
        })
        .collect();
    index(dir, files)
}

#[test]
fn a_search_holds_the_lines_it_can_show() {
    /// Holding every line of them takes over 20 MB.
    const FILES: usize = 24;
    let dir = tempfile::tempdir().unwrap();
    let snap = many_lines(&dir, FILES);
    let core = server(
        &snap,
        Budgets {
            response_bytes: 64 << 10,
            ..Budgets::default().without_wall_time()
        },
    );
    // Verifying one file takes some room for each of its lines. An answer
    // of one file shows how much.
    let one = json!({"query": "x", "k": 1, "scope": {"path": "f00.txt"}});
    call(&core, "a", "search_code", &one);
    let (base, _) = peak(|| call(&core, "a", "search_code", &one));
    let calls = [
        ("search_code", json!({"query": "x", "k": FILES})),
        ("search_code", json!({"query": "x", "k": null})),
        (
            "search_code",
            json!({"query": "x", "k": FILES, "order": "rank"}),
        ),
        (
            "search_code",
            json!({"query": "x", "k": FILES, "lines_per_file": 2, "context": 5}),
        ),
        ("where_else", json!({"target": {"snippet": "x"}, "k": 5})),
    ];
    for (tool, args) in calls {
        call(&core, "a", tool, &args);
        let (bytes, out) = peak(|| call(&core, "a", tool, &args));
        let more = bytes.saturating_sub(base);
        assert!(more < 6 << 20, "{tool} {args}: {more} bytes over {base}");
        // The counts are of every line all the same.
        if tool == "where_else" {
            let all = (FILES * LINES) as u64;
            assert!(out.to_string().contains(&all.to_string()), "{out}");
            continue;
        }
        let row = &out["results"][0];
        assert_eq!(row["match_count"], json!(LINES), "{args}");
        let shown = row["lines"].as_array().unwrap().len();
        assert_eq!(row["lines_omitted"], json!(LINES - shown), "{args}");
    }
}

/// The context of a row leaves out the lines that match, also those after
/// the last line it shows, which are not in the row.
#[test]
fn context_leaves_out_matching_lines_that_are_not_shown() {
    let dir = tempfile::tempdir().unwrap();
    let text: String = (1..=40)
        .map(|n| match n % 4 {
            0 => format!("plain {n}\n"),
            _ => format!("needle {n}\n"),
        })
        .collect();
    let core = server(&index(&dir, vec![("f.txt", text)]), Budgets::default());
    for (shown, context) in [(1, 5), (2, 1), (3, 4), (7, 2)] {
        let args = json!({"query": "needle", "lines_per_file": shown, "context": context});
        let out = call(&core, "a", "search_code", &args);
        let row = &out["results"][0];
        let numbers = |k: &str| -> Vec<u64> {
            let rows = row[k].as_array().into_iter().flatten();
            rows.map(|l| l[0].as_u64().unwrap()).collect()
        };
        let lines = numbers("lines");
        assert_eq!(lines.len(), shown, "{row}");
        let near = |n: &u64| lines.iter().any(|l| l.abs_diff(*n) <= context);
        let want: Vec<u64> = (1..=40).filter(|n| n % 4 == 0).filter(near).collect();
        assert_eq!(numbers("context"), want, "{args}");
    }
}

fn api(core: &Core, who: &str) -> ApiReply {
    let body = json!({"Q": "x", "Opts": {}}).to_string();
    zoekt_api::api_search(
        core,
        &Principal::user(who),
        body.as_bytes(),
        CancelToken::new(),
    )
}

/// Sends a request and reads the head of the reply: its status, its length,
/// and the connection with the rest unread.
fn unread(addr: &str, head: &str, body: &[u8]) -> (String, usize, TcpStream) {
    let mut c = TcpStream::connect(addr).unwrap();
    c.write_all(head.as_bytes()).unwrap();
    let length = format!("Content-Length: {}\r\n\r\n", body.len());
    c.write_all(length.as_bytes()).unwrap();
    c.write_all(body).unwrap();
    let mut got = Vec::new();
    while !got.ends_with(b"\r\n\r\n") {
        let mut one = [0];
        c.read_exact(&mut one).unwrap();
        got.push(one[0]);
    }
    let got = String::from_utf8(got).unwrap().to_lowercase();
    let length = got
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .unwrap_or_else(|| panic!("a reply without a length: {got}"));
    (got[9..12].to_string(), length.parse().unwrap(), c)
}

/// The head of a request that posts JSON as `token`.
fn post(s: &web::Srv, path: &str, token: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n",
        s.host
    )
}

/// A client that does not read its reply keeps the room it takes, and one
/// that goes away gives it back.
#[test]
fn a_reply_keeps_its_room_until_the_client_has_it() {
    let dir = tempfile::tempdir().unwrap();
    let snap = many_lines(&dir, 4);
    let size = api(&server(&snap, Budgets::default()), "a").body.len();
    let budgets = Budgets {
        held_free_bytes: 1 << 20,
        held_bytes: 2 * size,
        held_shared_bytes: 7 * size,
        ..Budgets::default().without_wall_time()
    };
    let s = web::serve(server(&snap, budgets), web::tokens(), None, |_| {});
    let body = br#"{"Q": "x", "Opts": {}}"#;
    let ask = || unread(&s.addr, &post(&s, "/api/search", web::ALICE), body);
    let kept = [ask(), ask()];
    assert!(kept.iter().all(|(status, ..)| status == "200"));
    assert_eq!(ask().0, "429");
    drop(kept);
    // The server sees that they are gone soon, not at once. A search waits
    // up to 5 s for room.
    assert!((0..20).any(|_| ask().0 == "200"));
}

/// Replies that wait unread are bounded together, also when each is far
/// smaller than what one call may hold without asking: on every route
/// that answers with content. Another caller is still answered.
#[test]
fn small_replies_that_wait_unread_are_bounded_together() {
    const FREE: usize = 24 << 20;
    const SHARED: usize = 48 << 20;
    const CALLS: usize = 30;
    let dir = tempfile::tempdir().unwrap();
    // Six bytes of JSON for each control character: a tool answers with one
    // file when its text is this long.
    let text = format!("xy{}\n", "\u{1}".repeat(98)).repeat(10_000);
    let files = (0..8)
        .map(|i| {
            let name: &'static str = format!("f{i}.txt").leak();
            (name, format!("own {i}\n{text}"))
        })
        .collect();
    let snap = index(&dir, files);
    let budgets = Budgets {
        // Replies too large for the buffers of a connection.
        response_bytes: 32 << 20,
        held_free_bytes: FREE,
        held_shared_bytes: SHARED,
        ..Budgets::default().without_wall_time()
    };
    let s = web::serve(server(&snap, budgets), web::tokens(), None, |_| {});
    let search = json!({"query": "xy"});
    let mcp = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "search_code", "arguments": search}});
    let page = |token: &str| {
        format!(
            "GET /search?q=xy&lpf=1000000&k=1 HTTP/1.1\r\nHost: {}\r\nCookie: {}\r\n",
            s.host,
            s.sign_in(token)
        )
    };
    type Ask<'a> = (&'a str, [String; 2], String);
    let both = |path: &str| [web::ALICE, web::BOB].map(|t| post(&s, path, t));
    let routes: [Ask<'_>; 4] = [
        (
            "/api/search",
            both("/api/search"),
            json!({"Q": "xy", "Opts": {}}).to_string(),
        ),
        ("tool", both("/v1/tools/search_code"), search.to_string()),
        ("mcp", both("/mcp"), mcp.to_string()),
        ("page", [web::ALICE, web::BOB].map(page), String::new()),
    ];
    for (name, [alice, bob], body) in routes {
        let ask = |head: &str| unread(&s.addr, head, body.as_bytes());
        let mut kept = Vec::new();
        let mut held = 0;
        for _ in 0..CALLS {
            let (status, length, c) = ask(&alice);
            if status != "200" {
                assert_eq!(status, "429", "{name}");
                break;
            }
            assert!(length > 5 << 20, "{name}: {length} bytes");
            held += length;
            kept.push(c);
        }
        // Her own part, and half of the room.
        assert!(held <= FREE + SHARED / 2, "{name}: {held} bytes unread");
        assert!(held > FREE, "{name}: {held} bytes unread");
        assert_eq!(ask(&bob).0, "200", "{name}");
        drop(kept);
        assert!((0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            ask(&alice).0 == "200"
        }));
    }
}

/// Serves `core`; a reply to a request with an `x-keep` header is kept as a
/// client that does not read would, and only its status and size are sent.
fn keeping(core: Arc<Core>) -> (web::Srv, Arc<Mutex<Vec<Response>>>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let origin = format!("http://{addr}");
    let cfg = HttpConfig {
        ui: Some(UiConfig::new(&origin).unwrap()),
        ..HttpConfig::default()
    };
    let kept: Arc<Mutex<Vec<Response>>> = Arc::default();
    let keep = kept.clone();
    let app = router(core, web::tokens(), &cfg).layer(axum::middleware::from_fn(
        move |req: Request, next: Next| {
            let keep = keep.clone();
            async move {
                let wanted = req.headers().contains_key("x-keep");
                let r = next.run(req).await;
                if !wanted {
                    return r;
                }
                let size = r.body().size_hint().exact().expect("a reply of known size");
                let told = (r.status(), size.to_string()).into_response();
                keep.lock().unwrap().push(r);
                told
            }
        },
    ));
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    let srv = web::Srv {
        host: addr.clone(),
        addr,
        origin,
    };
    (srv, kept)
}

/// Asks once with `x-keep`: the status and the size of the reply.
fn kept(s: &web::Srv, method: &str, path: &str, auth: (&str, &str), body: &str) -> (u16, usize) {
    let headers = [
        ("Host", s.host.as_str()),
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
        ("x-keep", "1"),
        auth,
    ];
    let r = web::raw(&s.addr, method, path, &headers, body.as_bytes());
    (r.status, r.text().parse().unwrap())
}

/// Every reply to a caller who signed in counts until it is sent, on every
/// route, errors too, and what was refused is counted for the operator.
#[test]
fn every_reply_counts() {
    const EACH: usize = 16 << 10;
    let dir = tempfile::tempdir().unwrap();
    let snap = index(&dir, vec![("d/f.txt", "needle\n".repeat(20))]);
    let budgets = Budgets {
        held_free_bytes: EACH,
        held_shared_bytes: EACH,
        ..Budgets::default().without_wall_time()
    };
    let core = Arc::new(server(&snap, budgets));
    let (s, all) = keeping(core.clone());
    let refused = || core.tool_metrics().replies_refused();
    let bearer = format!("Bearer {}", web::ALICE);
    let api = ("Authorization", bearer.as_str());
    let cookie = s.sign_in(web::ALICE);
    let page = ("Cookie", cookie.as_str());
    let mcp = |tool: &str| {
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": {"query": "needle"}}})
        .to_string()
    };
    let (found, none) = (mcp("search_code"), mcp("no_such_tool"));
    let routes = [
        (
            "POST",
            "/api/search",
            api,
            r#"{"Q": "needle", "Opts": {}}"#,
            true,
        ),
        (
            "POST",
            "/api/search",
            api,
            r#"{"Q": "(", "Opts": {}}"#,
            false,
        ),
        ("POST", "/api/search", api, "no JSON", false),
        (
            "POST",
            "/v1/tools/search_code",
            api,
            r#"{"query": "needle"}"#,
            true,
        ),
        (
            "POST",
            "/v1/tools/search_code",
            api,
            r#"{"query": 1}"#,
            false,
        ),
        ("POST", "/v1/tools/no_such_tool", api, "{}", false),
        ("POST", "/mcp", api, &found, true),
        ("POST", "/mcp", api, &none, true),
        ("GET", "/v1/whoami", api, "", true),
        ("GET", "/search?q=needle", page, "", true),
        ("GET", "/search?q=(", page, "", false),
        ("GET", "/file?repo=h%2Fr&path=d%2Ff.txt", page, "", true),
        ("GET", "/file?repo=h%2Fr&path=none", page, "", false),
        ("GET", "/tree?repo=h%2Fr", page, "", true),
        ("GET", "/repos", page, "", true),
        ("GET", "/find?q=f", page, "", true),
        ("GET", "/explain?q=needle", page, "", true),
        (
            "GET",
            "/compare?repo=h%2Fr&base=main&head=main",
            page,
            "",
            true,
        ),
    ];
    for (method, path, auth, body, answers) in routes {
        let ask = || kept(&s, method, path, auth, body);
        let before = refused();
        let (mut held, mut n) = (0, 0);
        loop {
            let (status, size) = ask();
            if status == 429 {
                break;
            }
            assert_eq!(status == 200, answers, "{path} {body}: {status}");
            held += size;
            n += 1;
            assert!(
                size > 0 && held <= EACH + EACH / 2,
                "{path} {body}: {n} replies, {held} bytes"
            );
        }
        assert!(n > 0, "{path} {body}");
        // A search asks before it makes the reply, and is refused itself.
        let search = path == "/api/search" && answers;
        assert_eq!(refused() - before, u64::from(!search), "{path} {body}");
        all.lock().unwrap().clear();
        assert_ne!(ask().0, 429, "{path} {body}");
        all.lock().unwrap().clear();
    }
}

/// A reply that waits takes the memory it counts for, not more.
#[test]
fn a_reply_takes_what_it_counts() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!("needle {}\n", "z".repeat(100)).repeat(1_500);
    let snap = index(&dir, vec![("f.txt", text)]);
    let (s, all) = keeping(Arc::new(server(&snap, Budgets::default())));
    let bearer = format!("Bearer {}", web::ALICE);
    let api = ("Authorization", bearer.as_str());
    let cookie = s.sign_in(web::ALICE);
    let search = json!({"query": "needle", "lines_per_file": 1_500});
    let mcp = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "search_code", "arguments": search}});
    let file = "/file?repo=h%2Fr&path=f.txt";
    for (method, path, auth, body) in [
        ("POST", "/v1/tools/search_code", api, search.to_string()),
        ("POST", "/mcp", api, mcp.to_string()),
        ("GET", file, ("Cookie", cookie.as_str()), String::new()),
    ] {
        let (status, size) = kept(&s, method, path, auth, &body);
        assert!(status == 200 && size > 50_000, "{path}: {status}, {size}");
        let mut kept = std::mem::take(&mut *all.lock().unwrap());
        let before = CURRENT.get();
        kept.clear();
        let freed = (before - CURRENT.get()) as usize;
        assert!(
            freed >= size && freed < size + size / 4,
            "{path}: {freed} of {size}"
        );
    }
}

/// Names count in a reply as it has them, escaped.
#[test]
fn escaped_names_count_in_a_reply() {
    let dir = tempfile::tempdir().unwrap();
    let files = (0..100)
        .map(|i| {
            let name: &'static str = format!("{i:03}{}", "\u{1}".repeat(200)).leak();
            (name, format!("needle {i}\n"))
        })
        .collect();
    let snap = index(&dir, files);
    let ask = |held_bytes: usize| {
        let budgets = Budgets {
            held_bytes,
            ..Budgets::default()
        };
        let body = br#"{"Q": "needle", "Opts": {}}"#;
        let who = Principal::user("a");
        zoekt_api::api_search(&server(&snap, budgets), &who, body, CancelToken::new())
    };
    let whole = ask(Budgets::default().held_bytes);
    assert_eq!(whole.status, 200);
    assert!(whole.body.len() > 120_000, "{}", whole.body.len());
    assert_eq!(ask(whole.body.len() - 1).status, 422);
}

/// A search with the default `k` holds no more than its own part, however
/// long or many the matching lines are: it is whole when there is no room.
#[test]
fn a_default_search_needs_no_room() {
    let dir = tempfile::tempdir().unwrap();
    let long = "function(){}".repeat(35_000);
    let short = "function\n".repeat(30_000);
    let files = |ext: &str, text: &str| -> Vec<(&'static str, String)> {
        (0..52)
            .map(|i| {
                let name: &'static str = format!("f{i:02}.{ext}").leak();
                (name, format!("{text}{i}"))
            })
            .collect()
    };
    let mut all = files("js", &long);
    all.extend(files("txt", &short));
    let snap = index(&dir, all);
    let ample = server(&snap, Budgets::default().without_wall_time());
    let full = server(
        &snap,
        Budgets {
            held_shared_bytes: 0,
            ..Budgets::default().without_wall_time()
        },
    );
    let same = |tool: &str, args: &Value| {
        let of = |core: &Core| {
            let mut v = call(core, "a", tool, args);
            for k in ["snapshot", "cursor"] {
                v.as_object_mut().unwrap().remove(k);
            }
            v
        };
        let (a, b) = (of(&ample), of(&full));
        assert!(a == b, "{tool} {args}: {} {}", a["skipped"], b["skipped"]);
        a
    };
    for path in ["*.js", "*.txt"] {
        for more in [
            json!({}),
            json!({"order": "rank"}),
            json!({"lines_per_file": 1, "context": 5}),
            json!({"per_repo_limit": 40}),
        ] {
            let mut args = json!({"query": "function", "scope": {"path": path}});
            args.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            let v = same("search_code", &args);
            assert!(!v["results"].as_array().unwrap().is_empty());
        }
    }
    let v = same("where_else", &json!({"target": {"snippet": "function"}}));
    assert_eq!(v["complete"], json!(false), "k cuts it");
    // With the places of the matches.
    let ctx = full.begin(&Principal::user("a"), None).unwrap();
    let scope = ctx.scope_where(None, None, &|_| true).unwrap();
    let opts = RunOpts {
        shown: Some(Shown {
            lines: usize::MAX,
            bytes: 256 << 10,
            line_bytes: 512,
            after: 0,
        }),
        ..RunOpts::new(Some(50))
    };
    for query in ["function file:js", "function file:txt"] {
        let args = serde_json::from_value(json!({"query": query, "syntax": "zoekt"})).unwrap();
        let program = compile(&args).unwrap().program;
        let o = ctx
            .run_spans(&program, &scope, &opts, Some(usize::MAX))
            .unwrap();
        assert!(!o.no_room && o.groups.len() == 50, "{query}");
    }
}

/// A reply takes its room until it was sent, whoever asked for it. While
/// there is none, a large answer is refused or cut and says why; an
/// ordinary one is not touched. Then all is as before.
#[test]
fn large_answers_share_one_room() {
    const FREE: usize = 512 << 10;
    let dir = tempfile::tempdir().unwrap();
    let snap = many_lines(&dir, 4);
    let alone = api(&server(&snap, Budgets::default()), "a");
    assert_eq!(alone.status, 200);
    let size = alone.body.len();
    let core = server(
        &snap,
        Budgets {
            // Less than the results take.
            held_free_bytes: FREE,
            held_bytes: 2 * size,
            // One caller has half: one reply and another search, or two
            // replies. Then there is no room for a search, whoever asks.
            held_shared_bytes: 6 * size - 7 * FREE / 2,
            ..Budgets::default().without_wall_time()
        },
    );
    let lines = json!({"query": "x", "k": null});
    let files = json!({"query": "x", "k": null, "mode": "files"});
    let ask = |args: &Value| call(&core, "c", "search_code", args);
    let (large, small) = (ask(&lines), ask(&files));
    assert_eq!(large["truncation_reason"]["kind"], "cap", "{large}");
    assert_eq!(small["complete"], json!(true), "{small}");

    let refused = |r: ApiReply| {
        let text: String = String::from_utf8(r.body)
            .unwrap()
            .chars()
            .take(300)
            .collect();
        assert_eq!(r.status, 429, "{text}");
        assert!(text.contains("busy with other large searches"), "{text}");
    };
    let mut kept = Vec::new();
    for who in ["a", "b"] {
        for _ in 0..2 {
            let r = api(&core, who);
            assert_eq!(r.status, 200);
            assert!(r.body == alone.body, "another reply");
            kept.push(r);
        }
        refused(api(&core, who));
    }
    refused(api(&core, "c"));
    let cut = ask(&lines);
    assert_eq!(cut["complete"], json!(false), "{cut}");
    assert_eq!(cut["truncation_reason"]["kind"], "budget", "{cut}");
    assert_eq!(cut["skipped"][0]["reason"], "budget", "{cut}");
    assert_eq!(cut["skipped"][0]["suggested"]["hint"], BUSY_HINT, "{cut}");
    // The cut is where the others left room: a later page could not repeat it.
    assert_eq!(cut.get("cursor"), None, "{cut}");
    // Nor does a call on the same snapshot have a room of its own.
    let again = json!({"query": "x", "k": null, "snapshot": large["snapshot"]});
    let again = ask(&again);
    assert_eq!(again["truncation_reason"]["kind"], "budget", "{again}");
    assert_eq!(ask(&files)["results"], small["results"]);

    kept.clear();
    assert_eq!(api(&core, "a").status, 200);
    assert_eq!(ask(&lines)["results"], large["results"]);
}

/// What a search holds of a file is enough to fill an answer: with the
/// places of the matches, and without.
#[test]
fn a_file_with_too_many_lines_fills_the_answer() {
    const RESPONSE: usize = 100_000;
    let dir = tempfile::tempdir().unwrap();
    for (i, line) in ["x", "x x x", "x \u{e9} x", "a longer line with one x"]
        .iter()
        .enumerate()
    {
        let dir = tempfile::tempdir_in(dir.path()).unwrap();
        let snap = index(&dir, vec![("f.txt", format!("{line}\n").repeat(20_000))]);
        let core = server(
            &snap,
            Budgets {
                response_bytes: RESPONSE,
                ..Budgets::default().without_wall_time()
            },
        );
        for spans in [false, true] {
            let args = json!({"query": "x", "spans": spans});
            let who = Principal::user("a");
            let v = tools::call(&core, &who, "search_code", &args, CancelToken::new());
            let row = &v.unwrap().structured["results"][0];
            assert_eq!(row.get("spans").is_some(), spans);
            let shown = row["lines"].as_array().unwrap().len() as u64;
            assert_eq!(row["lines_omitted"], json!(20_000 - shown));
            // Less than the room for a cursor, and for one more line.
            let size = row.to_string().len();
            assert!(size + 2_000 > RESPONSE, "{i} {spans}: {size} bytes");
        }
    }
}

/// Four files whose lines take more than an answer shows, and a small one
/// to fill the room with.
fn crowded(dir: &tempfile::TempDir, held_free_bytes: usize) -> Core {
    let mut files: Vec<(&'static str, String)> = (0..4)
        .map(|i| {
            let name: &'static str = format!("f{i}.txt").leak();
            (name, format!("own {i}\n{}", "x\n".repeat(LINES)))
        })
        .collect();
    files.push(("small.txt", "fill\n".repeat(800)));
    server(
        &index(dir, files),
        Budgets {
            held_free_bytes,
            held_bytes: 500_000,
            held_shared_bytes: 4 << 20,
            ..Budgets::default().without_wall_time()
        },
    )
}

/// Replies of two callers that leave no room for anyone else's search.
fn fill(core: &Core) -> Vec<ApiReply> {
    let body = json!({"Q": "fill", "Opts": {}}).to_string();
    let mut kept = Vec::new();
    for who in ["a", "b"] {
        let who = Principal::user(who);
        loop {
            let r = zoekt_api::api_search(core, &who, body.as_bytes(), CancelToken::new());
            if r.status != 200 {
                assert_eq!(r.status, 429);
                break;
            }
            assert!(r.body.len() < 100_000);
            kept.push(r);
            assert!(kept.len() < 1_000, "no end to unread replies");
        }
    }
    kept
}

/// A first file that is larger than the search's own part is refused when
/// there is no room, in either order: it is not held uncounted.
#[test]
fn a_first_file_without_room_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let core = crowded(&dir, 100_000);
    let ask = |order: &str| {
        let args = json!({"query": "x", "k": 2, "order": order});
        let who = Principal::user("c");
        tools::call(&core, &who, "search_code", &args, CancelToken::new())
    };
    let kept = fill(&core);
    for order in ["canonical", "rank"] {
        let e = ask(order).unwrap_err().to_json().to_string();
        assert!(e.contains("overloaded"), "{order}: {e}");
        assert!(e.contains("busy with other large searches"), "{order}: {e}");
    }
    drop(kept);
    for order in ["canonical", "rank"] {
        assert!(ask(order).is_ok(), "{order}");
    }
}

/// A search that finds no room waits for it.
#[test]
fn a_search_waits_for_room() {
    let dir = tempfile::tempdir().unwrap();
    let core = crowded(&dir, 300_000);
    let args = json!({"query": "x", "k": 2});
    call(&core, "c", "search_code", &args);
    let since = std::time::Instant::now();
    let whole = call(&core, "c", "search_code", &args);
    let took = since.elapsed();
    let kept = fill(&core);
    std::thread::scope(|s| {
        s.spawn(|| {
            // The search has asked by then, and still waits.
            std::thread::sleep(took + std::time::Duration::from_secs(1));
            drop(kept);
        });
        let got = call(&core, "c", "search_code", &args);
        assert_eq!(got["skipped"], whole["skipped"]);
        assert_eq!(got["results"], whole["results"]);
        assert_eq!(got["truncation_reason"], whole["truncation_reason"]);
    });
}

/// A later page of an answer that the byte budget cut needs the room that
/// the first one had. Without it the page is refused for that reason, and
/// the cursor is good when there is room again.
#[test]
fn a_later_page_without_room_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let core = crowded(&dir, 300_000);
    let first = json!({"query": "x", "k": null});
    let v = call(&core, "c", "search_code", &first);
    assert_eq!(v["truncation_reason"]["kind"], "budget", "{v}");
    let mut next = first.clone();
    next["cursor"] = v["cursor"].clone();
    assert!(next["cursor"].is_string(), "{v}");
    let who = Principal::user("c");
    let ask = || tools::call(&core, &who, "search_code", &next, CancelToken::new());
    let kept = fill(&core);
    let e = ask().unwrap_err().to_json().to_string();
    assert!(e.contains("overloaded"), "{e}");
    assert!(e.contains("busy with other large searches"), "{e}");
    drop(kept);
    let page = ask().unwrap().structured;
    assert_eq!(page["results"][0]["path"], "f1.txt", "{page}");
}

/// The context of the lines counts in the size of a reply.
#[test]
fn the_context_of_a_reply_takes_room() {
    let dir = tempfile::tempdir().unwrap();
    let block = format!("needle\n{}", format!("{}\n", "z".repeat(90)).repeat(10));
    let snap = index(&dir, vec![("f.txt", block.repeat(400))]);
    let ask = |core: &Core, context: usize| {
        let body = json!({"Q": "needle", "Opts": {"NumContextLines": context}});
        let who = Principal::user("a");
        zoekt_api::api_search(core, &who, body.to_string().as_bytes(), CancelToken::new())
    };
    let ample = server(&snap, Budgets::default());
    let (plain, wide) = (ask(&ample, 0).body.len(), ask(&ample, 5).body.len());
    assert!(wide > 10 * plain, "{plain} {wide}");
    let core = server(
        &snap,
        Budgets {
            held_free_bytes: 2 * plain,
            held_shared_bytes: 4 * plain,
            ..Budgets::default()
        },
    );
    assert_eq!(ask(&core, 0).status, 200);
    assert_eq!(ask(&core, 5).status, 429);
}

/// A search that holds as much as it may, whose first page then ends on the
/// response size: both are named, and the cursor reaches what was held.
#[test]
fn a_full_search_and_a_full_page_are_both_named() {
    let dir = tempfile::tempdir().unwrap();
    let core = crowded(&dir, 300_000);
    let mut args = json!({"query": "x", "k": 3});
    let mut paths = Vec::new();
    for also in [json!(["cap"]), Value::Null] {
        let v = call(&core, "c", "search_code", &args);
        let why = &v["truncation_reason"];
        assert_eq!((&why["kind"], &why["also"]), (&json!("budget"), &also));
        assert_eq!(v["complete"], json!(false));
        assert_eq!(v["cursor"].is_string(), !also.is_null(), "{why}");
        assert!(v.to_string().len() < (256 << 10) + 4_096);
        for r in v["results"].as_array().unwrap() {
            paths.push(r["path"].as_str().unwrap().to_owned());
        }
        args["cursor"] = v["cursor"].clone();
    }
    assert_eq!(paths, ["f0.txt", "f1.txt"]);
}

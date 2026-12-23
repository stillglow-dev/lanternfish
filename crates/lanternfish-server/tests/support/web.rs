//! Shared by the web UI tests: the fixtures index, a router with the UI
//! bound to `127.0.0.1:0`, a raw HTTP/1.1 client (localhost only), static
//! sign-in, and small HTML helpers (CSRF field, entity decoding, a tag
//! tokenizer).

#![allow(dead_code)]

#[path = "fixture_dir.rs"]
pub(super) mod dirs;
pub(super) use dirs::fixture_dir;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lanternfish_core::fixtures;
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::http::{HttpConfig, router};
use lanternfish_server::principal::{Authenticator, StaticTokens, token_hash_hex};
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use lanternfish_server::web::UiConfig;
use serde_json::json;

pub const ALICE: &str = "tok-alice-0123456789";
pub const BOB: &str = "tok-bob-0123456789";

pub struct Fx {
    pub root: PathBuf,
    pub manifest: Manifest,
    pub snap: Arc<dyn IndexSnapshot>,
}

/// The synthetic fixtures, indexed once per test binary.
pub fn fixture() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let root = fixture_dir();
        let m = fixtures::build(&root.join("fixtures")).unwrap();
        let idx = root.join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
        let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
        Fx {
            root,
            manifest: m,
            snap,
        }
    })
}

/// alice sees every fixture ref; bob as in `tests/e2e.rs` (no fork, no
/// alpha `feature-x`).
pub fn visibility() -> Arc<dyn Visibility> {
    let v = json!({"principals": {
        "alice": ["fixtures/*"],
        "bob": ["fixtures/*", "!fixtures/alpha-fork", "!fixtures/alpha@refs/heads/feature-x"],
    }});
    Arc::new(RefSetVisibility::from_json_str(&v.to_string(), ManualClock::fixed().now()).unwrap())
}

pub fn core_with(snap: &Arc<dyn IndexSnapshot>, vis: Arc<dyn Visibility>) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        vis,
        clock,
        CoreConfig::default(),
    )
}

pub fn core() -> Core {
    core_with(&fixture().snap, visibility())
}

/// [`core`] under `[serve.rank] default_order = "rank"` (D83, B7):
/// every search the UI sends, which names no `order`, is ranked.
pub fn ranked_core() -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        visibility(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            rank: lanternfish_server::rank::RankConfig {
                default_order: lanternfish_server::rank::Order::Rank,
                ..Default::default()
            },
            ..CoreConfig::default()
        },
    )
}

/// [`core`] on the `search_ranked1` arm: every search is ranked, and its
/// rows carry no `category` (D53 item 9).
pub fn ranked1_core() -> Core {
    use lanternfish_server::toolset::{Arm, Toolset};
    Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        visibility(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::SearchRanked1, None).unwrap(),
            ..CoreConfig::default()
        },
    )
}

pub fn all_visible_core(snap: &Arc<dyn IndexSnapshot>) -> Core {
    core_with(snap, Arc::new(AllVisible::new(ManualClock::fixed().now())))
}

/// alice and bob as static tokens.
pub fn tokens() -> Arc<dyn Authenticator> {
    tokens_for(&[
        (ALICE, "alice", "alice@example.test"),
        (BOB, "bob", "bob@example.test"),
    ])
}

pub fn tokens_for(entries: &[(&str, &str, &str)]) -> Arc<dyn Authenticator> {
    let t: Vec<_> = entries
        .iter()
        .map(|(tok, id, display)| {
            json!({"blake3": token_hash_hex(tok), "principal": {"id": id, "display": display}})
        })
        .collect();
    Arc::new(StaticTokens::from_json_str(&json!({ "tokens": t }).to_string()).unwrap())
}

/// A running router.
pub struct Srv {
    /// Where to connect.
    pub addr: String,
    /// The `Host` to send (the public authority).
    pub host: String,
    /// The public origin.
    pub origin: String,
}

/// Serve `core` with the UI on `127.0.0.1:0`. `public`: an explicit
/// public URL (default `http://<bound address>`); `tweak` edits the
/// config before the router is built.
pub fn serve(
    core: Core,
    auth: Arc<dyn Authenticator>,
    public: Option<&str>,
    tweak: impl FnOnce(&mut HttpConfig),
) -> Srv {
    serve_rt(core, auth, public, tweak, None)
}

/// [`serve`] on a runtime whose blocking pool has at most
/// `max_blocking` threads (tokio's default, 512, when `None`).
pub fn serve_rt(
    core: Core,
    auth: Arc<dyn Authenticator>,
    public: Option<&str>,
    tweak: impl FnOnce(&mut HttpConfig),
    max_blocking: Option<usize>,
) -> Srv {
    serve_wrapped(core, auth, public, tweak, max_blocking, |app| app)
}

/// [`serve_rt`] with the finished router passed through `wrap`.
pub fn serve_wrapped(
    core: Core,
    auth: Arc<dyn Authenticator>,
    public: Option<&str>,
    tweak: impl FnOnce(&mut HttpConfig),
    max_blocking: Option<usize>,
    wrap: impl FnOnce(axum::Router) -> axum::Router,
) -> Srv {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let public = public
        .map(str::to_string)
        .unwrap_or_else(|| format!("http://{addr}"));
    let ui = UiConfig::new(&public).unwrap();
    let host = ui.public_url.authority().to_string();
    let origin = ui.public_url.origin().to_string();
    let mut cfg = HttpConfig {
        ui: Some(ui),
        ..HttpConfig::default()
    };
    tweak(&mut cfg);
    let app = wrap(router(Arc::new(core), auth, &cfg));
    std::thread::spawn(move || {
        let mut b = tokio::runtime::Builder::new_multi_thread();
        b.worker_threads(2).enable_all();
        if let Some(n) = max_blocking {
            b.max_blocking_threads(n);
        }
        let rt = b.build().unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    Srv { addr, host, origin }
}

#[derive(Debug, Clone)]
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }

    /// `name=value` of the `Set-Cookie` that sets `prefix…`.
    pub fn cookie(&self, prefix: &str) -> Option<String> {
        self.all("set-cookie")
            .into_iter()
            .find(|c| c.starts_with(prefix) && !c.contains("Max-Age=0"))
            .map(|c| c.split(';').next().unwrap().to_string())
    }
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let nl = b.windows(2).position(|w| w == b"\r\n").unwrap();
        let n = usize::from_str_radix(std::str::from_utf8(&b[..nl]).unwrap().trim(), 16).unwrap();
        b = &b[nl + 2..];
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&b[..n]);
        b = &b[n + 2..];
    }
}

/// One request. `headers` may include `Host`; otherwise `host` is sent.
pub fn raw(addr: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Resp {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    s.write_all(req.as_bytes()).unwrap();
    let _ = s.write_all(body);
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let end = out
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("{method} {path}: no response head"));
    let head = String::from_utf8(out[..end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let mut r = Resp {
        status,
        headers,
        body: out[end + 4..].to_vec(),
    };
    if r.header("transfer-encoding") == Some("chunked") {
        r.body = dechunk(&r.body);
    }
    r
}

impl Srv {
    /// A GET with the public `Host`, an optional cookie and extra headers.
    pub fn get(&self, path: &str, cookie: Option<&str>, extra: &[(&str, &str)]) -> Resp {
        let mut h: Vec<(&str, &str)> = vec![("Host", &self.host)];
        if let Some(c) = cookie {
            h.push(("Cookie", c));
        }
        h.extend_from_slice(extra);
        raw(&self.addr, "GET", path, &h, b"")
    }

    /// A same-origin form POST (exact `Origin`, `Sec-Fetch-Site:
    /// same-origin`) with `extra` headers appended.
    pub fn post_form(&self, path: &str, cookie: Option<&str>, form: &str) -> Resp {
        let mut h: Vec<(&str, &str)> = vec![
            ("Host", &self.host),
            ("Origin", &self.origin),
            ("Sec-Fetch-Site", "same-origin"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ];
        if let Some(c) = cookie {
            h.push(("Cookie", c));
        }
        raw(&self.addr, "POST", path, &h, form.as_bytes())
    }

    /// Sign in with a static token: the session cookie (`name=value`).
    pub fn sign_in(&self, token: &str) -> String {
        let r = self.get("/login", None, &[]);
        assert_eq!(r.status, 200);
        let login = r.cookie("lf_login").expect("login cookie");
        let csrf = csrf_field(&r.text()).expect("csrf field");
        let r = self.post_form(
            "/login",
            Some(&login),
            &format!("csrf={}&token={}", enc(&csrf), enc(token)),
        );
        assert_eq!(r.status, 303, "{}", r.text());
        r.cookie("lf_session").expect("session cookie")
    }
}

/// Form-encode (test side, independent of `web::url`).
pub fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// The value of the first `name="csrf"` input.
pub fn csrf_field(html: &str) -> Option<String> {
    let i = html.find("name=\"csrf\" value=\"")?;
    let rest = &html[i + "name=\"csrf\" value=\"".len()..];
    Some(rest[..rest.find('"')?].to_string())
}

/// The page with every CSRF value replaced by a constant.
pub fn mask_csrf(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    let pat = "name=\"csrf\" value=\"";
    while let Some(i) = rest.find(pat) {
        out.push_str(&rest[..i + pat.len()]);
        rest = &rest[i + pat.len()..];
        let e = rest.find('"').unwrap();
        out.push_str("CSRF");
        rest = &rest[e..];
    }
    out.push_str(rest);
    out
}

/// The decoded `q` and `refs` values of a page URL, space-joined (the
/// strings a request asked for).
pub fn raw_query(u: &str) -> String {
    let q = u.split_once('?').map_or("", |(_, q)| q);
    lanternfish_server::web::url::decode_query(q)
        .map(|ps| ps.into_iter().map(|(_, v)| v).collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

/// Decode the five entities the writer emits.
pub fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// The text of the page (tags dropped, entities decoded).
pub fn page_text(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push('\n');
            }
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    unescape(&out)
}

/// One token of [`html_tokens`]: a tag with its attributes, or text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tok {
    Open(String, Vec<(String, String)>),
    Close(String),
    Text(String),
}

/// A small tokenizer for the writer's output: `<name a="v" b>`, `</name>`,
/// `<!DOCTYPE …>` and text. Panics on anything else (a quote or `<` that
/// did not come from the writer would break it).
pub fn html_tokens(html: &str) -> Vec<Tok> {
    let b = html.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    let mut text = String::new();
    while i < b.len() {
        if b[i] != b'<' {
            let j = html[i..].find('<').map_or(b.len(), |j| i + j);
            text.push_str(&html[i..j]);
            i = j;
            continue;
        }
        if !text.is_empty() {
            out.push(Tok::Text(std::mem::take(&mut text)));
        }
        if html[i..].starts_with("<!DOCTYPE") {
            i += html[i..].find('>').unwrap() + 1;
            continue;
        }
        let close = b.get(i + 1) == Some(&b'/');
        let mut j = i + 1 + usize::from(close);
        let start = j;
        while j < b.len() && (b[j].is_ascii_alphanumeric()) {
            j += 1;
        }
        let name = html[start..j].to_string();
        assert!(
            !name.is_empty(),
            "bare '<' at {i}: {}",
            &html[i..(i + 40).min(html.len())]
        );
        if close {
            assert_eq!(b[j], b'>', "bad close tag {name}");
            out.push(Tok::Close(name));
            i = j + 1;
            continue;
        }
        let mut attrs = Vec::new();
        loop {
            while b[j] == b' ' {
                j += 1;
            }
            if b[j] == b'>' {
                j += 1;
                break;
            }
            let s = j;
            while b[j].is_ascii_alphanumeric() || b[j] == b'-' {
                j += 1;
            }
            let an = html[s..j].to_string();
            assert!(
                !an.is_empty(),
                "bad attribute in <{name}> at {j}: {}",
                &html[j..(j + 40).min(html.len())]
            );
            if b[j] == b'=' {
                assert_eq!(b[j + 1], b'"', "unquoted attribute {an}");
                let e = html[j + 2..].find('"').unwrap() + j + 2;
                let v = &html[j + 2..e];
                assert!(
                    !v.contains('<') && !v.contains('>') && !v.contains('\''),
                    "raw markup in {an}={v:?}"
                );
                attrs.push((an, unescape(v)));
                j = e + 1;
            } else {
                attrs.push((an, String::new()));
            }
        }
        out.push(Tok::Open(name, attrs));
        i = j;
    }
    if !text.is_empty() {
        out.push(Tok::Text(text));
    }
    out
}

/// The tag and attribute-name sequence of a page (text and values
/// dropped): what content must never change.
pub fn skeleton(html: &str) -> Vec<String> {
    html_tokens(html)
        .into_iter()
        .filter_map(|t| match t {
            Tok::Open(n, a) => Some(format!(
                "<{n}{}>",
                a.iter().map(|(k, _)| format!(" {k}")).collect::<String>()
            )),
            Tok::Close(n) => Some(format!("</{n}>")),
            Tok::Text(_) => None,
        })
        .collect()
}

/// Every `href`/`src`/`action` value of a page.
pub fn urls(html: &str) -> Vec<String> {
    html_tokens(html)
        .into_iter()
        .filter_map(|t| match t {
            Tok::Open(_, a) => Some(a),
            _ => None,
        })
        .flatten()
        .filter(|(k, _)| k == "href" || k == "src" || k == "action")
        .map(|(_, v)| v)
        .collect()
}

/// A URL the page may link to: same-origin, relative, rooted.
pub fn same_origin(u: &str) -> bool {
    (u.starts_with('/') && !u.starts_with("//")) || u.starts_with('#')
}

/// Every key of `real` (a real tool answer) is in `ours` (a test's full
/// answer), at every level; arrays compare their first elements. Panics
/// naming the first key `ours` lacks, so a field the server adds is
/// checked by the honesty tests from the day it appears.
pub fn keys_within(real: &serde_json::Value, ours: &serde_json::Value, at: &str) {
    use serde_json::Value;
    match (real, ours) {
        (Value::Object(r), Value::Object(o)) => {
            for (k, v) in r {
                let here = format!("{at}.{k}");
                let mine = o.get(k).unwrap_or_else(|| panic!("{here} is not checked"));
                keys_within(v, mine, &here);
            }
        }
        (Value::Array(r), Value::Array(o)) => {
            if let (Some(r), Some(o)) = (r.first(), o.first()) {
                keys_within(r, o, &format!("{at}[]"));
            }
        }
        _ => {}
    }
}

/// A change of a whole answer for one field path: for a closed value
/// (another value the reader accepts) or a field tied to another (`order`
/// and `rank`).
pub type Change<'a> = (&'a str, &'a dyn Fn(&mut serde_json::Value));

/// The honesty rule, checked (`web::view::NOT_SHOWN`, rank-ui step 2).
/// `answer` holds every field the page reads, with a value at each leaf.
/// Each leaf is changed in turn (the `changes` entry for its path, else a
/// string gains a letter, a number grows by one, a boolean flips) and the
/// page rendered again. Returns every field path that breaks the rule, all
/// at once: read and not shown and not listed for `page`; listed and shown
/// anyway; or a change the reader refuses (then the field needs a
/// `changes` entry the reader accepts). Paths are object keys joined by
/// `.`, with `[]` for any array element.
///
/// "Shown" means the page's bytes change: a field that reaches only an
/// attribute or a link (the `cursor` in the Next link, a match row's
/// `indexed_commit` in its pinned links) counts as shown. The pages use
/// those values, so this is deliberate; it is not a text-only check.
///
/// `fixed`: paths with one legal value in this answer (`order` on a
/// repo-counts answer, the query help envelope's `order`). Their change
/// must be refused: the page is exactly `refusal` (the unreadable-answer
/// page, status and bytes), never shown, dropped or another error.
pub fn unshown_fields(
    page: &str,
    answer: &serde_json::Value,
    changes: &[Change<'_>],
    fixed: &[&str],
    refusal: &(u16, String),
    render: &dyn Fn(&serde_json::Value) -> (u16, String),
) -> Vec<String> {
    use serde_json::Value;
    fn leaves(v: &Value, ptr: &str, path: &str, out: &mut Vec<(String, String)>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    let p = if path.is_empty() {
                        k.clone()
                    } else {
                        format!("{path}.{k}")
                    };
                    leaves(x, &format!("{ptr}/{k}"), &p, out);
                }
            }
            Value::Array(a) => {
                for (i, x) in a.iter().enumerate() {
                    leaves(x, &format!("{ptr}/{i}"), &format!("{path}[]"), out);
                }
            }
            _ => out.push((ptr.to_string(), path.to_string())),
        }
    }
    let listed = |path: &str| {
        lanternfish_server::web::view::NOT_SHOWN
            .iter()
            .any(|(p, f, why)| *p == page && *f == path && !why.trim().is_empty())
    };
    let (st, base) = render(answer);
    assert_eq!(st, 200, "the full answer must render\n{base}");
    let mut all = Vec::new();
    leaves(answer, "", "", &mut all);
    let mut bad: Vec<String> = Vec::new();
    for (ptr, path) in all {
        let mut v = answer.clone();
        match changes.iter().find(|(p, _)| *p == path) {
            Some((_, f)) => f(&mut v),
            None => {
                let leaf = v.pointer_mut(&ptr).unwrap();
                *leaf = match leaf.clone() {
                    Value::String(s) => Value::String(format!("{s}Q")),
                    Value::Number(n) => serde_json::json!(n.as_u64().expect("a whole number") + 1),
                    Value::Bool(b) => Value::Bool(!b),
                    Value::Null => panic!("{path}: give the answer a value here"),
                    _ => unreachable!(),
                };
            }
        }
        let (st, t) = render(&v);
        let why = if fixed.contains(&path.as_str()) {
            (st != refusal.0 || t != refusal.1)
                .then(|| format!("{path}: fixed, but another value is not the refusal page ({st})"))
        } else if st != 200 {
            Some(format!(
                "{path}: the change is refused ({st}); give it a change the reader accepts"
            ))
        } else if t == base && !listed(&path) {
            Some(format!("{path}: read, not shown, not in NOT_SHOWN"))
        } else if t != base && listed(&path) {
            Some(format!("{path}: in NOT_SHOWN but shown"))
        } else {
            None
        };
        if let Some(w) = why
            && !bad.contains(&w)
        {
            bad.push(w);
        }
    }
    bad
}

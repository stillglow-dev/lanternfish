//! R124 slice 2 (`docs/design/team-eval.md` §1.1 steps 3 and 6, §1.2
//! `lookup`, §1.3, §5.1 slice 2): the host check of `principal add`,
//! `--login` and `--gitlab-login`, `principal lookup` and the Bitbucket
//! Cloud member listing, against strict replay transports built from the
//! scm crate's per-host fixture shapes (no network: an unexpected request
//! is answered 599 and recorded).

mod log_sink;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use lanternfish_daemon::config::{Config, HostConfig};
use lanternfish_daemon::enroll_cli::{self, AddArgs};
use lanternfish_daemon::host_check;
use lanternfish_scm::caps::{HostCaps, HostKind};
use lanternfish_scm::guard::GuardMode;
use lanternfish_scm::http::{Method, ReplayKey, ReplayTransport, Response, Transport};
use lanternfish_scm::model::{HostId, UnixMillis};
use lanternfish_scm::store::{HostRecord, Store};
use serde_json::{Value, json};

const DAY: i64 = 86_400_000;
const GL: &str = "https://gitlab.example.test";
const BBC: &str = "https://api.bbc.example.test";
const GT: &str = "https://gitea.example.test";
const WS_UUID: &str = "{a0000000-0000-4000-8000-000000000001}";

fn private(p: &Path, body: &[u8]) {
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn enc(u: &str) -> String {
    u.replace('{', "%7B").replace('}', "%7D")
}

/// A world: a static-mode config with an enrollment key, a GitLab, a
/// Bitbucket Cloud, a Gitea and a Gerrit host (the last with no host
/// check), and a store that knows them.
struct World {
    _d: tempfile::TempDir,
    cfg: Config,
}

fn world() -> World {
    world_with(|t| t)
}

fn world_with(edit: impl FnOnce(String) -> String) -> World {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().to_path_buf();
    private(&dir.join("enroll.key"), &[5u8; 32]);
    private(&dir.join("tokens.json"), br#"{"tokens":[]}"#);
    private(&dir.join("gl.token"), b"glpat-fixture-token-value\n");
    private(&dir.join("perms.token"), b"perms-token\n");
    private(&dir.join("gt.token"), b"gitea-token\n");
    let text = edit(format!(
        r#"
data_dir = "{data}"
roles = ["serve"]
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "{dir}/tokens.json"
enrollment_key = "file:{dir}/enroll.key"
trial_ends = "{trial}"

[[host]]
id = "gitlab"
kind = "gitlab"
base_url = "{GL}"
[host.sync_identity]
cred_kind = "pat"
secret = "file:{dir}/gl.token"
scopes = ["read_api", "sudo", "read_repository"]

[[host]]
id = "bbc"
kind = "bbc"
base_url = "{BBC}"
[host.sync_identity]
cred_kind = "api_token"
secret = "file:{dir}/perms.token"
[host.bbc]
workspaces = ["acme"]
git_base = "https://bbc.example.test"
page_len = 2

[[host]]
id = "gt"
kind = "gitea"
base_url = "{GT}"
[host.sync_identity]
cred_kind = "token"
secret = "file:{dir}/gt.token"
scopes = ["all"]

[[host]]
id = "ge"
kind = "gerrit"
base_url = "https://gerrit.example.test"
"#,
        data = dir.join("data").display(),
        dir = dir.display(),
        trial = lanternfish_daemon::config::ms_date(UnixMillis::now().0 + 30 * DAY),
    ));
    let cfg = Config::parse(&text).unwrap();
    cfg.validate().unwrap();
    let mut st = Store::open(&cfg.store_path()).unwrap();
    for (h, k) in [
        ("gitlab", HostKind::GitLab),
        ("bbc", HostKind::Bbc),
        ("gt", HostKind::Gitea),
        ("ge", HostKind::Gerrit),
    ] {
        st.upsert_host(
            &HostRecord {
                id: HostId::new(h).unwrap(),
                base_url: format!("https://{h}.example.test"),
                caps: HostCaps::defaults(k),
                guard_mode: GuardMode::FailClosed,
            },
            UnixMillis(1),
        )
        .unwrap();
    }
    World { _d: d, cfg }
}

fn get(path: &str) -> ReplayKey {
    ReplayKey {
        method: Method::Get,
        path_and_query: path.into(),
        sudo: None,
    }
}

fn as_perms(path: &str) -> ReplayKey {
    ReplayKey {
        method: Method::Get,
        path_and_query: path.into(),
        sudo: Some("perms".into()),
    }
}

fn json_resp(code: u16, v: Value) -> Response {
    Response {
        status: code,
        headers: vec![],
        body: serde_json::to_vec(&v).unwrap(),
    }
}

/// A GitLab user as `GET /users/:id` answers it to an administrator (the
/// shape of the scm stand's users).
fn gl_user(id: i64, username: &str, name: &str) -> Value {
    json!({"id": id, "username": username, "name": name, "state": "active",
        "external": false, "is_admin": false, "locked": false, "bot": false,
        "web_url": format!("{GL}/{username}")})
}

/// The hosts' replays, by host id, and the transports handed out.
#[derive(Default)]
struct Hosts {
    replays: BTreeMap<String, Arc<ReplayTransport>>,
    built: Mutex<Vec<String>>,
}

impl Hosts {
    fn new() -> Self {
        Self::default()
    }
    fn with(mut self, host: &str, t: ReplayTransport) -> Self {
        self.replays.insert(host.into(), Arc::new(t));
        self
    }
    fn tf(&self) -> impl Fn(&HostConfig) -> Result<Arc<dyn Transport>> + '_ {
        move |h: &HostConfig| {
            self.built.lock().unwrap().push(h.id.clone());
            let t = self
                .replays
                .get(&h.id)
                .unwrap_or_else(|| panic!("no transport may be built for host {}", h.id));
            Ok(t.clone() as Arc<dyn Transport>)
        }
    }
    fn requests(&self, host: &str) -> Vec<String> {
        self.replays
            .get(host)
            .map(|t| t.log().into_iter().map(|r| r.path_and_query).collect())
            .unwrap_or_default()
    }
    fn misses(&self) -> usize {
        self.replays.values().map(|t| t.misses().len()).sum()
    }
}

/// GitLab answering `jdoe` as account 17, Jane Doe.
fn gitlab_jdoe() -> ReplayTransport {
    let mut t = ReplayTransport::new(GL);
    t.add(
        get("/api/v4/users?username=jdoe"),
        json_resp(200, json!([gl_user(17, "jdoe", "Jane Doe")])),
    );
    t.add(
        get("/api/v4/users/17"),
        json_resp(200, gl_user(17, "jdoe", "Jane Doe")),
    );
    t
}

struct Run {
    res: Result<()>,
    out: String,
    err: String,
    asked: Vec<String>,
}

fn add(w: &World, hosts: &Hosts, a: AddArgs, answer: bool) -> Run {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut asked = Vec::new();
    let tf = hosts.tf();
    let res = enroll_cli::add_with(
        &w.cfg,
        &a,
        &tf,
        &mut |q: &str| {
            asked.push(q.to_string());
            answer
        },
        &mut out,
        &mut err,
    );
    Run {
        res,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
        asked,
    }
}

fn args(name: &str) -> AddArgs {
    AddArgs {
        name: name.into(),
        ..Default::default()
    }
}

fn list(w: &World) -> String {
    let mut out = Vec::new();
    enroll_cli::list(&w.cfg, true, &mut out, &mut Vec::new()).unwrap();
    String::from_utf8(out).unwrap()
}

fn store_bytes(w: &World) -> Vec<u8> {
    let mut b = std::fs::read(w.cfg.store_path()).unwrap();
    let wal = PathBuf::from(format!("{}-wal", w.cfg.store_path().display()));
    if let Ok(x) = std::fs::read(wal) {
        b.extend(x);
    }
    b
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|x| x == needle.as_bytes())
}

#[track_caller]
fn refused(r: &Run, needle: &str) {
    let e = format!("{:#}", r.res.as_ref().expect_err("expected a refusal"));
    assert!(e.contains(needle), "{e}");
    assert!(r.out.is_empty(), "no token on a refusal: {}", r.out);
}

// ---- --login / --gitlab-login --------------------------------------------

#[test]
fn login_resolution_confirms_and_stores_id_only() {
    let _log = log_sink::shared();
    for (name, a) in [
        (
            "jane",
            AddArgs {
                gitlab_login: Some("jdoe".into()),
                ..args("jane")
            },
        ),
        (
            "jane2",
            AddArgs {
                logins: vec!["gitlab=jdoe".into()],
                ..args("jane2")
            },
        ),
    ] {
        let w = world();
        let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
        let r = add(&w, &hosts, a, true);
        r.res.as_ref().unwrap();
        // One question, naming what the host says the account is.
        assert_eq!(r.asked.len(), 1, "{:?}", r.asked);
        assert_eq!(
            r.asked[0],
            format!(
                "host gitlab: account 17, a user account\n  login:        \"jdoe\"\n  display name: Jane Doe\nLink eval:{name} to it? [y/N] "
            )
        );
        assert_eq!(r.out.lines().count(), 1, "stdout is the token line only");
        // The login asked, then the id confirmed; nothing else.
        assert_eq!(
            hosts.requests("gitlab"),
            ["/api/v4/users?username=jdoe", "/api/v4/users/17"]
        );
        assert_eq!(hosts.misses(), 0);
        // The store holds the id, never the login or the display name.
        let l = list(&w);
        assert!(
            l.contains(&format!("eval:{name}")) && l.contains("gitlab=17"),
            "{l}"
        );
        assert!(
            !l.contains("unchecked") && !l.contains("link_unchecked"),
            "{l}"
        );
        let b = store_bytes(&w);
        assert!(!contains(&b, "jdoe") && !contains(&b, "Jane Doe"));
    }
}

#[test]
fn declined_or_failed_check_writes_nothing() {
    let _log = log_sink::shared();
    let w = world();
    let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
    let r = add(
        &w,
        &hosts,
        AddArgs {
            gitlab_login: Some("jdoe".into()),
            ..args("jane")
        },
        false,
    );
    refused(&r, "not confirmed: nothing was written");
    // A host error stops `add` too: never a fallback to unchecked.
    let mut t = ReplayTransport::new(GL);
    t.add(
        get("/api/v4/users/17"),
        json_resp(500, json!({"message": "boom"})),
    );
    let hosts = Hosts::new().with("gitlab", t);
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec!["gitlab=17".into()],
            ..args("jane")
        },
        true,
    );
    refused(&r, "the host check failed");
    assert!(r.asked.is_empty());
    assert!(!list(&w).contains("eval:jane"));
    // The name was not reserved: it can be enrolled once confirmed.
    let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec!["gitlab=17".into()],
            ..args("jane")
        },
        true,
    );
    r.res.unwrap();
}

#[test]
fn login_with_yes_requires_expect_id() {
    let _log = log_sink::shared();
    let w = world();
    let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
    let jdoe = |yes: bool, expect: Option<&str>| AddArgs {
        gitlab_login: Some("jdoe".into()),
        yes,
        expect_id: expect.map(String::from),
        ..args("jane")
    };
    // --yes without --expect-id: refused before the host is asked.
    let r = add(&w, &hosts, jdoe(true, None), true);
    refused(&r, "--expect-id");
    assert!(hosts.requests("gitlab").is_empty());
    // The login resolves to another id than expected: refused, nothing
    // written.
    let r = add(&w, &hosts, jdoe(true, Some("18")), true);
    refused(&r, "not the --expect-id 18");
    assert!(!list(&w).contains("eval:jane"));
    // The expected id: no question, and the host's answer still printed.
    let r = add(&w, &hosts, jdoe(true, Some("17")), false);
    r.res.as_ref().unwrap();
    assert!(r.asked.is_empty());
    assert!(
        r.err.contains(
            "host gitlab: account 17, a user account\n  login:        \"jdoe\"\n  display name: Jane Doe\nLink eval:jane to it? [y/N] (--yes)"
        ),
        "{}",
        r.err
    );
    assert!(list(&w).contains("gitlab=17"));
    // --expect-id names one id: --yes with two logins is refused.
    let r = add(
        &w,
        &hosts,
        AddArgs {
            logins: vec!["gitlab=jdoe".into(), "gt=jdoe".into()],
            yes: true,
            expect_id: Some("17".into()),
            ..args("two")
        },
        true,
    );
    refused(&r, "--yes takes one");
    // --expect-id without a login is refused.
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec!["gitlab=17".into()],
            expect_id: Some("17".into()),
            ..args("three")
        },
        true,
    );
    refused(&r, "--expect-id checks the id");
}

#[test]
fn no_host_check_is_loud() {
    let _log = log_sink::shared();
    let w = world();
    let hosts = Hosts::new();
    // A login always asks the host: never with --no-host-check.
    let r = add(
        &w,
        &hosts,
        AddArgs {
            gitlab_login: Some("jdoe".into()),
            no_host_check: true,
            ..args("jane")
        },
        true,
    );
    refused(&r, "cannot be combined with --no-host-check");
    // By id, unchecked: no transport is built, and it says so everywhere.
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec!["gitlab=17".into()],
            no_host_check: true,
            ..args("jane")
        },
        true,
    );
    r.res.unwrap();
    assert!(hosts.built.lock().unwrap().is_empty());
    assert!(r.asked.is_empty());
    assert!(
        r.err.contains(
            "warning: --no-host-check: host gitlab: account 17 is linked to eval:jane unchecked"
        ),
        "{}",
        r.err
    );
    let l = list(&w);
    assert!(
        l.contains("\tunchecked\t") && l.contains("link_unchecked"),
        "{l}"
    );
}

#[test]
fn kinds_without_a_check_refuse_and_name_the_flag() {
    let _log = log_sink::shared();
    let w = world();
    let hosts = Hosts::new();
    // Gerrit: no host check in this build. Refused before any transport.
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec!["ge=1000001".into()],
            ..args("jane")
        },
        true,
    );
    refused(&r, "--no-host-check");
    // Bitbucket Cloud has no login lookup: the refusal names the listing.
    let r = add(
        &w,
        &hosts,
        AddArgs {
            logins: vec!["bbc=jdoe".into()],
            ..args("jane")
        },
        true,
    );
    refused(&r, "principal lookup bbc --workspace");
    // --gitlab-login with two GitLab hosts is refused.
    let w2 = world_with(|t| {
        t.replace(
            "[[host]]\nid = \"ge\"\nkind = \"gerrit\"\nbase_url = \"https://gerrit.example.test\"\n",
            "[[host]]\nid = \"gl2\"\nkind = \"gitlab\"\nbase_url = \"https://gl2.example.test\"\n",
        )
    });
    let r = add(
        &w2,
        &hosts,
        AddArgs {
            gitlab_login: Some("jdoe".into()),
            ..args("jane")
        },
        true,
    );
    refused(&r, "exactly one GitLab host");
    assert!(hosts.built.lock().unwrap().is_empty());
}

#[test]
fn lookup_refuses_mismatched_login_and_noncanonical_id() {
    let _log = log_sink::shared();
    let w = world();
    // A login answered as another login (a hostile or confused host).
    let mut t = ReplayTransport::new(GL);
    t.add(
        get("/api/v4/users?username=jdoe"),
        json_resp(200, json!([gl_user(17, "jdoe2", "Jane Doe")])),
    );
    // An id that is not a GitLab user id.
    t.add(
        get("/api/v4/users?username=zero"),
        json_resp(200, json!([gl_user(0, "zero", "Z")])),
    );
    // Asked for 17, answered 18.
    t.add(
        get("/api/v4/users/17"),
        json_resp(200, gl_user(18, "jdoe", "Jane Doe")),
    );
    let hosts = Hosts::new().with("gitlab", t);
    let tf = hosts.tf();
    let e = |r: Result<()>| format!("{:#}", r.unwrap_err());
    let mut out = Vec::new();
    let m = e(enroll_cli::lookup_login(
        &w.cfg,
        "gitlab",
        "jdoe",
        &tf,
        &mut out,
        &mut Vec::new(),
    ));
    assert!(
        m.contains("asked for login \"jdoe\", the host answered login \"jdoe2\""),
        "{m}"
    );
    let m = e(enroll_cli::lookup_login(
        &w.cfg,
        "gitlab",
        "zero",
        &tf,
        &mut out,
        &mut Vec::new(),
    ));
    assert!(m.contains("not canonical"), "{m}");
    assert!(out.is_empty());
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec!["gitlab=17".into()],
            ..args("jane")
        },
        true,
    );
    refused(&r, "the host check failed");
    assert!(r.asked.is_empty(), "nothing shown for a refused answer");
    // `--login` goes through the same refusals as `lookup`.
    let r = add(
        &w,
        &hosts,
        AddArgs {
            gitlab_login: Some("jdoe".into()),
            ..args("jane")
        },
        true,
    );
    refused(&r, "answered login \"jdoe2\"");
    // A Bitbucket member listing with a non-canonical uuid is refused whole.
    let mut t = bbc_base();
    t.add(
        as_perms(&members_path(1)),
        json_resp(
            200,
            json!({"page": 1, "pagelen": 2, "size": 2, "values": [
                member("ok", "{f0000000-0000-4000-8000-000000000001}"),
                member("up", "{F0000000-0000-4000-8000-000000000002}")]}),
        ),
    );
    let hosts = Hosts::new().with("bbc", t);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let m = e(enroll_cli::lookup_members(
        &w.cfg,
        "bbc",
        "acme",
        None,
        &hosts.tf(),
        &mut out,
        &mut err,
    ));
    assert!(m.contains("not a canonical uuid"), "{m}");
    assert!(out.is_empty(), "no row of a refused listing is shown");
}

#[test]
fn lookup_output_is_escaped_and_bounded() {
    let _log = log_sink::shared();
    let w = world();
    let hostile = format!("\u{1b}[31mJane\nDoe\u{202e}{}", "x".repeat(200));
    let mut t = ReplayTransport::new(GL);
    t.add(
        get("/api/v4/users?username=jdoe"),
        json_resp(200, json!([gl_user(17, "jdoe", &hostile)])),
    );
    t.add(
        get("/api/v4/users/17"),
        json_resp(200, gl_user(17, "jdoe", &hostile)),
    );
    let hosts = Hosts::new().with("gitlab", t);
    let mut out = Vec::new();
    enroll_cli::lookup_login(
        &w.cfg,
        "gitlab",
        "jdoe",
        &hosts.tf(),
        &mut out,
        &mut Vec::new(),
    )
    .unwrap();
    let out = String::from_utf8(out).unwrap();
    assert_eq!(out.lines().count(), 2, "a header and one row: {out:?}");
    let fields: Vec<&str> = out.lines().nth(1).unwrap().split('\t').collect();
    assert_eq!(fields[..2], ["17", "jdoe"]);
    assert!(
        !out.contains('\u{1b}') && !out.contains('\u{202e}'),
        "{out:?}"
    );
    assert!(
        fields[2].contains("\\u{1b}") && fields[2].contains("\\n"),
        "{out:?}"
    );
    assert!(
        fields[2].ends_with('…') && fields[2].matches('x').count() < 64,
        "{out:?}"
    );
    // The confirmation line is escaped and bounded the same way.
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec!["gitlab=17".into()],
            ..args("jane")
        },
        false,
    );
    assert_eq!(r.asked.len(), 1);
    assert!(
        // The line structure is the code's own: four lines, whatever the
        // display name holds.
        !r.asked[0].contains('\u{1b}') && r.asked[0].lines().count() == 4,
        "{:?}",
        r.asked
    );
    // A display name cannot forge the login: its quotes are escaped, so
    // the line holds exactly one unescaped quoted string, the real login.
    let forged = "x) account 17 is \"jdoe\" (Jane Doe";
    let mut t = ReplayTransport::new(GL);
    t.add(
        get("/api/v4/users/17"),
        json_resp(200, gl_user(17, "mallory", forged)),
    );
    let hosts2 = Hosts::new().with("gitlab", t);
    let r = add(
        &w,
        &hosts2,
        AddArgs {
            links: vec!["gitlab=17".into()],
            ..args("jane")
        },
        false,
    );
    let q = &r.asked[0];
    let unescaped: Vec<usize> = q
        .char_indices()
        .filter(|(i, c)| *c == '"' && !q[..*i].ends_with('\\'))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(unescaped.len(), 2, "{q}");
    assert_eq!(&q[unescaped[0]..=unescaped[1]], "\"mallory\"", "{q}");
    // A login outside the charset never reaches the host.
    let mut out = Vec::new();
    let n = hosts.requests("gitlab").len();
    assert!(
        enroll_cli::lookup_login(
            &w.cfg,
            "gitlab",
            "../users/1",
            &hosts.tf(),
            &mut out,
            &mut Vec::new()
        )
        .is_err()
    );
    assert_eq!(hosts.requests("gitlab").len(), n);
}

// ---- Bitbucket Cloud ---------------------------------------------------------

/// The perms identity's workspace answer, as the scm stand records it.
fn bbc_base() -> ReplayTransport {
    let mut t = ReplayTransport::new(BBC);
    t.label_auth("Bearer perms-token", "perms");
    t.add(
        as_perms("/2.0/workspaces/acme"),
        json_resp(
            200,
            json!({"is_private": true, "name": "Acme", "slug": "acme", "type": "workspace", "uuid": WS_UUID}),
        ),
    );
    t
}

fn members_path(page: u64) -> String {
    format!(
        "/2.0/workspaces/{}/members?pagelen=2&page={page}",
        enc(WS_UUID)
    )
}

fn member(name: &str, uuid: &str) -> Value {
    json!({"type": "workspace_membership",
        "user": {"type": "user", "uuid": uuid, "nickname": name, "display_name": format!("{name} display")},
        "workspace": {"type": "workspace", "slug": "acme", "uuid": WS_UUID}})
}

fn uuid_n(n: usize) -> String {
    format!("{{f0000000-0000-4000-8000-{n:012}}}")
}

/// `n` members on pages of two, `jane` among them at `jane_at`.
fn bbc_members(n: usize, jane_at: usize) -> ReplayTransport {
    let mut t = bbc_base();
    let rows: Vec<Value> = (1..=n)
        .map(|i| member(if i == jane_at { "jane" } else { "m" }, &uuid_n(i)))
        .collect();
    let pages: Vec<&[Value]> = rows.chunks(2).collect();
    for (i, chunk) in pages.iter().enumerate() {
        let page = i as u64 + 1;
        let mut body = json!({"page": page, "pagelen": 2, "size": n, "values": chunk});
        if i + 1 < pages.len() {
            body["next"] = format!("{BBC}{}", members_path(page + 1)).into();
        }
        t.add(as_perms(&members_path(page)), json_resp(200, body));
    }
    t
}

#[test]
fn bbc_member_lookup_filters_caps_and_discloses() {
    let _log = log_sink::shared();
    let w = world();
    // Seven members: whole; the filter is a case-insensitive substring.
    let hosts = Hosts::new().with("bbc", bbc_members(7, 3));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    enroll_cli::lookup_members(
        &w.cfg,
        "bbc",
        "acme",
        Some("JAN"),
        &hosts.tf(),
        &mut out,
        &mut err,
    )
    .unwrap();
    let out = String::from_utf8(out).unwrap();
    assert_eq!(
        out,
        format!(
            "uuid\tnickname\tdisplay name\n{}\tjane\tjane display\n",
            uuid_n(3)
        )
    );
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    // The 50-row cap: unfiltered, the rows past it are counted, not shown.
    let w = world_with(|t| t.replace("page_len = 2", "page_len = 100"));
    let mut t = bbc_base();
    let rows: Vec<Value> = (1..=60).map(|i| member("m", &uuid_n(i))).collect();
    t.add(
        as_perms(&format!(
            "/2.0/workspaces/{}/members?pagelen=100&page=1",
            enc(WS_UUID)
        )),
        json_resp(
            200,
            json!({"page": 1, "pagelen": 100, "size": 60, "values": rows}),
        ),
    );
    let hosts = Hosts::new().with("bbc", t);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    enroll_cli::lookup_members(&w.cfg, "bbc", "acme", None, &hosts.tf(), &mut out, &mut err)
        .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap().lines().count(),
        51,
        "a header and 50 rows"
    );
    let err = String::from_utf8(err).unwrap();
    assert!(
        err.contains("10 more matching member(s) not shown"),
        "{err}"
    );
    // The page cap: a member past five pages is not seen, and that is said.
    let w = world();
    let hosts = Hosts::new().with("bbc", bbc_members(13, 12));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    enroll_cli::lookup_members(
        &w.cfg,
        "bbc",
        "acme",
        Some("jane"),
        &hosts.tf(),
        &mut out,
        &mut err,
    )
    .unwrap();
    assert!(out.is_empty());
    let err = String::from_utf8(err).unwrap();
    assert!(err.contains("no member matched"), "{err}");
    assert!(
        err.contains("the listing stopped after 5 pages (the workspace has 13 members)"),
        "{err}"
    );
    assert_eq!(
        hosts
            .requests("bbc")
            .iter()
            .filter(|p| p.contains("/members"))
            .count(),
        5
    );
    // Only a configured workspace is listed; another is refused unasked.
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let hosts = Hosts::new();
    assert!(
        enroll_cli::lookup_members(
            &w.cfg,
            "bbc",
            "other",
            None,
            &hosts.tf(),
            &mut out,
            &mut err
        )
        .is_err()
    );
    assert!(hosts.built.lock().unwrap().is_empty());
    // What the lookup logs: the host and the call count, nothing else.
    let f = host_check::members_log_fields("bbc", 6);
    let keys: Vec<&str> = f.iter().map(|(k, _)| *k).collect();
    assert_eq!(keys, ["host", "calls"]);
}

#[test]
fn bbc_add_confirms_by_uuid() {
    let _log = log_sink::shared();
    let w = world();
    let jane = uuid_n(3);
    let mut t = bbc_base();
    t.add(
        as_perms(&format!("/2.0/users/{}", enc(&jane))),
        json_resp(
            200,
            json!({"type": "user", "uuid": jane, "nickname": "jane", "display_name": "Jane Doe"}),
        ),
    );
    let hosts = Hosts::new().with("bbc", t);
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec![format!("bbc={jane}")],
            ..args("jane")
        },
        true,
    );
    r.res.as_ref().unwrap();
    assert_eq!(
        r.asked,
        [format!(
            "host bbc: account {jane}, a user account\n  login:        \"jane\"\n  display name: Jane Doe\nLink eval:jane to it? [y/N] "
        )]
    );
    assert_eq!(hosts.misses(), 0);
    assert!(list(&w).contains(&format!("bbc={jane}")));
}

#[test]
fn gitea_add_by_login_confirms_through_search() {
    let _log = log_sink::shared();
    let w = world();
    let mut t = ReplayTransport::new(GT);
    t.add(
        get("/api/v1/users/jdoe"),
        json_resp(
            200,
            json!({"id": 7, "login": "jdoe", "full_name": "Jane Doe"}),
        ),
    );
    t.add(
        get("/api/v1/users/search?uid=7"),
        json_resp(
            200,
            json!({"ok": true, "data": [{"id": 7, "login": "jdoe", "full_name": "Jane Doe"}]}),
        ),
    );
    let hosts = Hosts::new().with("gt", t);
    let r = add(
        &w,
        &hosts,
        AddArgs {
            logins: vec!["gt=jdoe".into()],
            ..args("jane")
        },
        true,
    );
    r.res.as_ref().unwrap();
    assert_eq!(
        r.asked,
        [
            "host gt: account 7, a user account\n  login:        \"jdoe\"\n  display name: Jane Doe\nLink eval:jane to it? [y/N] "
        ]
    );
    assert!(list(&w).contains("gt=7"));
    // Gitea's team access comes from its user round only.
    assert!(
        r.err
            .contains("first user round on each linked host (about 15 min)"),
        "{}",
        r.err
    );
}

// ---- R124 operator UX (journey and slice-2 review findings) --------------

/// A3: the note after `add` names what members actually see until their
/// first user round (`perm_stale`, "permissions not yet probed for this
/// principal"), not a "link pending" text no answer carries.
#[test]
fn add_note_names_what_members_see_until_the_first_user_round() {
    let _log = log_sink::shared();
    let w = world();
    let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
    let r = add(
        &w,
        &hosts,
        AddArgs {
            gitlab_login: Some("jdoe".into()),
            ..args("jane")
        },
        true,
    );
    r.res.as_ref().unwrap();
    assert!(
        r.err
            .contains("permissions not yet probed for this principal")
            && r.err.contains("perm_stale"),
        "{}",
        r.err
    );
    assert!(!r.err.contains("link pending"), "{}", r.err);
    // GitLab probes an enrolled account (its link is written with the
    // enrolment) at the sync loop's next tick, not at the next user round.
    assert!(r.err.contains("next tick"), "{}", r.err);
    assert!(!r.err.contains("first user round"), "{}", r.err);
}

/// Bitbucket Cloud: an account with no delegated token is probed at the
/// next tick (the tick writes its token-less snapshot); one with a token
/// waits for its first user round, which reads the token's listing.
#[test]
fn add_note_for_bitbucket_cloud_depends_on_the_delegated_token() {
    let _log = log_sink::shared();
    let acct = "{b0000000-0000-4000-8000-0000000000b1}";
    let with_token = world_with(|t| {
        let end = t.find("perms.token").unwrap();
        let start = t[..end].rfind("file:").unwrap();
        let secret = format!("{}perms.token", &t[start..end]);
        let at = t.find("[[host]]\nid = \"gt\"").unwrap();
        format!(
            "{}[[host.bbc.user_token]]\naccount = \"{acct}\"\nsecret = \"{secret}\"\n\n{}",
            &t[..at],
            &t[at..]
        )
    });
    let note = |w: &World| {
        let hosts = Hosts::new();
        let r = add(
            w,
            &hosts,
            AddArgs {
                links: vec![format!("bbc={acct}")],
                no_host_check: true,
                ..args("jane")
            },
            true,
        );
        r.res.as_ref().unwrap();
        r.err
    };
    let err = note(&world());
    assert!(err.contains("next tick"), "{err}");
    assert!(!err.contains("first user round"), "{err}");
    let err = note(&with_token);
    assert!(err.contains("first user round"), "{err}");
    assert!(!err.contains("next tick"), "{err}");
}

/// A Bitbucket Cloud host with no perms identity runs no permission round
/// and is never probed, so the note must not promise a tick.
#[test]
fn add_note_for_bitbucket_cloud_without_a_perms_identity_promises_no_probe() {
    let _log = log_sink::shared();
    let acct = "{b0000000-0000-4000-8000-0000000000b1}";
    let mut w = world();
    for h in w.cfg.hosts.iter_mut().filter(|h| h.id == "bbc") {
        h.sync_identity = None;
    }
    let hosts = Hosts::new();
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec![format!("bbc={acct}")],
            no_host_check: true,
            ..args("jane")
        },
        true,
    );
    r.res.as_ref().unwrap();
    assert!(r.err.contains("no perms identity"), "{}", r.err);
    assert!(r.err.contains("no permission round"), "{}", r.err);
    assert!(!r.err.contains("next tick"), "{}", r.err);
    assert!(!r.err.contains("first user round"), "{}", r.err);
}

/// A9 and slice-2 N2: everything that can be checked locally is checked
/// before the host is asked or the operator is: a bad or past `--until`, a
/// bad or reused name, a key id that differs from the store's.
#[test]
fn local_checks_run_before_the_host_is_asked() {
    let _log = log_sink::shared();
    let login = |name: &str| AddArgs {
        gitlab_login: Some("jdoe".into()),
        ..args(name)
    };
    let cases: Vec<(AddArgs, &str)> = vec![
        (
            AddArgs {
                until: Some("2026-13-45".into()),
                ..login("jane")
            },
            "--until",
        ),
        (
            AddArgs {
                until: Some("2020-01-01".into()),
                ..login("jane")
            },
            "already past",
        ),
        (login("Bad Name"), "must match"),
        (login("taken"), "never reused"),
    ];
    let w = world();
    let quiet = Hosts::new().with("gitlab", ReplayTransport::new(GL));
    // `taken` was enrolled before (by id, unchecked: no host asked).
    add(
        &w,
        &quiet,
        AddArgs {
            links: vec!["gitlab=99".into()],
            no_host_check: true,
            ..args("taken")
        },
        true,
    )
    .res
    .unwrap();
    for (a, want) in cases {
        let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
        let r = add(&w, &hosts, a.clone(), true);
        refused(&r, want);
        assert!(hosts.requests("gitlab").is_empty(), "{want}: host asked");
        assert!(r.asked.is_empty(), "{want}: operator asked");
    }
    // Another enrollment key than the store's: refused before the host.
    private(&w._d.path().join("enroll.key"), &[6u8; 32]);
    let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
    let r = add(&w, &hosts, login("jane"), true);
    refused(&r, "key id differs");
    assert!(hosts.requests("gitlab").is_empty(), "key: host asked");
    assert!(r.asked.is_empty(), "key: operator asked");

    // Review round 1 L3: no store yet (the daemon never started).
    let w = world();
    std::fs::remove_file(w.cfg.store_path()).unwrap();
    let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
    let r = add(&w, &hosts, login("jane"), true);
    refused(&r, "no store at");
    assert!(hosts.requests("gitlab").is_empty(), "store: host asked");
    assert!(r.asked.is_empty(), "store: operator asked");
    assert!(!w.cfg.store_path().exists(), "store: nothing created");

    // Review round 1 L3: the member bundle's certificate cannot be read
    // (not a certificate, or gone).
    for gone in [false, true] {
        let pki = tempfile::tempdir().unwrap();
        let cert = pki.path().join("tls.crt");
        let c =
            lanternfish_daemon::selfcert::generate("lf.example.test", UnixMillis::now().0 / 1000)
                .unwrap();
        private(&cert, c.cert_pem.as_bytes());
        private(&pki.path().join("tls.key"), c.key_pem.as_bytes());
        let w = world_with(|t| {
            t.replace(
                "[serve]\nlisten = \"127.0.0.1:0\"\n",
                &format!(
                    "[serve]\nlisten = \"127.0.0.1:0\"\ntransport = \"tls\"\n\
                     [serve.tls]\ncert_file = \"{}\"\nkey_file = \"{}\"\n\
                     [serve.ui]\nenabled = true\npublic_url = \"https://lf.example.test:8443\"\n",
                    cert.display(),
                    pki.path().join("tls.key").display()
                ),
            )
        });
        if gone {
            std::fs::remove_file(&cert).unwrap();
        } else {
            private(&cert, b"not a certificate\n");
        }
        let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
        let r = add(&w, &hosts, login("jane"), true);
        refused(&r, "serve.tls.cert_file");
        assert!(
            hosts.requests("gitlab").is_empty(),
            "cert {gone}: host asked"
        );
        assert!(r.asked.is_empty(), "cert {gone}: operator asked");
        assert!(!list(&w).contains("eval:jane"), "cert {gone}: written");
    }
}

/// P5: an unknown host names the hosts the config has.
#[test]
fn unknown_host_names_the_configured_hosts() {
    let _log = log_sink::shared();
    let w = world();
    let hosts = Hosts::new();
    let mut out = Vec::new();
    let e = format!(
        "{:#}",
        enroll_cli::lookup_login(
            &w.cfg,
            "gitlub",
            "jdoe",
            &hosts.tf(),
            &mut out,
            &mut Vec::new()
        )
        .unwrap_err()
    );
    assert!(e.contains("gitlab, bbc, gt, ge"), "{e}");
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec!["gitlub=17".into()],
            ..args("jane")
        },
        true,
    );
    refused(&r, "gitlab, bbc, gt, ge");
}

/// A transport that fails below HTTP with a fixed error.
#[derive(Debug)]
struct Failing(String);

impl Transport for Failing {
    fn origin(&self) -> &str {
        GL
    }
    fn send<'a>(
        &'a self,
        _req: lanternfish_scm::http::Request,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Response, lanternfish_scm::http::TransportError>,
                > + Send
                + 'a,
        >,
    > {
        let e = lanternfish_scm::http::TransportError::Connection(self.0.clone());
        Box::pin(async move { Err(e) })
    }
}

/// P10: a failed host check names its cause class (DNS, TLS, connect,
/// timeout, a 5xx, a refused identity), never the host's body text.
#[test]
fn host_check_failure_names_the_cause_class() {
    let _log = log_sink::shared();
    let w = world();
    for (detail, want) in [
        ("host not found", "DNS"),
        ("rustls: invalid peer certificate: UnknownIssuer", "TLS"),
        ("connection failed", "connect"),
        ("io: Connection reset by peer (os error 104)", "connect"),
        ("timeout: global", "timed out"),
    ] {
        let t: Arc<dyn Transport> = Arc::new(Failing(detail.into()));
        let tf = move |_: &HostConfig| -> Result<Arc<dyn Transport>> { Ok(t.clone()) };
        let e = format!(
            "{:#}",
            host_check::check_id(&w.cfg, "gitlab", "17", &tf).unwrap_err()
        );
        assert!(e.contains(want), "{detail}: {e}");
        assert!(
            !e.contains(detail),
            "{detail}: the detail is not echoed: {e}"
        );
    }
    // Review round 1 L5: status 0 is the transport's own failure (no HTTP
    // answer), not a timeout; 408 is the host's timeout.
    for (code, want) in [
        (503, "5xx"),
        (401, "refused the sync identity"),
        (0, "connect: no connection"),
        (408, "timed out"),
    ] {
        let mut t = ReplayTransport::new(GL);
        t.add(
            get("/api/v4/users/17"),
            Response {
                status: code,
                headers: vec![],
                body: b"<html>HOST-BODY-TEXT</html>".to_vec(),
            },
        );
        let hosts = Hosts::new().with("gitlab", t);
        let e = format!(
            "{:#}",
            host_check::check_id(&w.cfg, "gitlab", "17", &hosts.tf()).unwrap_err()
        );
        assert!(e.contains(want), "{code}: {e}");
        assert!(!e.contains("HOST-BODY-TEXT"), "{code}: {e}");
    }
}

/// The modifier-letter and quote-like ranges the confirmation line escapes
/// even when Rust calls them alphanumeric (review round 1 M1).
fn quote_like(c: char) -> bool {
    matches!(c as u32, 0x02b0..=0x02ff | 0xa700..=0xa71f | 0xa788..=0xa78c)
}

/// Slice-2 review L1: Unicode quotation marks in a host display name
/// cannot imitate a quoted login in the confirmation line; they are shown
/// escaped. Letters outside ASCII stay readable.
#[test]
fn unicode_quotes_in_a_display_name_cannot_forge_a_login() {
    let _log = log_sink::shared();
    let w = world();
    for forged in [
        "x) account 17 is \u{201c}jdoe\u{201d} (Jane",
        "x) account 17 is \u{ff02}jdoe\u{ff02} (Jane",
        "x) account 17 is \u{2033}jdoe\u{2033} (Jane",
        "x) account 17 is \u{ab}jdoe\u{bb} (Jane",
        "x) account 17 is \u{201e}jdoe\u{201f} (Jane",
        // Review round 1 M1: modifier letters that look like quotes are
        // alphanumeric for Rust, yet must be escaped too.
        "x) account 17 is \u{2ba}jdoe\u{2ba} (Jane",
        "x) account 17 is \u{2ee}jdoe\u{2ee} (Jane",
        "x) account 17 is \u{2bb}jdoe\u{2bc} (Jane",
        "x) account 17 is \u{a78c}jdoe\u{a78b} (Jane",
        "x) account 17 is \u{a700}jdoe\u{a71f} (Jane",
        "x)\n  login: \u{2ba}jdoe\u{2ba}",
    ] {
        let mut t = ReplayTransport::new(GL);
        t.add(
            get("/api/v4/users/17"),
            json_resp(200, gl_user(17, "mallory", forged)),
        );
        let hosts = Hosts::new().with("gitlab", t);
        let r = add(
            &w,
            &hosts,
            AddArgs {
                links: vec!["gitlab=17".into()],
                ..args("jane")
            },
            false,
        );
        let q = &r.asked[0];
        assert!(
            q.chars()
                .all(|c| (c.is_ascii() || c.is_alphanumeric()) && !quote_like(c)),
            "no raw quote-like character: {q}"
        );
        assert!(q.contains("\"mallory\""), "{q}");
        assert_eq!(q.matches('"').count(), 2, "{q}");
        // The login has its own labelled line, before the display name,
        // and it is the only line so labelled: imitated quotes in the
        // display name cannot move it.
        let logins: Vec<&str> = q
            .lines()
            .filter(|l| l.trim_start().starts_with("login:"))
            .collect();
        assert_eq!(logins, ["  login:        \"mallory\""], "{q}");
    }
    let mut t = ReplayTransport::new(GL);
    t.add(
        get("/api/v4/users/17"),
        json_resp(200, gl_user(17, "jdoe", "José Müller 李")),
    );
    let hosts = Hosts::new().with("gitlab", t);
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec!["gitlab=17".into()],
            ..args("jane")
        },
        false,
    );
    assert!(
        r.asked[0].contains("\n  display name: José Müller 李\n"),
        "{}",
        r.asked[0]
    );
}

/// Slice-2 review L2: a Gitea 403 on a login lookup says the host refused,
/// not that there is no such account.
#[test]
fn gitea_403_on_a_login_lookup_reads_as_refused() {
    let _log = log_sink::shared();
    let w = world();
    let mut t = ReplayTransport::new(GT);
    t.add(
        get("/api/v1/users/jdoe"),
        Response {
            status: 403,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    );
    let hosts = Hosts::new().with("gt", t);
    let e = format!(
        "{:#}",
        enroll_cli::lookup_login(
            &w.cfg,
            "gt",
            "jdoe",
            &hosts.tf(),
            &mut Vec::new(),
            &mut Vec::new()
        )
        .unwrap_err()
    );
    assert!(e.contains("refused"), "{e}");
    assert!(!e.contains("no account") && !e.contains("not found"), "{e}");
}

/// Slice-2 review L5: the `host_lookup` event as emitted (not only its
/// field builder) carries the host, and for a member listing the call
/// count, and nothing else: no login, id or name.
#[test]
fn host_lookup_event_carries_the_host_only() {
    let _log = log_sink::alone();
    let w = world();
    let hosts = Hosts::new()
        .with("gitlab", gitlab_jdoe())
        .with("bbc", bbc_members(3, 2));
    lanternfish_daemon::log::hold();
    enroll_cli::lookup_login(
        &w.cfg,
        "gitlab",
        "jdoe",
        &hosts.tf(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap();
    enroll_cli::lookup_members(
        &w.cfg,
        "bbc",
        "acme",
        Some("jane"),
        &hosts.tf(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap();
    let held = lanternfish_daemon::log::take_held();
    assert_eq!(held.len(), 2, "{held:?}");
    for (line, extra) in held.iter().zip([None, Some("calls")]) {
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["event"], "host_lookup", "{line}");
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort();
        let mut want = vec!["event", "host", "level", "role", "ts", "ts_ms"];
        want.extend(extra);
        want.sort();
        assert_eq!(keys, want, "{line}");
        for secret in ["jdoe", "Jane", "17", "jane", "acme", WS_UUID] {
            assert!(!line.contains(&format!("\"{secret}")), "{secret} in {line}");
        }
    }
}

/// Slice-2 review L6: no sync token reaches `add`'s or `lookup`'s output,
/// their errors, the log or the store, on success or failure.
#[test]
fn no_sync_token_in_output_errors_log_or_store() {
    let _log = log_sink::alone();
    let w = world();
    let secrets = ["glpat-fixture-token-value", "perms-token", "gitea-token"];
    let mut seen = String::new();
    lanternfish_daemon::log::hold();
    // Success: a login add and a lookup.
    let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
    let r = add(
        &w,
        &hosts,
        AddArgs {
            gitlab_login: Some("jdoe".into()),
            ..args("jane")
        },
        true,
    );
    r.res.as_ref().unwrap();
    seen.push_str(&format!("{}{}{:?}", r.out, r.err, r.asked));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    enroll_cli::lookup_login(&w.cfg, "gitlab", "jdoe", &hosts.tf(), &mut out, &mut err).unwrap();
    seen.push_str(&String::from_utf8_lossy(&out));
    seen.push_str(&String::from_utf8_lossy(&err));
    // Failures: refused identities on each kind, and a 5xx.
    let mut gl = ReplayTransport::new(GL);
    gl.add(
        get("/api/v4/users?username=jdoe"),
        Response {
            status: 401,
            headers: vec![],
            body: b"{\"message\":\"401 Unauthorized\"}".to_vec(),
        },
    );
    gl.add(
        get("/api/v4/users/17"),
        Response {
            status: 503,
            headers: vec![],
            body: vec![],
        },
    );
    let mut gt = ReplayTransport::new(GT);
    gt.add(
        get("/api/v1/users/jdoe"),
        Response {
            status: 401,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    );
    let hosts = Hosts::new()
        .with("gitlab", gl)
        .with("gt", gt)
        .with("bbc", bbc_base());
    for (host, login) in [("gitlab", "jdoe"), ("gt", "jdoe")] {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let e = enroll_cli::lookup_login(&w.cfg, host, login, &hosts.tf(), &mut out, &mut err)
            .unwrap_err();
        seen.push_str(&format!("{e:#}{e:?}"));
        seen.push_str(&String::from_utf8_lossy(&out));
        seen.push_str(&String::from_utf8_lossy(&err));
    }
    for a in [
        AddArgs {
            links: vec!["gitlab=17".into()],
            ..args("bob")
        },
        AddArgs {
            links: vec![format!("bbc={}", uuid_n(9))],
            ..args("bob")
        },
    ] {
        let r = add(&w, &hosts, a, true);
        let e = r.res.unwrap_err();
        seen.push_str(&format!("{e:#}{e:?}{}{}", r.out, r.err));
    }
    let (mut out, mut err) = (Vec::new(), Vec::new());
    if let Err(e) =
        enroll_cli::lookup_members(&w.cfg, "bbc", "acme", None, &hosts.tf(), &mut out, &mut err)
    {
        seen.push_str(&format!("{e:#}{e:?}"));
    }
    seen.push_str(&String::from_utf8_lossy(&out));
    seen.push_str(&String::from_utf8_lossy(&err));
    for l in lanternfish_daemon::log::take_held() {
        seen.push_str(&l);
    }
    let store = store_bytes(&w);
    for s in secrets {
        assert!(!seen.contains(s), "{s} in output, errors or log");
        assert!(!contains(&store, s), "{s} in the store");
    }
    assert!(!seen.is_empty());
}

/// Slice-2 review L7: the by-id confirmation of a resolved login must
/// answer the same login; a host that answers another one is refused and
/// nothing is asked or written.
#[test]
fn confirmation_fetch_rechecks_the_login() {
    let _log = log_sink::shared();
    let w = world();
    let mut t = ReplayTransport::new(GL);
    t.add(
        get("/api/v4/users?username=jdoe"),
        json_resp(200, json!([gl_user(17, "jdoe", "Jane Doe")])),
    );
    t.add(
        get("/api/v4/users/17"),
        json_resp(200, gl_user(17, "mallory", "Jane Doe")),
    );
    let hosts = Hosts::new().with("gitlab", t);
    let before = list(&w);
    let r = add(
        &w,
        &hosts,
        AddArgs {
            gitlab_login: Some("jdoe".into()),
            ..args("jane")
        },
        true,
    );
    refused(&r, "login");
    assert!(r.asked.is_empty(), "{:?}", r.asked);
    assert_eq!(list(&w), before);
}

/// Slice-2 review N3: the confirmation line shows the account type, and an
/// organisation, a team or a bot account is refused.
#[test]
fn account_type_is_shown_and_organisations_and_bots_are_refused() {
    let _log = log_sink::shared();
    let w = world();
    let hosts = Hosts::new().with("gitlab", gitlab_jdoe());
    let r = add(
        &w,
        &hosts,
        AddArgs {
            links: vec!["gitlab=17".into()],
            ..args("jane")
        },
        false,
    );
    assert!(r.asked[0].contains("a user account"), "{:?}", r.asked);
    let mut bot = gl_user(18, "project_7_bot", "Bot");
    bot["bot"] = json!(true);
    let mut t = ReplayTransport::new(GL);
    t.add(get("/api/v4/users/18"), json_resp(200, bot));
    let team = uuid_n(4);
    let mut b = bbc_base();
    b.add(
        as_perms(&format!("/2.0/users/{}", enc(&team))),
        json_resp(
            200,
            json!({"type": "team", "uuid": team, "nickname": "acme", "display_name": "Acme"}),
        ),
    );
    let hosts = Hosts::new().with("gitlab", t).with("bbc", b);
    for (link, want) in [
        ("gitlab=18".to_string(), "a bot account"),
        (format!("bbc={team}"), "an organisation"),
    ] {
        let r = add(
            &w,
            &hosts,
            AddArgs {
                links: vec![link.clone()],
                ..args("bob")
            },
            true,
        );
        refused(&r, want);
        assert!(r.asked.is_empty(), "{link}: {:?}", r.asked);
    }
}

/// Slice-2 review N4: when the listing's `size` says more members than
/// were read, stderr says so.
#[test]
fn bbc_listing_notes_when_size_exceeds_rows_read() {
    let _log = log_sink::shared();
    let w = world();
    let mut t = bbc_base();
    t.add(
        as_perms(&members_path(1)),
        json_resp(
            200,
            json!({"page": 1, "pagelen": 2, "size": 9, "values": [
                member("a", &uuid_n(1)), member("b", &uuid_n(2))]}),
        ),
    );
    let hosts = Hosts::new().with("bbc", t);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    enroll_cli::lookup_members(&w.cfg, "bbc", "acme", None, &hosts.tf(), &mut out, &mut err)
        .unwrap();
    let err = String::from_utf8(err).unwrap();
    assert!(
        err.contains("9 members") && err.contains("2 were read"),
        "{err}"
    );
}

/// P4: `lookup` prints a header over its rows, and says how to link.
#[test]
fn lookup_prints_a_header_and_the_next_step() {
    let _log = log_sink::shared();
    let w = world();
    let hosts = Hosts::new()
        .with("gitlab", gitlab_jdoe())
        .with("bbc", bbc_members(3, 2));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    enroll_cli::lookup_login(&w.cfg, "gitlab", "jdoe", &hosts.tf(), &mut out, &mut err).unwrap();
    let (out, err) = (
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    );
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines,
        ["id\tlogin\tdisplay name", "17\tjdoe\tJane Doe"],
        "{out}"
    );
    assert!(err.contains("--link gitlab=17"), "{err}");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    enroll_cli::lookup_members(&w.cfg, "bbc", "acme", None, &hosts.tf(), &mut out, &mut err)
        .unwrap();
    let out = String::from_utf8(out).unwrap();
    assert_eq!(
        out.lines().next(),
        Some("uuid\tnickname\tdisplay name"),
        "{out}"
    );
    assert_eq!(out.lines().count(), 4, "{out}");
}

/// P2: a declined or unanswered question ends its own line, so the error
/// that follows starts on a new one.
#[test]
fn an_unanswered_question_ends_its_line() {
    let _log = log_sink::shared();
    let q = "Link eval:jane to it? [y/N] ";
    for (input, answer, err_want) in [
        ("", false, format!("{q}\n")),
        ("n\n", false, q.to_string()),
        ("y\n", true, q.to_string()),
        ("yes", true, format!("{q}\n")),
    ] {
        let mut err = Vec::new();
        let got = enroll_cli::ask_from(q, &mut input.as_bytes(), &mut err);
        assert_eq!(got, answer, "{input:?}");
        assert_eq!(String::from_utf8(err).unwrap(), err_want, "{input:?}");
    }
}

/// A5: `extend` to a date earlier than a principal's expiry is refused
/// without `--shorten`, which then shortens (a past date ends the access).
#[test]
fn extend_shortens_only_when_asked() {
    let _log = log_sink::shared();
    let w = world();
    let quiet = Hosts::new().with("gitlab", ReplayTransport::new(GL));
    add(
        &w,
        &quiet,
        AddArgs {
            links: vec!["gitlab=17".into()],
            no_host_check: true,
            ..args("jane")
        },
        true,
    )
    .res
    .unwrap();
    let soon = lanternfish_daemon::config::ms_date(UnixMillis::now().0 + 2 * DAY);
    let mut err = Vec::new();
    let e = format!(
        "{:#}",
        enroll_cli::extend(&w.cfg, Some("jane"), &soon, false, &mut err).unwrap_err()
    );
    assert!(e.contains("--shorten"), "{e}");
    assert!(list(&w).contains("\tactive"), "{}", list(&w));
    let mut err = Vec::new();
    enroll_cli::extend(&w.cfg, Some("jane"), &soon, true, &mut err).unwrap();
    let err = String::from_utf8(err).unwrap();
    assert!(err.contains("shortened"), "{err}");
    assert!(list(&w).contains("\texpiring"), "{}", list(&w));
    let past = lanternfish_daemon::config::ms_date(UnixMillis::now().0 - 2 * DAY);
    enroll_cli::extend(&w.cfg, Some("jane"), &past, true, &mut Vec::new()).unwrap();
    assert!(list(&w).contains("\texpired"), "{}", list(&w));
}

/// Review round 1 L4: a refused shortening names its real cause. A later
/// `--until` capped by `trial_ends` (moved earlier since the token was
/// issued) is not "--until would shorten": the message names `trial_ends`,
/// the date typed and the capped date. A shortening by `--until` itself
/// names the date typed.
#[test]
fn extend_refusal_names_the_cap_that_shortens() {
    let _log = log_sink::shared();
    let w = world();
    let quiet = Hosts::new().with("gitlab", ReplayTransport::new(GL));
    add(
        &w,
        &quiet,
        AddArgs {
            links: vec!["gitlab=17".into()],
            no_host_check: true,
            ..args("jane")
        },
        true,
    )
    .res
    .unwrap();
    let date = |days: i64| lanternfish_daemon::config::ms_date(UnixMillis::now().0 + days * DAY);
    // --until itself is earlier.
    let e = format!(
        "{:#}",
        enroll_cli::extend(&w.cfg, Some("jane"), &date(2), false, &mut Vec::new()).unwrap_err()
    );
    assert!(
        e.contains(&format!("--until {} would shorten", date(2))),
        "{e}"
    );
    assert!(!e.contains("trial_ends"), "{e}");
    // trial_ends, moved earlier, caps a later --until.
    let mut cfg = w.cfg.clone();
    cfg.auth.trial_ends = Some(date(10));
    let e = format!(
        "{:#}",
        enroll_cli::extend(&cfg, Some("jane"), &date(60), false, &mut Vec::new()).unwrap_err()
    );
    assert!(
        e.contains(&format!("--until {}", date(60)))
            && e.contains(&format!("capped at {}", date(10)))
            && e.contains("trial_ends"),
        "{e}"
    );
    assert!(!e.contains("would shorten its access, so"), "{e}");
    assert!(e.contains("--shorten"), "{e}");
    assert!(list(&w).contains("\tactive"), "{}", list(&w));
}

/// §3.1 with a fake clock: the trial warning and each principal's
/// `expiring` warning start at three days left, and `trial_ending` is
/// logged once a day from then.
#[test]
fn expiry_warnings_and_trial_ending_follow_the_clock() {
    let _log = log_sink::shared();
    let w = world();
    let quiet = Hosts::new().with("gitlab", ReplayTransport::new(GL));
    add(
        &w,
        &quiet,
        AddArgs {
            links: vec!["gitlab=17".into()],
            no_host_check: true,
            until: Some(lanternfish_daemon::config::ms_date(
                UnixMillis::now().0 + 10 * DAY,
            )),
            ..args("jane")
        },
        true,
    )
    .res
    .unwrap();
    let rows = Store::open_read_only(&w.cfg.store_path())
        .unwrap()
        .enrolled()
        .unwrap();
    let exp = rows[0].0.expires_at;
    let trial = w.cfg.trial_ends_ms().unwrap();
    let warn = |now: i64| {
        let mut err = Vec::new();
        enroll_cli::warn_expiring(&w.cfg, &rows, &mut err, now);
        String::from_utf8(err).unwrap()
    };
    assert_eq!(warn(exp - 5 * DAY), "");
    let near = warn(exp - 2 * DAY);
    assert!(near.contains("warning: eval:jane expires"), "{near}");
    assert!(!near.contains("trial ends"), "{near}");
    let end = warn(trial - DAY);
    assert!(end.contains("warning: the trial ends"), "{end}");
    let tick = lanternfish_daemon::run::trial_tick;
    assert!(tick(trial, trial - 4 * DAY, None).is_none());
    let f = tick(trial, trial - 2 * DAY, None).expect("due at 2 days left");
    assert_eq!(f[1], ("expired", json!(false)));
    assert!(tick(trial, trial - DAY, Some(trial - 2 * DAY + 1)).is_none());
    assert!(tick(trial, trial - DAY, Some(trial - 2 * DAY)).is_some());
    let f = tick(trial, trial + 1, Some(trial - DAY)).expect("past the end");
    assert_eq!(f[1], ("expired", json!(true)));
}

/// R133 (R131 design review L1): the `add` note quotes the very hint the
/// answers carry (one shared constant), and on Azure DevOps the wait it
/// states is the repo sweep interval, not the user interval (an ADO
/// account's access is the repo sweep's).
#[test]
fn add_note_quotes_the_shared_hint_and_the_repo_interval_on_ado() {
    let _log = log_sink::shared();
    let w = world_with(|t| {
        // Reuse the Gitea token file as the ADO sync secret.
        let tok = t
            .lines()
            .find_map(|l| l.split('"').find(|x| x.ends_with("gt.token")))
            .unwrap()
            .to_string();
        format!(
            r#"{t}
[perms]
repo_sweep_interval_s = 1200
user_sync_interval_s = 3600

[[host]]
id = "ado"
kind = "ado_services"
base_url = "https://dev.azure.com/contoso-eng"
sync_identity = {{ cred_kind = "pat", secret = "{tok}" }}
"#
        )
    });
    let mut st = Store::open(&w.cfg.store_path()).unwrap();
    st.upsert_host(
        &HostRecord {
            id: HostId::new("ado").unwrap(),
            base_url: "https://dev.azure.com/contoso-eng".into(),
            caps: HostCaps::defaults(HostKind::AdoServices),
            guard_mode: GuardMode::FailClosed,
        },
        UnixMillis(1),
    )
    .unwrap();
    drop(st);
    let r = add(
        &w,
        &Hosts::new(),
        AddArgs {
            links: vec!["ado=0a1b2c3d-0000-4000-8000-000000000001".into()],
            no_host_check: true,
            ..args("jane")
        },
        true,
    );
    r.res.as_ref().unwrap();
    assert!(
        r.err.contains(lanternfish_daemon::visibility::NOT_PROBED),
        "{}",
        r.err
    );
    assert!(r.err.contains("about 20 min"), "{}", r.err);
    assert!(!r.err.contains("about 60 min"), "{}", r.err);
}

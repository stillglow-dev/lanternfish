//! The importer's pure core (design `sb-import.md` §14, slice 1): test-plan
//! items 1–9 and the core half of 10–11, asserted on the `Plan` (classes,
//! false negatives, hosts, policies), plus the in-memory validity check of
//! every item-16 fixture against `Config::validate`.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use lanternfish_daemon::config::Config;
use lanternfish_daemon::sbimport::{
    self, Answers, Class, ConnStatus, ErrorKind, ImportError, Opts, Plan, read,
};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::cred::SecretRef;
use lanternfish_scm::model::{
    DropReason, HostId, HostRepoId, Oid, RefTip, RepoKey, RepoMeta, UnixMillis, Visibility,
};
use lanternfish_scm::policy::{EvalInput, Glob, PolicySet};

// ---- helpers ----------------------------------------------------------------

const SECRETS: &str = "/etc/lanternfish/secrets";
/// A backslash, so JSON escapes are built at run time (never written
/// literally in this file).
const BS: char = '\\';

fn fixture(name: &str) -> Vec<u8> {
    let p = PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/sourcebot"
    ))
    .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn opts() -> Opts {
    Opts::new(SECRETS)
}

fn run(input: &[u8], a: &Answers) -> Plan {
    sbimport::plan(input, a, &opts()).unwrap_or_else(|e| panic!("{e}"))
}

fn run_str(input: &str, a: &Answers) -> Plan {
    run(input.as_bytes(), a)
}

fn err(input: &[u8]) -> ImportError {
    match sbimport::plan(input, &Answers::default(), &opts()) {
        Ok(_) => panic!("expected an error"),
        Err(e) => e,
    }
}

/// Answers that accept the wider listing for every named connection.
fn wide(conns: &[(&str, &str)]) -> Answers {
    let mut a = Answers::default();
    for (t, n) in conns {
        a.conn(t, n).accept_wider_listing = true;
    }
    a
}

fn status(p: &Plan, label: &str) -> ConnStatus {
    p.conns
        .iter()
        .find(|c| c.label == label)
        .unwrap_or_else(|| panic!("no connection {label}"))
        .status
}

fn has(p: &Plan, label: &str, class: Class, needle: &str) -> bool {
    p.for_conn(label)
        .any(|i| i.class == class && (i.text.contains(needle) || i.pointer.contains(needle)))
}

fn write_secret(p: &Path, body: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// The exit check of slice 1 (§18): a `Config` from the Plan, with
/// `policy_file: None`, each `PolicyDoc` compiled, and every secret
/// pointed at a synthetic `0600` file in a temp dir, passes `validate()`.
fn validate(p: &Plan) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let d = dir.path();
    let tokens = d.join("tokens.json");
    write_secret(&tokens, "{\"tokens\": []}\n");
    let base = format!(
        "data_dir = \"{}\"\n\n[serve]\nlisten = \"127.0.0.1:18765\"\n\n[ops]\nlisten = \
         \"127.0.0.1:18766\"\n\n[auth]\nmode = \"static\"\nstatic_tokens = \"{}\"\n",
        d.join("data").display(),
        tokens.display()
    );
    let mut cfg = Config::parse(&base).unwrap();
    cfg.perms.public_visible_to_all = p.public_visible_to_all;
    for h in &p.hosts {
        PolicySet::compile(&h.policy).unwrap_or_else(|e| panic!("{}: {e}", h.config.id));
        let mut hc = (*h.config).clone();
        assert!(hc.policy_file.is_none());
        assert!(hc.display.is_none(), "display is never set (Q4)");
        assert!(
            hc.anonymous_public.is_none(),
            "anonymous_public is never set"
        );
        for r in &hc.repos {
            assert_eq!(
                r.visibility,
                lanternfish_daemon::config::RepoVisibilityConfig::Private
            );
        }
        if let Some(si) = &mut hc.sync_identity {
            let SecretRef::File(f) = &si.secret else {
                panic!("only file: handles are emitted (OD4)");
            };
            assert_eq!(f, &Path::new(SECRETS).join(format!("{}.sync", hc.id)));
            let moved = d.join("secrets").join(f.file_name().unwrap());
            write_secret(&moved, "synthetic-secret\n");
            si.secret = SecretRef::File(moved);
        }
        cfg.hosts.push(hc);
    }
    assert!(cfg.principals.is_empty() && cfg.grants.is_empty());
    cfg.validate()
        .unwrap_or_else(|e| panic!("generated config does not validate: {e:#}"));
}

fn oid(n: u64) -> Oid {
    Oid::new(format!("{n:040x}")).unwrap()
}

fn meta(host: &str, path: &str) -> RepoMeta {
    RepoMeta {
        key: RepoKey::new(HostId::new(host).unwrap(), HostRepoId::new(path).unwrap()),
        repo_id: format!("{host}/{path}"),
        clone_url: String::new(),
        default_branch: Some("refs/heads/main".into()),
        visibility: Visibility::Private,
        archived: false,
        disabled: false,
        fork_of: None,
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    }
}

const ADV: &[&str] = &[
    "refs/heads/main",
    "refs/heads/feature",
    "refs/heads/release/1.0",
    "refs/heads/release/1/x",
    "refs/heads/legacy/a",
    "refs/tags/v1.0",
    "refs/tags/other",
];

/// (policy name, selected refs) of one repo on one host of the plan.
fn select(p: &Plan, host: &str, m: &RepoMeta) -> (String, BTreeSet<String>) {
    let h = p.host(host).unwrap_or_else(|| panic!("no host {host}"));
    let set = PolicySet::compile(&h.policy).unwrap();
    let adv: Vec<RefTip> = ADV
        .iter()
        .enumerate()
        .map(|(i, n)| RefTip::new(*n, oid(i as u64 + 1), None).unwrap())
        .collect();
    let times = BTreeMap::new();
    let s = set
        .evaluate(&EvalInput {
            host_kind: HostKind::parse(&h.config.kind).unwrap(),
            repo: m,
            advertised: &adv,
            head_target: None,
            open_pr_sources: &[],
            tip_times: &times,
            now: UnixMillis(0),
        })
        .unwrap();
    if s.selected.is_empty() {
        assert!(
            s.dropped
                .iter()
                .all(|(_, r)| matches!(r, DropReason::PolicyExcluded | DropReason::HostInternal)),
            "{s:?}"
        );
    }
    (s.policy, s.selected.into_iter().map(|t| t.name).collect())
}

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

// ---- 1. bounds ---------------------------------------------------------------

#[test]
fn bounds_are_enforced_with_fixed_messages() {
    let e = err(&vec![b' '; read::MAX_INPUT + 1]);
    assert_eq!(e.kind(), ErrorKind::TooLarge);
    // A 10 MB single line is refused before any parse.
    let e = err(&vec![b'a'; 10 << 20]);
    assert_eq!(e.kind(), ErrorKind::TooLarge);

    let nest = |d: usize| format!("{}{}", "[".repeat(d), "]".repeat(d));
    assert!(read::strip(nest(read::MAX_DEPTH).as_bytes()).is_ok());
    let e = read::strip(nest(read::MAX_DEPTH + 1).as_bytes()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Bound);
    assert!(e.to_string().contains("nesting deeper than 24"), "{e}");

    let s = |n: usize| format!("{{\"settings\": {{\"x\": \"{}\"}}}}", "q".repeat(n));
    assert!(read::strip(s(read::MAX_STRING).as_bytes()).is_ok());
    let e = read::strip(s(read::MAX_STRING + 1).as_bytes()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Bound);
    assert!(!e.to_string().contains("qqq"), "no input in the message");

    let arr = |n: usize| format!("[{}]", vec!["0"; n].join(","));
    assert!(read::strip(arr(read::MAX_ARRAY).as_bytes()).is_ok());
    let e = read::strip(arr(read::MAX_ARRAY + 1).as_bytes()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Bound);

    let conns = |n: usize| {
        let body: Vec<String> = (0..n)
            .map(|i| {
                format!("\"c{i}\": {{\"type\": \"git\", \"url\": \"https://g.example.test/r{i}\"}}")
            })
            .collect();
        format!("{{\"connections\": {{{}}}}}", body.join(","))
    };
    assert!(
        sbimport::plan(
            conns(read::MAX_CONNECTIONS).as_bytes(),
            &Answers::default(),
            &opts()
        )
        .is_ok()
    );
    let e = err(conns(read::MAX_CONNECTIONS + 1).as_bytes());
    assert_eq!(e.kind(), ErrorKind::Bound);
    assert!(e.to_string().contains("more than 1000 connections"), "{e}");
}

// ---- 2. duplicates and connection names --------------------------------------

#[test]
fn duplicate_keys_are_refused_with_their_pointer() {
    let e = err(br#"{"connections": {}, "connections": {}}"#);
    assert_eq!(e.kind(), ErrorKind::Duplicate);
    assert_eq!(e.to_string(), "duplicate key at /connections");

    let e = err(br#"{"connections": {"a": {"type": "git"}, "a": {"type": "git"}}}"#);
    assert_eq!(e.to_string(), "duplicate key at /connections/a");

    let e = err(
        br#"{"connections": {"g": {"type": "github", "orgs": ["x"], "exclude": {"forks": false, "forks": true}}}}"#,
    );
    assert_eq!(
        e.to_string(),
        "duplicate key at /connections/g/exclude/forks"
    );

    // "ab" and "ab" are one key once unescaped.
    let escaped = format!("{{\"connections\": {{\"ab\": {{}}, \"a{BS}u0062\": {{}}}}}}");
    let e = err(escaped.as_bytes());
    assert_eq!(e.kind(), ErrorKind::Duplicate, "{e}");
    assert!(e.to_string().starts_with("duplicate key at /connections/"));
    // An invalid escape or a lone surrogate in a key is a syntax error.
    let lone = format!("{{\"a{BS}ud800\": 1}}");
    assert_eq!(err(lone.as_bytes()).kind(), ErrorKind::Syntax);
}

#[test]
fn hostile_connection_names_are_refused_by_number() {
    // The source's schema allows only ^[a-zA-Z0-9_-]+$ as a connection
    // name (connections: patternProperties, additionalProperties: false),
    // so Sourcebot rejects the whole file: exit 1, the name never echoed.
    let names = [
        format!("a{BS}nb"),
        "a]".to_string(),
        format!("x{BS}u001b[31mred"),
        "has space".to_string(),
    ];
    for name in names {
        let input = format!(
            "{{\"connections\": {{\"{name}\": {{\"type\": \"github\", \"orgs\": [\"acme\"]}}}}}}"
        );
        let e = sbimport::plan(input.as_bytes(), &Answers::default(), &opts()).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Schema);
        let text = e.to_string();
        assert!(text.contains("/connections/<key #0>"), "{text}");
        assert!(!text.contains('\u{1b}') && !text.contains("a]") && !text.contains("has space"));
    }
}

// ---- 3. comments --------------------------------------------------------------

#[test]
fn comments_are_stripped_outside_strings_only() {
    let input = r#"{
  // a line comment
  "connections": { /* a block
     comment */
    "g": { "type": "git", "url": "https://git.example.test/a/b" }
  },
  "contexts": { "c": { "include": ["https://x/*", "/* not a comment */", "// nor this"] } }
}"#;
    let stripped = read::strip(input.as_bytes()).unwrap();
    let v = read::parse(&stripped).unwrap();
    assert_eq!(
        v["contexts"]["c"]["include"],
        serde_json::json!(["https://x/*", "/* not a comment */", "// nor this"])
    );
    assert_eq!(stripped.len(), input.len(), "comments are blanked in place");
    assert_eq!(
        stripped.iter().filter(|&&b| b == b'\n').count(),
        input.matches('\n').count()
    );
    let p = run_str(input, &Answers::default());
    assert_eq!(status(&p, "g"), ConnStatus::Differs);

    let e = err(b"{ /* never closed ");
    assert_eq!(e.kind(), ErrorKind::Syntax);
    assert!(
        e.to_string().starts_with("unterminated comment at line 1"),
        "{e}"
    );

    // Line and column survive the stripping.
    let e = err(b"{\n// c\n/* d\n*/ \"connections\": x }");
    assert_eq!(e.kind(), ErrorKind::Syntax);
    assert!(e.to_string().contains("line 4"), "{e}");

    let e = err(br#"{"connections": {"g": {"type": "git",}}}"#);
    assert!(
        e.to_string()
            .starts_with("trailing comma at line 1 column 38"),
        "{e}"
    );
    let e = err(b"{\"contexts\": [1, 2, /* c */ ]}");
    assert!(e.to_string().starts_with("trailing comma"), "{e}");
}

// ---- 4. version gate ---------------------------------------------------------

#[test]
fn version_gate() {
    let v2 = "this is the v2 (or v1) configuration format; convert it to the v3 format first";
    assert_eq!(err(br#"{"repos": []}"#).to_string(), v2);
    for s in [
        "./schemas/v1/index.json",
        "https://x.example.test/schemas/v2/index.json",
    ] {
        let e = err(format!("{{\"$schema\": \"{s}\"}}").as_bytes());
        assert_eq!(
            (e.kind(), e.to_string()),
            (ErrorKind::Version, v2.to_string())
        );
    }
    let e = err(br#"{"$schema": "./schemas/v4/index.json"}"#);
    assert_eq!(
        e.to_string(),
        "schema version v4 is not supported; this build reads v3 as of release 6.1.3"
    );
    let e = err(br#"{"$schema": "./schemas/SBCANARY-evil/index.json"}"#);
    assert_eq!(
        e.to_string(),
        "this schema version is not supported; this build reads v3 as of release 6.1.3"
    );
    let e = err(br#"{"connections": {}, "globalFilter": {"x": 1}}"#);
    assert_eq!(e.kind(), ErrorKind::Shape);
    assert!(e.to_string().contains("/globalFilter"), "{e}");
    let e = err(br#"[1, 2]"#);
    assert_eq!(e.kind(), ErrorKind::Shape);
    for ok in [
        r#"{}"#,
        r#"{"$schema": "./schemas/v3/index.json"}"#,
        r#"{"$schema": "https://raw.githubusercontent.com/sourcebot-dev/sourcebot/main/schemas/v3/index.json"}"#,
    ] {
        let p = run_str(ok, &Answers::default());
        assert!(p.hosts.is_empty() && p.conns.is_empty());
    }
}

// ---- 5. policy semantics -----------------------------------------------------

#[test]
fn github_policy_semantics() {
    let mut a = wide(&[("github", "gh-pat")]);
    a.conn("github", "gh-pat").orgs = [("acme".to_string(), 11), ("acme-labs".to_string(), 12)]
        .into_iter()
        .collect();
    let p = run(&fixture("github-pat.jsonc"), &a);
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    let h = "gh-pat";
    // Selected (organisation) and explicit repo: @default + listed refs.
    let want = set(&[
        "refs/heads/main",
        "refs/heads/release/1.0",
        "refs/tags/v1.0",
    ]);
    for path in ["acme/app", "acme-labs/tool"] {
        let (pol, refs) = select(&p, h, &meta(h, path));
        assert_eq!((pol.as_str(), &refs), ("sb-selected", &want), "{path}");
    }
    // Not selected: another repo of acme-labs, and another owner.
    for path in ["acme-labs/other", "elsewhere/x"] {
        let (pol, refs) = select(&p, h, &meta(h, path));
        assert_eq!(pol, "sb-not-selected", "{path}");
        assert!(refs.is_empty());
    }
    // Excluded, in any letter case (the owner in its configured spelling,
    // which is what the adapter puts in repo_id).
    for path in ["acme/legacy-1", "acme/Legacy-2", "acme/LEGACY-3"] {
        let (pol, refs) = select(&p, h, &meta(h, path));
        assert_eq!(pol, "sb-excluded", "{path}");
        assert!(refs.is_empty());
    }
    // Archived (exclude.archived = true): stops at sb-rest.
    let mut m = meta(h, "acme/old");
    m.archived = true;
    let (pol, refs) = select(&p, h, &m);
    assert_eq!(pol, "sb-rest");
    assert!(refs.is_empty());
    // A fork with exclude.forks absent gets the selected refs.
    let mut f = meta(h, "acme/forked");
    f.fork_of = Some(meta(h, "elsewhere/up").key);
    assert_eq!(select(&p, h, &f), ("sb-selected".to_string(), want.clone()));
    // The sb-not-selected policy is case-sensitive (no ignore_case).
    let sel = p
        .host(h)
        .unwrap()
        .policy
        .policy
        .iter()
        .find(|x| x.name == "sb-not-selected")
        .unwrap();
    assert!(!sel.matcher.ignore_case);
    // An unlisted case spelling of a selected org is not selected.
    assert_eq!(select(&p, h, &meta(h, "ACME/app")).0, "sb-not-selected");
}

#[test]
fn empty_revisions_give_the_default_branch_only() {
    let mut a = wide(&[("github", "gh-app")]);
    a.conn("github", "gh-app").orgs = [("acme".to_string(), 1), ("acme-labs".to_string(), 2)]
        .into_iter()
        .collect();
    let p = run(&fixture("github-app.jsonc"), &a);
    let (pol, refs) = select(&p, "gh-app", &meta("gh-app", "acme/x"));
    assert_eq!(pol, "sb-selected");
    assert_eq!(refs, set(&["refs/heads/main"]), "never every ref");
    let d = p.host("gh-app").unwrap().policy.default.clone().unwrap();
    assert_eq!(d.refs.include, vec!["@default".to_string()]);
}

#[test]
fn forks_archived_and_personal_per_kind() {
    // Bitbucket Cloud: exclude.forks translated.
    let p = run(
        &fixture("bitbucket-cloud.jsonc"),
        &wide(&[("bitbucket", "bb")]),
    );
    let mut f = meta("bb", "acme-ws/fork");
    f.fork_of = Some(meta("bb", "acme-ws/up").key);
    assert_eq!(
        select(&p, "bb", &f).0,
        "sb-rest",
        "excluded fork stops at sb-rest"
    );
    assert_eq!(
        select(&p, "bb", &meta("bb", "acme-ws/app")).0,
        "sb-selected"
    );
    assert_eq!(
        select(&p, "bb", &meta("bb", "other-ws/app")).0,
        "sb-selected"
    );
    assert_eq!(
        select(&p, "bb", &meta("bb", "other-ws/else")).0,
        "sb-not-selected"
    );
    assert_eq!(
        select(&p, "bb", &meta("bb", "acme-ws/attic")).0,
        "sb-excluded"
    );
    // Gitea: forks and archived both excluded.
    let p = run(&fixture("gitea.jsonc"), &wide(&[("gitea", "tea")]));
    let mut f = meta("tea", "core/fork");
    f.fork_of = Some(meta("tea", "x/y").key);
    assert_eq!(select(&p, "tea", &f).0, "sb-rest");
    let mut ar = meta("tea", "core/arch");
    ar.archived = true;
    assert_eq!(select(&p, "tea", &ar).0, "sb-rest");
    assert_eq!(
        select(&p, "tea", &meta("tea", "core/live")).0,
        "sb-selected"
    );
    assert_eq!(
        select(&p, "tea", &meta("tea", "core/old-1")).0,
        "sb-excluded"
    );
    // A personal-looking path (`~x`) that is selected keeps its refs.
    let mut a = wide(&[("gerrit", "g")]);
    a.conn("gerrit", "g").username = Some("lf-sync".into());
    let p = run_str(
        r#"{"connections": {"g": {"type": "gerrit", "url": "https://review.example.test"}}}"#,
        &a,
    );
    assert_eq!(select(&p, "g", &meta("g", "~user/x")).0, "sb-selected");
    // A fork on GitLab without exclude.forks is selected.
    let p = run(&fixture("gitlab.jsonc"), &wide(&[("gitlab", "gl")]));
    let mut f = meta("gl", "platform/fork");
    f.fork_of = Some(meta("gl", "x/y").key);
    assert_eq!(select(&p, "gl", &f).0, "sb-selected");
    assert_eq!(
        select(&p, "gl", &meta("gl", "platform/deep/proj")).0,
        "sb-selected"
    );
    assert_eq!(
        select(&p, "gl", &meta("gl", "infra/tools/a")).0,
        "sb-selected"
    );
    assert_eq!(
        select(&p, "gl", &meta("gl", "infra/other")).0,
        "sb-not-selected"
    );
    assert_eq!(
        select(&p, "gl", &meta("gl", "platform/sandbox-1")).0,
        "sb-excluded"
    );
    assert_eq!(select(&p, "gl", &meta("gl", "alice/dots")).0, "sb-selected");
}

// ---- 5. revision overrides are outside version 1 ---------------------------

/// Version 1 scope: a per-repository revision override, in every mode,
/// refuses the connection with a message naming its position; no host is
/// written for it, so nothing it covers is lost silently or widened.
#[test]
fn overrides_in_every_mode_refuse_the_connection() {
    for ov in [
        r#"{"repos": ["acme/*"], "branches": ["release/*"], "mode": "append"}"#,
        r#"{"repos": ["acme/*"], "branches": ["release/*"], "mode": "replace"}"#,
        r#"{"repos": ["acme/*"], "branches": ["release/*"]}"#,
        r#"{"repos": ["acme/x"], "tags": ["v*"], "mode": "replace"}"#,
        r#"{"repos": ["acme/x"], "mode": "replace"}"#,
    ] {
        let mut a = wide(&[("github", "gh")]);
        a.conn("github", "gh").orgs = [("acme".to_string(), 1)].into_iter().collect();
        let p = run_str(
            &format!(
                r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme"],
                  "revisions": {{"branches": ["main"], "overrides": [{ov}]}}}}}}}}"#
            ),
            &a,
        );
        assert_eq!(status(&p, "gh"), ConnStatus::Refused, "{ov}");
        assert!(p.host("gh").is_none(), "{ov}");
        assert_eq!(refusal_code(&p), 2, "{ov}");
        let at = items_at(&p, "gh", "/connections/gh/revisions/overrides/0");
        assert!(
            at.iter().any(|i| i.class == Class::Refused
                && i.text.contains("not supported by this importer version")
                && i.text.contains("write this rule by hand")),
            "{ov}: {at:#?}"
        );
    }
    // An override without repos, or with an empty repos list, fails the
    // source's schema (GitRevisions.overrides items: required repos,
    // minItems 1): the whole file is refused (exit 1).
    for ov in [r#"{"repos": [], "branches": ["x"]}"#, r#"{}"#] {
        let e = sbimport::plan(
            format!(
                r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme"],
                  "revisions": {{"branches": ["main"], "overrides": [{ov}]}}}}}}}}"#
            )
            .as_bytes(),
            &Answers::default(),
            &opts(),
        )
        .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Schema, "{ov}");
        assert!(
            e.to_string()
                .contains("/connections/gh/revisions/overrides/0"),
            "{ov}: {e}"
        );
    }
    // Every host kind that reads `revisions`.
    for (t, body) in [
        (
            "gitlab",
            r#""url": "https://gl.example.test", "groups": ["g"]"#,
        ),
        (
            "gitea",
            r#""url": "https://tea.example.test", "orgs": ["o"]"#,
        ),
        (
            "bitbucket",
            r#""deploymentType": "cloud", "workspaces": ["w"]"#,
        ),
        (
            "azuredevops",
            r#""deploymentType": "cloud", "token": {"env": "T"}, "orgs": ["o"]"#,
        ),
        (
            "gerrit",
            r#""url": "https://r.example.test", "projects": ["p"]"#,
        ),
        ("git", r#""url": "https://git.example.test/a/b.git""#),
    ] {
        let mut a = wide(&[(t, "c")]);
        a.conn(t, "c").username = Some("lf".into());
        let p = run_str(
            &format!(
                r#"{{"connections": {{"c": {{"type": "{t}", {body},
                  "revisions": {{"overrides": [{{"repos": ["x"], "branches": ["y"], "mode": "append"}}]}}}}}}}}"#
            ),
            &a,
        );
        assert_eq!(status(&p, "c"), ConnStatus::Refused, "{t}: {:#?}", p.items);
        assert!(p.hosts.is_empty(), "{t}");
        assert!(
            has(
                &p,
                "c",
                Class::Refused,
                "/connections/c/revisions/overrides/0"
            ),
            "{t}: {:#?}",
            p.items
        );
    }
    // An empty list is not an override.
    let mut a = wide(&[("github", "gh")]);
    a.conn("github", "gh").orgs = [("acme".to_string(), 1)].into_iter().collect();
    let p = run_str(
        r#"{"connections": {"gh": {"type": "github", "orgs": ["acme"],
          "revisions": {"branches": ["main"], "overrides": []}}}}"#,
        &a,
    );
    assert!(p.host("gh").is_some());
    assert_eq!(refusal_code(&p), 0);
}

// ---- 6. widening filters refuse ---------------------------------------------

#[test]
fn widening_filters_refuse_the_connection() {
    let cases: &[(&str, &str)] = &[
        ("github", r#""orgs": ["acme"], "topics": ["x"]"#),
        (
            "github",
            r#""orgs": ["acme"], "exclude": {"topics": ["x"]}"#,
        ),
        (
            "github",
            r#""orgs": ["acme"], "exclude": {"private": true}"#,
        ),
        (
            "github",
            r#""orgs": ["acme"], "exclude": {"size": {"max": 10}}"#,
        ),
        ("github", r#""orgs": ["acme"], "exclude": {"forks": true}"#),
        (
            "github",
            r#""orgs": ["acme"], "exclude": {"repos": ["!acme/x"]}"#,
        ),
        (
            "github",
            r#""orgs": ["acme"], "exclude": {"repos": ["acme/@(a|b)"]}"#,
        ),
        (
            "github",
            r#""orgs": ["acme"], "exclude": {"repos": ["acme/a*b*c*d*e*f"]}"#,
        ),
        (
            "github",
            r#""orgs": ["acme"], "revisions": {"branches": ["release/*"], "overrides": [{"repos": ["!acme/x"], "mode": "replace", "branches": []}]}"#,
        ),
        (
            "gitlab",
            r#""url": "https://gl.example.test", "groups": ["g"], "topics": ["x"]"#,
        ),
        (
            "gitlab",
            r#""url": "https://gl.example.test", "groups": ["g"], "exclude": {"topics": ["x"]}"#,
        ),
        (
            "gitlab",
            r#""url": "https://gl.example.test", "projects": ["g/p"], "exclude": {"userOwnedProjects": true}"#,
        ),
        (
            "gitlab",
            r#""url": "https://gl.example.test", "groups": ["g"], "exclude": {"forks": true}"#,
        ),
        (
            "gerrit",
            r#""url": "https://r.example.test", "exclude": {"readOnly": true}"#,
        ),
        (
            "azuredevops",
            r#""deploymentType": "cloud", "token": {"env": "T"}, "orgs": ["o"], "exclude": {"size": {"min": 1}}"#,
        ),
    ];
    // A key the source's schema does not know (additionalProperties:
    // false on every connection, exclude and revisions object) makes
    // Sourcebot reject the whole file: exit 1, the key's pointer named.
    for (body, at) in [
        (
            r#""orgs": ["acme"], "newFilter": ["x"]"#,
            "/connections/c/newFilter",
        ),
        (
            r#""orgs": ["acme"], "exclude": {"newFilter": true}"#,
            "/connections/c/exclude/newFilter",
        ),
        (
            r#""orgs": ["acme"], "revisions": {"newKey": []}"#,
            "/connections/c/revisions/newKey",
        ),
    ] {
        let input = format!("{{\"connections\": {{\"c\": {{\"type\": \"github\", {body}}}}}}}");
        let e = sbimport::plan(input.as_bytes(), &Answers::default(), &opts()).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Schema, "{body}");
        assert!(e.to_string().contains(at), "{body}: {e}");
    }
    for (t, body) in cases {
        let input = format!("{{\"connections\": {{\"c\": {{\"type\": \"{t}\", {body}}}}}}}");
        let p = run_str(&input, &wide(&[(t, "c")]));
        assert_eq!(
            status(&p, "c"),
            ConnStatus::Refused,
            "{t}: {body}\n{:#?}",
            p.items
        );
        assert!(p.hosts.is_empty(), "{body}");
        assert!(p.of(Class::Refused).count() >= 1);
        assert!(
            has(&p, "c", Class::FalseNegative, "the connection is refused"),
            "{body}"
        );
        assert_eq!(refusal_code(&p), 2);
    }
    // groups-only: userOwnedProjects has no effect and translates.
    let p = run_str(
        r#"{"connections": {"c": {"type": "gitlab", "url": "https://gl.example.test", "groups": ["g"], "exclude": {"userOwnedProjects": true}}}}"#,
        &wide(&[("gitlab", "c")]),
    );
    assert_eq!(status(&p, "c"), ConnStatus::Differs);
}

// ---- 7. narrowing items name false negatives ---------------------------------

#[test]
fn dropped_items_are_named_false_negatives() {
    // GitHub users and user-owned repos.
    let mut a = wide(&[("github", "gh")]);
    a.conn("github", "gh").orgs = [("acme".to_string(), 1)].into_iter().collect();
    a.conn("github", "gh").user_owners = vec!["Alice".into()];
    let p = run_str(
        r#"{"connections": {"gh": {"type": "github", "orgs": ["acme"], "users": ["bob"], "repos": ["alice/dots", "acme/x"]}}}"#,
        &a,
    );
    assert!(has(
        &p,
        "gh",
        Class::FalseNegative,
        "/connections/gh/users/0"
    ));
    assert!(has(
        &p,
        "gh",
        Class::FalseNegative,
        "/connections/gh/repos/0"
    ));
    assert_eq!(status(&p, "gh"), ConnStatus::Differs);
    // Bitbucket projects; a projects-only connection is refused.
    let p = run_str(
        r#"{"connections": {"bb": {"type": "bitbucket", "deploymentType": "cloud", "workspaces": ["ws"], "projects": ["PROJ"]}, "bb2": {"type": "bitbucket", "deploymentType": "cloud", "projects": ["PROJ"]}}}"#,
        &wide(&[("bitbucket", "bb"), ("bitbucket", "bb2")]),
    );
    assert!(has(
        &p,
        "bb",
        Class::FalseNegative,
        "/connections/bb/projects/0"
    ));
    assert_eq!(status(&p, "bb2"), ConnStatus::Refused);
    assert!(has(
        &p,
        "bb2",
        Class::FalseNegative,
        "/connections/bb2/projects/0"
    ));
    // Kinds and hosts not in this build.
    for (label, t, body) in [
        ("glcom", "gitlab", r#""groups": ["g"]"#),
        (
            "glcom2",
            "gitlab",
            r#""url": "https://gitlab.com", "groups": ["g"]"#,
        ),
        ("teacom", "gitea", r#""orgs": ["o"]"#),
        (
            "bbdc",
            "bitbucket",
            r#""deploymentType": "server", "url": "https://bb.example.test", "projects": ["P"]"#,
        ),
        ("githttp", "git", r#""url": "http://git.example.test/a/b""#),
        ("gitfile", "git", r#""url": "file:///srv/repos/*""#),
        ("gitstar", "git", r#""url": "https://git.example.test/a/*""#),
        (
            "ghe",
            "github",
            r#""url": "https://acme.ghe.com", "orgs": ["o"]"#,
        ),
    ] {
        let input = format!("{{\"connections\": {{\"{label}\": {{\"type\": \"{t}\", {body}}}}}}}");
        let p = run_str(&input, &wide(&[(t, label)]));
        assert_eq!(status(&p, label), ConnStatus::Refused, "{label}");
        assert!(
            has(&p, label, Class::FalseNegative, "not indexed"),
            "{label}: {:#?}",
            p.items
        );
    }
    // ADO Services org with `.` or `_`; Gitea owner with a glob character.
    let p = run_str(
        r#"{"connections": {"ado": {"type": "azuredevops", "token": {"env": "ADO"}, "deploymentType": "cloud", "orgs": ["good", "bad.org", "bad_org"]},
            "tea": {"type": "gitea", "url": "https://gitea.example.test", "orgs": ["ok", "o*"]}}}"#,
        &wide(&[("azuredevops", "ado"), ("gitea", "tea")]),
    );
    assert!(has(
        &p,
        "ado",
        Class::FalseNegative,
        "/connections/ado/orgs/1"
    ));
    assert!(has(
        &p,
        "ado",
        Class::FalseNegative,
        "/connections/ado/orgs/2"
    ));
    assert!(p.host("ado-good").is_some() && p.hosts.len() == 2);
    assert!(has(
        &p,
        "tea",
        Class::FalseNegative,
        "/connections/tea/orgs/1"
    ));
    // Gerrit project selection patterns refuse the connection (version 1
    // scope); each pattern is named at its position.
    let mut a = wide(&[("gerrit", "g")]);
    a.conn("gerrit", "g").username = Some("lf".into());
    let p = run_str(
        r#"{"connections": {"g": {"type": "gerrit", "url": "https://r.example.test", "projects": ["a?c", "v2.**", "ok/*", "lit"]}}}"#,
        &a,
    );
    for n in 0..3 {
        assert!(has(
            &p,
            "g",
            Class::Refused,
            &format!("/connections/g/projects/{n}")
        ));
    }
    assert_eq!(status(&p, "g"), ConnStatus::Refused);
    assert!(p.host("g").is_none());
    // maxFileSize (default 2 MB) is carried (D42: lanternfish's default
    // is the same 2 MiB), not a loss; the hard ref exclusions are classes.
    let p = run_str("{}", &Answers::default());
    assert!(
        p.of(Class::Residual)
            .any(|i| i.text.contains("max_content_bytes = 2097152 (its default)"))
    );
    assert!(
        !p.of(Class::FalseNegative)
            .any(|i| i.text.contains("file-size cap"))
    );
    // The file-wide classes apply only where the input can lose to them
    // (round 6): no connection, none of them.
    assert!(!p.items.iter().any(|i| i.conn.is_none()
        && i.class == Class::FalseNegative
        && !i.text.contains("file-size cap")));
    let p = run_str(
        r#"{"connections": {"g": {"type": "git", "url": "https://git.example.test/a/b.git",
          "revisions": {"branches": ["release/*"]}}}}"#,
        &Answers::default(),
    );
    let global = |p: &Plan, t: &str| {
        p.items
            .iter()
            .any(|i| i.conn.is_none() && i.class == Class::FalseNegative && i.text.contains(t))
    };
    assert!(global(&p, "refs/heads/dependabot/**"));
    assert!(!global(&p, "disabled repositories"));
    assert!(!global(&p, "different letter case"));
    let mut a = Answers::default();
    a.conn("gitlab", "gl").accept_wider_listing = true;
    let p = run_str(
        r#"{"connections": {"gl": {"type": "gitlab", "url": "https://gl.example.test", "groups": ["g"]}}}"#,
        &a,
    );
    assert!(!global(&p, "refs/heads/dependabot/**"));
    assert!(global(&p, "disabled repositories"));
    assert!(global(&p, "different letter case"));
    let p = run_str(
        r#"{"settings": {"maxFileSize": 1000}}"#,
        &Answers::default(),
    );
    assert!(
        !p.of(Class::FalseNegative)
            .any(|i| i.text.contains("file-size cap"))
    );
}

// ---- 8. held ----------------------------------------------------------------

#[test]
fn held_until_answered() {
    // GitHub without ids or consent.
    let p = run(&fixture("github-pat.jsonc"), &Answers::default());
    assert_eq!(status(&p, "gh-pat"), ConnStatus::Held);
    assert!(p.hosts.is_empty());
    let keys: BTreeSet<&str> = p.needs.iter().map(|n| n.key.as_str()).collect();
    assert_eq!(
        keys,
        ["accept_wider_listing", "orgs.acme", "orgs.acme-labs"]
            .into_iter()
            .collect()
    );
    assert_eq!(refusal_code(&p), 2);
    assert!(p.of(Class::Held).count() >= 3);
    // Explicit repos only: no consent needed, only the ids.
    let p = run_str(
        r#"{"connections": {"r": {"type": "github", "repos": ["acme/x"]}}}"#,
        &Answers::default(),
    );
    let keys: Vec<&str> = p.needs.iter().map(|n| n.key.as_str()).collect();
    assert_eq!(keys, vec!["orgs.acme"]);
    // Gerrit without a username.
    let p = run(&fixture("gerrit.jsonc"), &wide(&[("gerrit", "review")]));
    assert_eq!(status(&p, "review"), ConnStatus::Held);
    assert_eq!(
        p.needs.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
        vec!["username"]
    );
    // Every OD6 selection kind without consent.
    for (t, label, body) in [
        (
            "gitlab",
            "a",
            r#""url": "https://gl.example.test", "all": true"#,
        ),
        (
            "gitlab",
            "b",
            r#""url": "https://gl.example.test", "groups": ["g"]"#,
        ),
        (
            "gitlab",
            "c",
            r#""url": "https://gl.example.test", "users": ["u"]"#,
        ),
        (
            "gitea",
            "d",
            r#""url": "https://tea.example.test", "orgs": ["o"]"#,
        ),
        (
            "gitea",
            "e",
            r#""url": "https://tea.example.test", "users": ["u"]"#,
        ),
        (
            "bitbucket",
            "f",
            r#""deploymentType": "cloud", "workspaces": ["w"]"#,
        ),
        (
            "azuredevops",
            "g",
            r#""deploymentType": "cloud", "token": {"env": "T"}, "orgs": ["o"]"#,
        ),
        (
            "azuredevops",
            "h",
            r#""deploymentType": "cloud", "token": {"env": "T"}, "projects": ["o/p"]"#,
        ),
        ("gerrit", "j", r#""url": "https://r.example.test""#),
    ] {
        let input = format!("{{\"connections\": {{\"{label}\": {{\"type\": \"{t}\", {body}}}}}}}");
        let mut a = Answers::default();
        a.conn(t, label).username = Some("lf".into());
        let p = run_str(&input, &a);
        assert_eq!(status(&p, label), ConnStatus::Held, "{t} {body}");
        assert!(
            p.needs.iter().any(|n| n.key == "accept_wider_listing"),
            "{body}"
        );
        assert!(p.hosts.is_empty());
        // With consent the host is present and the wider listing is a
        // Differs item.
        a.conn(t, label).accept_wider_listing = true;
        let p = run_str(&input, &a);
        assert_ne!(
            status(&p, label),
            ConnStatus::Held,
            "{body}: {:#?}",
            p.items
        );
        assert!(!p.hosts.is_empty());
        assert!(
            has(&p, label, Class::Differs, "may index more repositories"),
            "{body}"
        );
    }
    // Plain explicit selections are never held for OD6.
    let p = run_str(
        r#"{"connections": {"p": {"type": "gitlab", "url": "https://gl.example.test", "projects": ["g/p"]}}}"#,
        &Answers::default(),
    );
    assert_eq!(refusal_code(&p), 0);
}

// ---- 9. globs through the core ------------------------------------------------

#[test]
fn glob_directions_through_the_core() {
    let mut a = wide(&[("github", "gh")]);
    a.conn("github", "gh").orgs = [("acme".to_string(), 1)].into_iter().collect();
    let p = run_str(
        r#"{"connections": {"gh": {"type": "github", "orgs": ["acme"],
          "exclude": {"repos": ["acme/tmp-?", "acme/scratch-?", "acme/a*b"]}}}}"#,
        &a,
    );
    let pol = &p.host("gh").unwrap().policy.policy;
    let excl = &pol
        .iter()
        .find(|x| x.name == "sb-excluded")
        .unwrap()
        .matcher;
    assert!(excl.ignore_case);
    for g in ["gh:acme/tmp-*", "gh:acme/scratch-*", "gh:acme/a*b"] {
        assert!(
            excl.repos.contains(&g.to_string()),
            "{g} in {:?}",
            excl.repos
        );
    }
    for g in &excl.repos {
        Glob::parse(g.split_once(':').unwrap().1).unwrap();
    }
    for path in ["acme/tmp-1", "acme/scratch-z", "acme/aXb", "acme/A-x-B"] {
        assert_eq!(
            select(&p, "gh", &meta("gh", path)).0,
            "sb-excluded",
            "{path}"
        );
    }
}

/// The items of one connection at one pointer.
fn items_at<'p>(p: &'p Plan, label: &'p str, ptr: &str) -> Vec<&'p sbimport::Item> {
    p.for_conn(label).filter(|i| i.pointer == ptr).collect()
}

/// Azure DevOps exclusions (measured, v5.1.16): `exclude.repos` is
/// matched against `project/repo` and `exclude.projects` against the
/// project name, with no organization or hostname, case-sensitively. A
/// pattern with an organization or hostname part is dead: one item, nothing
/// excluded. Every exclusion applies to every organization.
#[test]
fn ado_exclusions_match_project_and_repo() {
    let h = "ado-contoso";
    let ado = |excl: &str| -> Plan {
        run_str(
            &format!(
                r#"{{"connections": {{"ado": {{"type": "azuredevops", "token": {{"env": "ADO"}}, "deploymentType": "cloud",
                  "orgs": ["contoso"], "exclude": {excl}}}}}}}"#
            ),
            &wide(&[("azuredevops", "ado")]),
        )
    };
    let one_item = |p: &Plan, ptr: &str| {
        let at = items_at(p, "ado", ptr);
        assert_eq!(at.len(), 1, "{ptr}: {at:#?}");
        at[0].class
    };
    // (exclude, pointer, class, excluded paths, still-selected paths)
    type Case<'a> = (&'a str, &'a str, Class, &'a [&'a str], &'a [&'a str]);
    let cases: &[Case<'_>] = &[
        (
            r#"{"projects": ["Secret"]}"#,
            "/connections/ado/exclude/projects/0",
            Class::Differs,
            &["Secret/app"],
            &["secret/x", "Web/app", "Web/Secret"],
        ),
        (
            r#"{"projects": ["Legacy*"]}"#,
            "/connections/ado/exclude/projects/0",
            Class::Differs,
            &["Legacy1/x", "Legacy/y"],
            &["Web/app", "Api/svc"],
        ),
        (
            r#"{"repos": ["Proj/legacy"]}"#,
            "/connections/ado/exclude/repos/0",
            Class::Differs,
            &["Proj/legacy"],
            &["Proj/Legacy", "Web/app"],
        ),
        (
            r#"{"repos": ["dev.azure.com/contoso/Proj/legacy"]}"#,
            "/connections/ado/exclude/repos/0",
            Class::NotTranslated,
            &[],
            &["Proj/legacy", "Proj/app", "Web/app"],
        ),
        (
            r#"{"projects": ["contoso/Other"]}"#,
            "/connections/ado/exclude/projects/0",
            Class::NotTranslated,
            &[],
            &["Other/x", "contoso/x", "Web/app"],
        ),
        (
            r#"{"repos": ["*/contoso/Proj/old"]}"#,
            "/connections/ado/exclude/repos/0",
            Class::NotTranslated,
            &[],
            &["Proj/old", "Web/app"],
        ),
        (
            r#"{"repos": ["P?/x"]}"#,
            "/connections/ado/exclude/repos/0",
            Class::PossibleFalseNegative,
            &["Pa/x", "P{a,b}/x", "Pzz/x"],
            &["Pa/y", "Web/app"],
        ),
    ];
    for (excl, ptr, class, gone, kept) in cases {
        let p = ado(excl);
        assert_eq!(one_item(&p, ptr), *class, "{excl}: {:#?}", p.items);
        if *class == Class::NotTranslated {
            assert!(
                items_at(&p, "ado", ptr)[0].text.contains("dead pattern"),
                "{excl}"
            );
        }
        for path in *gone {
            assert_eq!(
                select(&p, h, &meta(h, path)).0,
                "sb-excluded",
                "{excl}: {path}"
            );
        }
        for path in *kept {
            assert_eq!(
                select(&p, h, &meta(h, path)).0,
                "sb-selected",
                "{excl}: {path}"
            );
        }
        validate(&p);
    }
    // ADO Server with useTfsPath: the collection is not in the string
    // either; `Proj/legacy` applies to it.
    let p = run_str(
        r#"{"connections": {"tfs": {"type": "azuredevops", "token": {"env": "ADO"}, "deploymentType": "server",
          "url": "https://tfs.example.test", "useTfsPath": true, "orgs": ["coll"],
          "exclude": {"repos": ["Proj/legacy", "tfs.example.test/tfs/Coll/Proj/legacy"]}}}}"#,
        &wide(&[("azuredevops", "tfs")]),
    );
    let h = "tfs-coll";
    assert_eq!(
        select(&p, h, &meta(h, "Proj/legacy")).0,
        "sb-excluded",
        "{:#?}",
        p.items
    );
    assert_eq!(select(&p, h, &meta(h, "Proj/app")).0, "sb-selected");
}

/// Bitbucket Cloud exclusions (measured, v5.1.16) are matched against
/// `workspace/PROJECTKEY/slug`: a three-part pattern excludes with the
/// project dropped (lanternfish's path has no project), a two-part or
/// hostname-prefixed one is dead.
#[test]
fn bitbucket_exclusions_use_the_three_part_name() {
    let p = run_str(
        r#"{"connections": {"bb": {"type": "bitbucket", "deploymentType": "cloud", "workspaces": ["acme"],
          "repos": ["acme-ws/attic", "acme-ws/app"],
          "exclude": {"repos": ["bitbucket.org/acme-ws/attic", "acme/secret",
                                "acme/PROJ/secret2", "acme/*/secret3"]}}}}"#,
        &wide(&[("bitbucket", "bb")]),
    );
    for path in ["acme/secret2", "acme/secret3"] {
        assert_eq!(
            select(&p, "bb", &meta("bb", path)).0,
            "sb-excluded",
            "{path}"
        );
    }
    for path in ["acme-ws/attic", "acme/secret", "acme-ws/app", "acme/app"] {
        assert_eq!(
            select(&p, "bb", &meta("bb", path)).0,
            "sb-selected",
            "{path}"
        );
    }
    let class = |i: usize| {
        let at = items_at(&p, "bb", &format!("/connections/bb/exclude/repos/{i}"));
        assert_eq!(at.len(), 1, "{at:#?}");
        (at[0].class, at[0].text.clone())
    };
    // `acme/secret` is two parts: dead (the source's string has three).
    // (`bitbucket.org/acme-ws/attic` is three parts, workspace
    // `bitbucket.org`, so it is translated, and matches nothing selected.)
    let (c, t) = class(1);
    assert_eq!(c, Class::NotTranslated, "{t}");
    assert!(t.contains("dead pattern"), "{t}");
    // A named project key is dropped: a possible false negative naming
    // the workspace's selection.
    let (c, t) = class(2);
    assert_eq!(c, Class::PossibleFalseNegative, "{t}");
    assert!(t.contains("project part"), "{t}");
    assert!(t.contains("bb:acme/*"), "{t}");
    validate(&p);
}

/// Review finding: a wildcard first segment whose literal prefix cannot
/// match the hostname keeps that prefix; selected repos stay selected.
#[test]
fn wildcard_first_segment_does_not_exclude_the_whole_host() {
    let mut a = wide(&[("github", "gh")]);
    a.conn("github", "gh").orgs = [("acme".to_string(), 1)].into_iter().collect();
    let p = run_str(
        r#"{"connections": {"gh": {"type": "github", "repos": ["acme/web", "acme/api"],
          "exclude": {"repos": ["acme-old*/*"]}}}}"#,
        &a,
    );
    for path in ["acme/web", "acme/api"] {
        assert_eq!(
            select(&p, "gh", &meta("gh", path)).0,
            "sb-selected",
            "{path}"
        );
    }
    let excl = &p
        .host("gh")
        .unwrap()
        .policy
        .policy
        .iter()
        .find(|x| x.name == "sb-excluded")
        .unwrap()
        .matcher;
    assert!(
        !excl.repos.iter().any(|g| g.starts_with("gh:**")),
        "{:?}",
        excl.repos
    );
}

/// Review finding (LOW): host ids are stable between a held run and the
/// answered re-run. Ids are allocated for every connection, held or not,
/// in one pass in document order, so answering a held connection never
/// takes an id an earlier run gave to another host.
#[test]
fn host_ids_are_stable_when_a_held_connection_is_answered() {
    // (input, the held connection's (type, name), the other connection)
    let cases: &[(&str, (&str, &str), &str)] = &[
        // The status-doc scenario: `Ci` (github, held) sorts before `ci`.
        (
            r#"{"connections": {
              "Ci": {"type": "github", "repos": ["acme/x"]},
              "ci": {"type": "gitlab", "url": "https://gl.example.test", "projects": ["g/p"]}}}"#,
            ("github", "Ci"),
            "ci",
        ),
        // An ADO `<name>-<org>` id against another connection's name.
        (
            r#"{"connections": {
              "ado": {"type": "azuredevops", "token": {"env": "ADO"}, "deploymentType": "cloud", "orgs": ["web"]},
              "ado-web": {"type": "gitlab", "url": "https://gl.example.test", "projects": ["g/p"]}}}"#,
            ("azuredevops", "ado"),
            "ado-web",
        ),
        // A `git-<origin>` id against a held connection's name.
        (
            r#"{"connections": {
              "git-git-example-test": {"type": "github", "repos": ["acme/x"]},
              "z": {"type": "git", "url": "https://git.example.test/a/b"}}}"#,
            ("github", "git-git-example-test"),
            "z",
        ),
    ];
    let hosts_of = |p: &Plan, label: &str| -> Vec<String> {
        p.conns
            .iter()
            .find(|c| c.label == label)
            .unwrap()
            .hosts
            .clone()
    };
    for (input, (ty, held), other) in cases {
        let run1 = run_str(input, &Answers::default());
        assert_eq!(status(&run1, held), ConnStatus::Held, "{held}");
        let before = hosts_of(&run1, other);
        assert_eq!(before.len(), 1, "{other}: {:#?}", run1.items);

        let mut a = Answers::default();
        let c = a.conn(ty, held);
        c.accept_wider_listing = true;
        c.orgs = [("acme".to_string(), 1)].into_iter().collect();
        let run2 = run_str(input, &a);
        assert_ne!(
            status(&run2, held),
            ConnStatus::Held,
            "{held}: {:#?}",
            run2.items
        );
        assert_eq!(hosts_of(&run2, other), before, "{other}'s id moved");
        let answered = hosts_of(&run2, held);
        assert!(!answered.is_empty(), "{held}");
        assert!(!answered.contains(&before[0]), "{held} took {}", before[0]);
        validate(&run2);
    }
}

/// The policy that one repo path stops at, run through the real matcher;
/// `None` when the host is not in the plan.
fn stops_at(p: &Plan, host: &str, path: &str) -> Option<String> {
    p.host(host).map(|_| select(p, host, &meta(host, path)).0)
}

/// A translation that excludes more than the source (`?` and classes as
/// `*`) is never silent: a selection lost in part is a False negative item
/// naming what is lost; a host whose whole selection is lost refuses the
/// connection (exit 2), as an emptied selection does.
#[test]
fn whole_host_loss_is_never_silent() {
    let ptr_gh = "/connections/gh/exclude/repos/0";
    let gh = |repos: &str, excl: &str, orgs: &[(&str, i64)]| -> Plan {
        let mut a = wide(&[("github", "gh")]);
        a.conn("github", "gh").orgs = orgs.iter().map(|(o, i)| (o.to_string(), *i)).collect();
        run_str(
            &format!(
                r#"{{"connections": {{"gh": {{"type": "github", "repos": {repos},
                  "exclude": {{"repos": ["{excl}"]}}}}}}}}"#
            ),
            &a,
        )
    };

    // Every selected repo lost (`?/*` is `*/*`; the source's `?` matches a
    // one-character owner only): refused, named, exit 2.
    for excl in ["?/*", "[x]/*"] {
        let p = gh(r#"["acme/web", "acme/api"]"#, excl, &[("acme", 1)]);
        assert_eq!(
            status(&p, "gh"),
            ConnStatus::Refused,
            "{excl}: {:#?}",
            p.items
        );
        assert_eq!(refusal_code(&p), 2, "{excl}");
        assert!(p.host("gh").is_none(), "{excl}");
        let at = items_at(&p, "gh", ptr_gh);
        assert_eq!(at.len(), 1, "{excl}: {at:#?}");
        assert_eq!(at[0].class, Class::Refused, "{excl}");
        for r in ["acme/web", "acme/api"] {
            assert!(at[0].text.contains(r), "{excl}: {}", at[0].text);
        }
    }

    // Part of the selection lost: a False negative naming exactly what is
    // lost; the repo the pattern matches in the source stays excluded
    // without being called a loss.
    let p = gh(r#"["x/app", "acme/web"]"#, "?/*", &[("x", 1), ("acme", 2)]);
    assert_eq!(status(&p, "gh"), ConnStatus::Differs, "{:#?}", p.items);
    assert_eq!(refusal_code(&p), 0);
    let at = items_at(&p, "gh", ptr_gh);
    assert_eq!(at.len(), 1, "{at:#?}");
    assert_eq!(at[0].class, Class::FalseNegative);
    assert!(
        at[0].text.contains("possible false negative"),
        "{}",
        at[0].text
    );
    let definite = at[0]
        .text
        .split_once("definite false negative:")
        .unwrap_or_else(|| panic!("no definite loss: {}", at[0].text))
        .1
        .split("; possible false negative")
        .next()
        .unwrap();
    assert!(definite.contains("gh:acme/web"), "{definite}");
    assert!(!definite.contains("x/app"), "{definite}");
    for path in ["acme/web", "x/app"] {
        assert_eq!(
            stops_at(&p, "gh", path).as_deref(),
            Some("sb-excluded"),
            "{path}"
        );
    }
    validate(&p);

    // A pattern that excludes the selection in the source is no definite
    // loss. It is still INEXACT (`*` at a segment start also matches dot
    // names the source skips): exact except for dot names on its own item,
    // and listed in the host's dot-name possible false negative.
    let p = gh(r#"["acme/web"]"#, "*/*", &[("acme", 1)]);
    assert_eq!(status(&p, "gh"), ConnStatus::Differs);
    assert_eq!(refusal_code(&p), 0);
    let at = items_at(&p, "gh", ptr_gh);
    assert_eq!(at[0].class, Class::Differs);
    assert!(
        at[0].text.contains("names starting with a dot"),
        "{}",
        at[0].text
    );
    let host = items_at(&p, "gh", "/connections/gh/exclude");
    assert!(
        host.iter().any(|i| i.class == Class::PossibleFalseNegative
            && i.text.contains("starts with a dot")
            && i.text.contains(ptr_gh)),
        "{host:#?}"
    );
    assert!(
        !at[0].text.contains("definite false negative"),
        "{}",
        at[0].text
    );

    // Azure DevOps: `exclude.projects ["?"]` is every project; the source
    // matches one-character project names only. Every organization's whole
    // selection is lost: refused, named per host.
    let ado = |orgs: &str, excl: &str| -> Plan {
        run_str(
            &format!(
                r#"{{"connections": {{"ado": {{"type": "azuredevops", "token": {{"env": "ADO"}}, "deploymentType": "cloud",
                  "orgs": {orgs}, "exclude": {{"projects": ["{excl}"]}}}}}}}}"#
            ),
            &wide(&[("azuredevops", "ado")]),
        )
    };
    let ptr_ado = "/connections/ado/exclude/projects/0";
    let p = ado(r#"["contoso", "fabrikam"]"#, "?");
    assert_eq!(status(&p, "ado"), ConnStatus::Refused, "{:#?}", p.items);
    assert_eq!(refusal_code(&p), 2);
    let at = items_at(&p, "ado", ptr_ado);
    assert_eq!(at.len(), 1, "{at:#?}");
    assert_eq!(at[0].class, Class::Refused);
    assert!(
        at[0].text.contains("selects on host ado-contoso"),
        "{}",
        at[0].text
    );
    // A literal prefix keeps it: nothing selected is lost.
    let p = ado(r#"["contoso"]"#, "C*");
    assert_eq!(status(&p, "ado"), ConnStatus::Differs, "{:#?}", p.items);
    assert_eq!(items_at(&p, "ado", ptr_ado)[0].class, Class::Differs);
    let h = "ado-contoso";
    assert_eq!(stops_at(&p, h, "Core/app").as_deref(), Some("sb-excluded"));
    assert_eq!(stops_at(&p, h, "core/app").as_deref(), Some("sb-selected"));
    assert_eq!(stops_at(&p, h, "Web/app").as_deref(), Some("sb-selected"));
    validate(&p);

    // Bitbucket: dropping the project part of `ws/PROJECT/*` reaches the
    // whole workspace, which the source's pattern never names for a
    // repository of another project: the workspace is lost definitely.
    // The only workspace lost: refused (exit 2).
    let bb = |ws: &str, pat: &str| -> Plan {
        run_str(
            &format!(
                r#"{{"connections": {{"bb": {{"type": "bitbucket", "deploymentType": "cloud", "workspaces": {ws},
                  "exclude": {{"repos": ["{pat}"]}}}}}}}}"#
            ),
            &wide(&[("bitbucket", "bb")]),
        )
    };
    let ptr_bb = "/connections/bb/exclude/repos/0";
    for pat in ["acme/PROJ/*", "acme/PROJ/**", "acme/[P]*/*"] {
        let p = bb(r#"["acme"]"#, pat);
        assert_eq!(
            status(&p, "bb"),
            ConnStatus::Refused,
            "{pat}: {:#?}",
            p.items
        );
        assert_eq!(refusal_code(&p), 2, "{pat}");
        assert!(p.host("bb").is_none(), "{pat}");
        assert_eq!(items_at(&p, "bb", ptr_bb)[0].class, Class::Refused, "{pat}");
    }
    // `acme/*/*` names every repository of the workspace in the source
    // too: no loss.
    let p = bb(r#"["acme", "other"]"#, "acme/*/*");
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    assert_ne!(items_at(&p, "bb", ptr_bb)[0].class, Class::FalseNegative);
    // Another workspace selected: a definite loss of `acme/*` only.
    let p = bb(r#"["acme", "other"]"#, "acme/PROJ/*");
    assert_eq!(status(&p, "bb"), ConnStatus::Differs, "{:#?}", p.items);
    assert_eq!(refusal_code(&p), 0);
    let at = items_at(&p, "bb", ptr_bb);
    assert_eq!(at.len(), 1, "{at:#?}");
    assert_eq!(at[0].class, Class::FalseNegative);
    assert!(
        at[0].text.contains("definite false negative"),
        "{}",
        at[0].text
    );
    assert!(at[0].text.contains("bb:acme/*"), "{}", at[0].text);
    assert!(!at[0].text.contains("bb:other"), "{}", at[0].text);
    assert_eq!(
        stops_at(&p, "bb", "acme/web").as_deref(),
        Some("sb-excluded")
    );
    assert_eq!(
        stops_at(&p, "bb", "other/web").as_deref(),
        Some("sb-selected")
    );
}

/// A translation that drops only *some* repos of a wildcard or
/// organisation selection item, through a literal segment of the
/// exclusion (`[x]*/web` translated as `*/web` reaches `acme/web`), is
/// named as a possible false negative. It is not a whole-item loss, so the
/// connection is not refused.
#[test]
fn widened_loss_through_a_literal_segment_is_named() {
    let mut a = wide(&[("github", "gh")]);
    a.conn("github", "gh").orgs = [("acme".to_string(), 1)].into_iter().collect();
    let p = run_str(
        r#"{"connections": {"gh": {"type": "github", "orgs": ["acme"],
          "exclude": {"repos": ["[x]*/web"]}}}}"#,
        &a,
    );
    let ptr = "/connections/gh/exclude/repos/0";
    let at = items_at(&p, "gh", ptr);
    assert_eq!(at.len(), 1, "{at:#?}");
    assert_eq!(at[0].class, Class::PossibleFalseNegative, "{:#?}", p.items);
    assert!(at[0].text.contains("gh:acme/*"), "{}", at[0].text);
    assert_eq!(status(&p, "gh"), ConnStatus::Differs);
    assert_eq!(refusal_code(&p), 0);
    assert_eq!(
        stops_at(&p, "gh", "acme/web").as_deref(),
        Some("sb-excluded")
    );
    assert_eq!(
        stops_at(&p, "gh", "acme/api").as_deref(),
        Some("sb-selected")
    );
    validate(&p);

    // Gerrit, projects ["platform/web", "platform/attic"], exclude.projects
    // ["p[z]*/attic"] (translated `p*/attic`).
    let mut a = wide(&[("gerrit", "review")]);
    a.conn("gerrit", "review").username = Some("lf".into());
    let p = run_str(
        r#"{"connections": {"review": {"type": "gerrit", "url": "https://review.corp.test",
          "projects": ["platform/web", "platform/attic"], "exclude": {"projects": ["p[z]*/attic"]}}}}"#,
        &a,
    );
    let ptr = "/connections/review/exclude/projects/0";
    let at = items_at(&p, "review", ptr);
    assert_eq!(at.len(), 1, "{at:#?}");
    assert_eq!(at[0].class, Class::PossibleFalseNegative, "{:#?}", p.items);
    assert!(at[0].text.contains("review:platform/web"), "{}", at[0].text);
    assert_eq!(status(&p, "review"), ConnStatus::Differs);
    assert_eq!(refusal_code(&p), 0);
    assert_eq!(
        stops_at(&p, "review", "platform/attic").as_deref(),
        Some("sb-excluded")
    );
    assert_eq!(
        stops_at(&p, "review", "platform/web").as_deref(),
        Some("sb-selected")
    );

    // A literal prefix the source matches is no loss: only letter case
    // separates it from EXACT on GitHub.
    let mut a = wide(&[("github", "gh")]);
    a.conn("github", "gh").orgs = [("acme".to_string(), 1)].into_iter().collect();
    let p = run_str(
        r#"{"connections": {"gh": {"type": "github", "orgs": ["acme"],
          "exclude": {"repos": ["a*/web"]}}}}"#,
        &a,
    );
    let at = items_at(&p, "gh", "/connections/gh/exclude/repos/0");
    assert_eq!(at.len(), 1, "{at:#?}");
    assert_eq!(at[0].class, Class::Differs, "{at:#?}");
    assert_eq!(refusal_code(&p), 0);
    assert_eq!(
        stops_at(&p, "gh", "acme/web").as_deref(),
        Some("sb-excluded")
    );
    assert_eq!(
        stops_at(&p, "gh", "acme/api").as_deref(),
        Some("sb-selected")
    );
}

/// Letter case (measured, v5.1.16): the source compares names
/// case-sensitively. On Gerrit lanternfish's path is the project name the
/// source compares, so the generated policy keeps case and `Tools` is an
/// EXACT exclusion that leaves `tools` selected. On GitHub lanternfish's
/// owner is the configured spelling, so the policy ignores case and a
/// lettered exclusion is inexact through case only.
#[test]
fn letter_case_follows_the_path_lanternfish_compares() {
    let mut a = wide(&[("gerrit", "review")]);
    a.conn("gerrit", "review").username = Some("lf".into());
    let p = run_str(
        r#"{"connections": {"review": {"type": "gerrit", "url": "https://review.corp.test",
          "projects": ["tools", "docs"], "exclude": {"projects": ["Tools"]}}}}"#,
        &a,
    );
    let ptr = "/connections/review/exclude/projects/0";
    let at = items_at(&p, "review", ptr);
    assert_eq!(at.len(), 1, "{at:#?}");
    assert_eq!(at[0].class, Class::Differs, "{:#?}", p.items);
    assert!(at[0].text.contains("translated exactly:"), "{}", at[0].text);
    assert_eq!(refusal_code(&p), 0);
    assert_eq!(
        stops_at(&p, "review", "tools").as_deref(),
        Some("sb-selected")
    );
    assert_eq!(
        stops_at(&p, "review", "Tools").as_deref(),
        Some("sb-not-selected")
    );

    // GitHub: the policy ignores case; `Acme/web` is inexact through case
    // only (named in the connection's letter-case item).
    let mut a = wide(&[("github", "gh")]);
    a.conn("github", "gh").orgs = [("acme".to_string(), 1)].into_iter().collect();
    let p = run_str(
        r#"{"connections": {"gh": {"type": "github", "repos": ["acme/web", "acme/api"],
          "exclude": {"repos": ["Acme/web"]}}}}"#,
        &a,
    );
    let at = items_at(&p, "gh", "/connections/gh/exclude/repos/0");
    assert_eq!(at[0].class, Class::Differs, "{at:#?}");
    assert_eq!(refusal_code(&p), 0);
}

// ---- 10–11. canaries and error text -----------------------------------------

#[test]
fn canaries_never_reach_the_plan_or_errors() {
    let esc = format!("{BS}u001b[31m");
    // A file the source's schema accepts: secrets only where the schema
    // allows a free string (URLs, environment override values).
    let input = r#"{
  "environmentOverrides": { "DB_URL": { "type": "string", "value": "postgres://u:SBCANARY-pw@db" } },
  "connections": {
    "userinfo": { "type": "gitea", "url": "https://user:SBCANARY-pw@gitea.example.test", "orgs": ["o"] },
    "query": { "type": "git", "url": "https://git.example.test/a/b?private_token=SBCANARY-q" },
    "badglob": { "type": "gitlab", "url": "https://gl.example.test", "projects": ["g/p"], "exclude": { "projects": ["SBCANARY[x"] } }
  }
}"#;
    let p = run_str(input, &Answers::default());
    let dump = format!("{p:?}");
    assert!(!dump.contains("SBCANARY"), "a canary reached the plan");
    for i in &p.items {
        assert!(!i.text.contains("SBCANARY") && !i.pointer.contains("SBCANARY"));
    }
    // Inline secrets are reported by location.
    for ptr in [
        "/connections/userinfo/url",
        "/connections/query/url",
        "/environmentOverrides/DB_URL",
    ] {
        assert!(
            p.of(Class::Secret).any(|i| i.pointer == ptr),
            "no Secret item at {ptr}: {:#?}",
            p.of(Class::Secret).collect::<Vec<_>>()
        );
    }
    assert_eq!(status(&p, "userinfo"), ConnStatus::Refused);
    assert_eq!(status(&p, "query"), ConnStatus::Refused);
    assert_eq!(status(&p, "badglob"), ConnStatus::Refused);

    // Files the schema rejects (a token is {env} or {googleCloudSecret},
    // never a string; GitHub names follow ^[\w.-]+$; connection names
    // ^[a-zA-Z0-9_-]+$): exit 1, and the error names a location only.
    for bad in [
        r#"{"connections": {"inline": {"type": "github", "token": "SBCANARY-inline-token", "repos": ["acme/x"]}}}"#.to_string(),
        r#"{"models": [{"provider": "openai", "model": "m", "token": "SBCANARY-model-key"}]}"#.to_string(),
        r#"{"identityProviders": [{"provider": "github", "purpose": "sso", "clientId": {"env": "I"}, "clientSecret": "SBCANARY-idp"}]}"#.to_string(),
        format!(r#"{{"connections": {{"badorg": {{"type": "github", "orgs": ["SBCANARY!org"], "repos": ["acme/{esc}SBCANARY"]}}}}}}"#),
        format!(r#"{{"connections": {{"SBCANARY{esc}key": {{"type": "git", "url": "https://git.example.test/c/d"}}}}}}"#),
    ] {
        let e = err(bad.as_bytes());
        assert_eq!(e.kind(), ErrorKind::Schema, "{bad}");
        for text in [e.to_string(), format!("{e:?}")] {
            assert!(!text.contains("SBCANARY"), "{text}");
            assert!(!text.contains('\u{1b}'));
        }
    }

    // Errors: duplicate key, unknown top-level key, $schema, syntax error
    // right after a canary.
    for bad in [
        // Keys outside the echo-safe charset are never printed.
        r#"{"connections": {"SBCANARY dup": {}, "SBCANARY dup": {}}}"#.to_string(),
        r#"{"SBCANARY top": 1}"#.to_string(),
        r#"{"$schema": "SBCANARY/v9999/index.json"}"#.to_string(),
        "{\"connections\": {\"a\": {\"type\": \"github\", \"token\": \"SBCANARY-tok\" ,, }}}"
            .to_string(),
        format!("{{\"connections\": {{\"a{esc}SBCANARY\": 1, \"a{esc}SBCANARY\": 2}}}}"),
    ] {
        let e = err(bad.as_bytes());
        for text in [e.to_string(), format!("{e:?}")] {
            assert!(!text.contains("SBCANARY"), "{text}");
            assert!(!text.contains('\u{1b}'));
        }
    }
    let e = err(b"{\"connections\": {\"a\": {\"token\": \"SBCANARY-tok\" x }}}");
    assert_eq!(e.kind(), ErrorKind::Syntax);
    assert!(
        e.to_string().starts_with("syntax error at line 1 column"),
        "{e}"
    );
}

// ---- in-memory validity per kind (§14 item 16, slice 1 half) ---------------

#[test]
fn every_fixture_validates_as_a_config() {
    let gh = |a: &mut Answers, name: &str, orgs: &[(&str, i64)]| {
        let c = a.conn("github", name);
        c.accept_wider_listing = true;
        c.orgs = orgs.iter().map(|(l, i)| (l.to_string(), *i)).collect();
    };
    // GitHub.com, PAT.
    let mut a = Answers::default();
    gh(&mut a, "gh-pat", &[("acme", 11), ("acme-labs", 12)]);
    let p = run(&fixture("github-pat.jsonc"), &a);
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    let h = &p.host("gh-pat").unwrap().config;
    assert_eq!(h.base_url, "https://api.github.com");
    assert_eq!(h.sync_identity.as_ref().unwrap().cred_kind, "pat");
    validate(&p);
    // GitHub App via apps[].
    let mut a = Answers::default();
    gh(&mut a, "gh-app", &[("acme", 11), ("acme-labs", 12)]);
    let p = run(&fixture("github-app.jsonc"), &a);
    let h = &p.host("gh-app").unwrap().config;
    assert_eq!(h.sync_identity.as_ref().unwrap().cred_kind, "github_app");
    assert_eq!(h.github.as_ref().unwrap().app_id.as_deref(), Some("123456"));
    assert!(!p.of(Class::NotTranslated).any(|i| i.pointer == "/apps/0"));
    validate(&p);
    // GHES.
    let mut a = Answers::default();
    gh(&mut a, "ghes", &[("platform", 3)]);
    let p = run(&fixture("ghes.jsonc"), &a);
    assert_eq!(
        p.host("ghes").unwrap().config.base_url,
        "https://ghes.example.test"
    );
    assert!(p.of(Class::Secret).any(|i| {
        i.text
            .contains("Google Cloud secret projects/p1/secrets/ghes-token/versions/2")
    }));
    validate(&p);
    // GitLab self-managed.
    let p = run(&fixture("gitlab.jsonc"), &wide(&[("gitlab", "gl")]));
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    validate(&p);
    // Gitea, and the forgejo answer.
    let mut a = wide(&[("gitea", "tea")]);
    let p = run(&fixture("gitea.jsonc"), &a);
    assert_eq!(p.host("tea").unwrap().config.kind, "gitea");
    validate(&p);
    a.conn("gitea", "tea").kind = Some("forgejo".into());
    let p = run(&fixture("gitea.jsonc"), &a);
    assert_eq!(p.host("tea").unwrap().config.kind, "forgejo");
    validate(&p);
    // Gerrit.
    let mut a = wide(&[("gerrit", "review")]);
    a.conn("gerrit", "review").username = Some("lf-sync".into());
    let p = run(&fixture("gerrit.jsonc"), &a);
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    assert_eq!(
        p.host("review")
            .unwrap()
            .config
            .sync_identity
            .as_ref()
            .unwrap()
            .username
            .as_deref(),
        Some("lf-sync")
    );
    validate(&p);
    // Bitbucket Cloud.
    let p = run(
        &fixture("bitbucket-cloud.jsonc"),
        &wide(&[("bitbucket", "bb")]),
    );
    assert_eq!(
        p.host("bb")
            .unwrap()
            .config
            .bbc
            .as_ref()
            .unwrap()
            .workspaces,
        vec!["acme-ws".to_string(), "other-ws".to_string()]
    );
    validate(&p);
    // ADO Services: two organisations, two hosts.
    let p = run(
        &fixture("ado-services.jsonc"),
        &wide(&[("azuredevops", "ado")]),
    );
    assert_eq!(p.hosts.len(), 2, "{:#?}", p.items);
    assert_eq!(
        p.host("ado-contoso").unwrap().config.base_url,
        "https://dev.azure.com/contoso"
    );
    assert_eq!(
        p.host("ado-fabrikam").unwrap().config.base_url,
        "https://dev.azure.com/fabrikam"
    );
    assert_eq!(
        select(&p, "ado-fabrikam", &meta("ado-fabrikam", "Web Apps/site")).0,
        "sb-selected"
    );
    assert_eq!(
        select(&p, "ado-fabrikam", &meta("ado-fabrikam", "Other/site")).0,
        "sb-not-selected"
    );
    assert_eq!(
        select(&p, "ado-contoso", &meta("ado-contoso", "Legacy/x")).0,
        "sb-excluded"
    );
    assert_eq!(
        select(&p, "ado-contoso", &meta("ado-contoso", "Live/x")).0,
        "sb-selected"
    );
    validate(&p);
    // ADO Server, with and without useTfsPath.
    let p = run(
        &fixture("ado-server.jsonc"),
        &wide(&[("azuredevops", "tfs")]),
    );
    assert_eq!(
        p.host("tfs-defaultcollection").unwrap().config.base_url,
        "https://tfs.example.test/DefaultCollection"
    );
    validate(&p);
    let p = run(&fixture("ado-server-tfs.jsonc"), &Answers::default());
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    assert_eq!(
        p.host("tfs-old-defaultcollection").unwrap().config.base_url,
        "https://tfs.example.test/tfs/DefaultCollection"
    );
    validate(&p);
    // Generic git: two repos on one origin, one with revisions.
    let p = run(&fixture("git.jsonc"), &Answers::default());
    assert_eq!(p.hosts.len(), 1);
    let h = &p.hosts[0];
    assert_eq!(h.config.id, "git-git-example-test");
    assert_eq!(h.config.repos.len(), 2);
    assert_eq!(h.conns, vec!["git-a".to_string(), "git-b".to_string()]);
    let (pol, refs) = select(&p, &h.config.id, &meta(&h.config.id, "team/beta"));
    assert_eq!(pol, "sb-repo-2");
    assert_eq!(
        refs,
        set(&[
            "refs/heads/main",
            "refs/heads/release/1.0",
            "refs/tags/v1.0"
        ])
    );
    assert_eq!(
        select(&p, &h.config.id, &meta(&h.config.id, "team/alpha")).1,
        set(&["refs/heads/main"])
    );
    validate(&p);
    // Case grouping: one organisation, one workspace, one ADO host.
    let mut a = wide(&[
        ("github", "gh"),
        ("bitbucket", "bb"),
        ("azuredevops", "ado"),
    ]);
    a.conn("github", "gh").orgs = [("ACME".to_string(), 5)].into_iter().collect();
    let p = run(&fixture("case-grouping.jsonc"), &a);
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    let g = p.host("gh").unwrap().config.github.clone().unwrap();
    assert_eq!(
        g.orgs.iter().map(|o| o.login.as_str()).collect::<Vec<_>>(),
        vec!["acme"]
    );
    assert_eq!(
        p.host("bb")
            .unwrap()
            .config
            .bbc
            .as_ref()
            .unwrap()
            .workspaces,
        vec!["ws".to_string()]
    );
    assert_eq!(
        p.hosts
            .iter()
            .filter(|h| h.config.kind == "ado_services")
            .count(),
        1
    );
    assert_eq!(select(&p, "gh", &meta("gh", "acme/foo")).0, "sb-selected");
    assert_eq!(select(&p, "bb", &meta("bb", "ws/r")).0, "sb-selected");
    validate(&p);
    // Every kind together.
    let mut a = wide(&[
        ("github", "gh"),
        ("gitlab", "gl"),
        ("gitea", "tea"),
        ("gerrit", "review"),
        ("bitbucket", "bb"),
        ("azuredevops", "ado"),
        ("azuredevops", "tfs"),
    ]);
    a.conn("github", "gh").orgs = [("acme".to_string(), 1)].into_iter().collect();
    a.conn("gerrit", "review").username = Some("lf".into());
    let p = run(&fixture("all-kinds.jsonc"), &a);
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    assert_eq!(p.hosts.len(), 9);
    assert!(
        !p.public_visible_to_all,
        "enforcePermissionsForPublicRepos lowers it"
    );
    assert!(
        has(&p, "gl", Class::Translated, "permissions were enforced"),
        "PERMISSION_SYNC_ENABLED is the default"
    );
    validate(&p);
}

/// The exit code before round 6 (review 5 item E): 2 only for a refusal or
/// a held answer. Tests about translation assert this; the round-6 exit
/// code, which also counts every loss and residual, is pinned in
/// `sb_import.rs` `exit_codes` and `sb_import_core.rs`
/// `exit_two_for_every_gap_and_zero_only_when_complete`.
fn refusal_code(p: &Plan) -> i32 {
    use lanternfish_daemon::sbimport::Class as C;
    if p.items
        .iter()
        .any(|i| matches!(i.class, C::Refused | C::Held))
    {
        2
    } else {
        0
    }
}

// ---- round 6: the exit code (review 5 item E) ---------------------------------

/// Exit 0 only when nothing differs from the source. It is reserved
/// today (round 7, review 6): the source's trigram cap applies to every
/// import, so the cleanest input has exactly the cap differences. Every
/// gap class gives exit 2.
#[test]
fn exit_two_for_every_gap_and_zero_reserved() {
    let git = |extra: &str, settings: bool| {
        format!(
            r#"{{{}"connections": {{"g": {{"type": "git", "url": "https://git.example.test/a/b.git"{extra}}}}}}}"#,
            if settings {
                r#""settings": {"maxFileSize": 1048576}, "#
            } else {
                ""
            }
        )
    };
    let p = run_str(&git("", true), &Answers::default());
    assert_eq!(p.exit_code(), 2, "{:#?}", p.items);
    let gaps: Vec<(&str, Class)> = p
        .items
        .iter()
        .filter(|i| i.class.is_gap())
        .map(|i| (i.pointer.as_str(), i.class))
        .collect();
    assert_eq!(
        gaps,
        [
            ("/settings/maxFileSize", Class::Residual),
            ("/settings/maxTrigramCount", Class::Wider)
        ],
        "{:#?}",
        p.items
    );
    let mut a = Answers::default();
    a.conn("gitea", "g").accept_wider_listing = true;
    for (what, input, class) in [
        ("default file cap", git("", false), Class::Residual),
        (
            "file cap over the ceiling",
            r#"{"settings": {"maxFileSize": 20000000}, "connections": {"g": {"type": "git",
              "url": "https://git.example.test/a/b.git"}}}"#
                .to_string(),
            Class::FalseNegative,
        ),
        (
            "dropped revision pattern",
            git(r#", "revisions": {"branches": ["{1..3}"]}"#, true),
            Class::FalseNegative,
        ),
        (
            "64-revision cut and short names",
            git(r#", "revisions": {"branches": ["release/*"]}"#, true),
            Class::Residual,
        ),
        (
            "tag cut",
            git(r#", "revisions": {"tags": ["v*"]}"#, true),
            Class::Residual,
        ),
        (
            "inexact exclusion",
            r#"{"settings": {"maxFileSize": 1048576}, "connections": {"g": {"type": "gitea",
              "url": "https://g.example.test", "orgs": ["acme"], "exclude": {"repos": ["acme/ap?"]}}}}"#
                .to_string(),
            Class::PossibleFalseNegative,
        ),
        (
            "selection letter case",
            r#"{"settings": {"maxFileSize": 1048576}, "connections": {"g": {"type": "gitea",
              "url": "https://g.example.test", "orgs": ["acme"]}}}"#
                .to_string(),
            Class::FalseNegative,
        ),
    ] {
        let p = run_str(&input, &a);
        assert!(
            !p.items
                .iter()
                .any(|i| matches!(i.class, Class::Refused | Class::Held)),
            "{what}: {:#?}",
            p.items
        );
        assert!(p.items.iter().any(|i| i.class == class), "{what}: {:#?}", p.items);
        assert_eq!(p.exit_code(), 2, "{what}");
    }
    // v6.x matching is unverified: a file-wide Residual whenever a pattern
    // is translated, never on the pattern-free path to exit 0.
    let v6 = |p: &Plan| {
        p.items
            .iter()
            .any(|i| i.conn.is_none() && i.class == Class::Residual && i.text.contains("v6.x"))
    };
    assert!(!v6(&run_str(&git("", true), &Answers::default())));
    // A small source cap is carried (D42); the trigram cap still indexes
    // more than the source.
    let p = run_str(
        r#"{"settings": {"maxFileSize": 1000, "maxTrigramCount": 5}}"#,
        &Answers::default(),
    );
    for (ptr, class) in [
        ("/settings/maxFileSize", Class::Residual),
        ("/settings/maxTrigramCount", Class::Wider),
    ] {
        assert!(
            p.items.iter().any(|i| i.pointer == ptr && i.class == class),
            "{ptr}: {:#?}",
            p.items
        );
    }
    assert_eq!(p.content.max_content_bytes, Some(1000));
    assert!(v6(&run_str(
        &git(r#", "revisions": {"branches": ["main"]}"#, true),
        &Answers::default()
    )));
}

/// D78 (O21 ending A, R47 review M2): a ref cap is refused on a Gerrit
/// host, so a Gerrit connection with patterns gets no `max_refs`; the
/// source's 64-revision cut is named as a widening (Indexes more than the
/// source), never as "the generated policy keeps 64". The generated policy
/// passes the daemon's refusal.
#[test]
fn gerrit_revisions_name_the_uncapped_widening() {
    let mut a = Answers::default();
    let c = a.conn("gerrit", "review");
    c.username = Some("lf".into());
    c.accept_wider_listing = true;
    for revs in [
        r#"{"branches": ["release/*"]}"#,
        r#"{"branches": ["main"], "tags": ["v*"]}"#,
    ] {
        let p = run_str(
            &format!(
                r#"{{"connections": {{"review": {{"type": "gerrit", "url": "https://review.corp.test",
                  "projects": ["tools"], "revisions": {revs}}}}}}}"#
            ),
            &a,
        );
        let h = p.host("review").expect(revs);
        assert!(
            h.policy
                .policy
                .iter()
                .all(|s| s.refs.max_refs.is_none() && s.refs.max_tags.is_none()),
            "{revs}"
        );
        assert!(
            h.policy
                .default
                .as_ref()
                .is_none_or(|d| d.refs.max_refs.is_none() && d.refs.max_tags.is_none()),
            "{revs}"
        );
        lanternfish_daemon::config::refuse_ref_caps("review", HostKind::Gerrit, &h.policy).unwrap();
        let at: Vec<_> = p
            .items
            .iter()
            .filter(|i| i.pointer == "/connections/review/revisions")
            .collect();
        assert!(
            at.iter().any(|i| i.class == Class::Wider
                && i.text
                    .starts_with("indexes more than the source: 64-revision cut")
                && i.text.contains("refused on a gerrit host")),
            "{revs}: {at:#?}"
        );
        // The cap texts that say the policy keeps 64 are not used here.
        assert!(
            at.iter().all(|i| !i.text.contains("max_refs = 64")
                && !i.text.contains("keeps 64")
                && !i.text.contains("likely widening (OD8")),
            "{revs}: {at:#?}"
        );
        // The short-name ambiguity does not depend on the cap.
        assert!(
            at.iter().any(|i| i.text.contains("heads/tags/X")),
            "{revs}: {at:#?}"
        );
    }
}

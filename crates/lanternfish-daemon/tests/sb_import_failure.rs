//! The source-failure rule (design `sb-import.md` §3.5, review 5 item A).
//!
//! Within the schema (§3.4) and the importer's 8 KiB string bound, the
//! only entry on which Sourcebot v5.1.16's matcher throws is the empty
//! string (micromatch 4.0.8 `isMatch(x, [.., "", ..])` throws "Expected
//! pattern to be a non-empty string" for the whole list, whatever its
//! position). Each list that lets it through the schema is pinned here at
//! the scope at which the source fails: the connection.

use lanternfish_daemon::sbimport::{self, Answers, Class, ConnStatus, ErrorKind, Opts, Plan};

fn plan(input: &str, a: &Answers) -> Result<Plan, sbimport::ImportError> {
    sbimport::plan(input.as_bytes(), a, &Opts::new("/etc/lanternfish/secrets"))
}

fn answers(kind: &str) -> Answers {
    let mut a = Answers::default();
    let c = a.conn(kind, "c");
    c.accept_wider_listing = true;
    c.username = Some("lf".into());
    if kind == "github" {
        c.orgs = [("acme".to_string(), 1)].into_iter().collect();
    }
    a
}

/// (kind, connection body with `{L}` for the list, list key path, the
/// source's reaction as the item says it)
const CASES: &[(&str, &str, &str, &str)] = &[
    (
        "github",
        r#""orgs": ["acme"], "revisions": {"branches": {L}}"#,
        "revisions/branches",
        "every repository of this connection failed to index",
    ),
    (
        "gitea",
        r#""url": "https://tea.example.test", "orgs": ["acme"], "revisions": {"tags": {L}}"#,
        "revisions/tags",
        "repositories without tags that the source indexed are not indexed either",
    ),
    (
        "git",
        r#""url": "https://git.example.test/a/b.git", "revisions": {"branches": {L}}"#,
        "revisions/branches",
        "every repository of this connection failed to index",
    ),
    (
        "gerrit",
        r#""url": "https://review.example.test", "projects": {L}"#,
        "projects",
        "the connection's sync fails",
    ),
    (
        "gerrit",
        r#""url": "https://review.example.test", "projects": ["p"], "exclude": {"projects": {L}}"#,
        "exclude/projects",
        "the connection's sync fails",
    ),
    (
        "github",
        r#""orgs": ["acme"], "exclude": {"repos": {L}}"#,
        "exclude/repos",
        "the connection's sync fails",
    ),
    (
        "github",
        r#""orgs": ["acme"], "topics": {L}"#,
        "topics",
        "the connection's sync fails",
    ),
    (
        "gitlab",
        r#""url": "https://gl.example.test", "groups": ["g"], "exclude": {"topics": {L}}"#,
        "exclude/topics",
        "the connection's sync fails",
    ),
    (
        "bitbucket",
        r#""deploymentType": "cloud", "workspaces": ["w"], "exclude": {"repos": {L}}"#,
        "exclude/repos",
        "the connection's sync fails",
    ),
    (
        "azuredevops",
        r#""deploymentType": "cloud", "token": {"env": "T"}, "orgs": ["o"], "exclude": {"projects": {L}}"#,
        "exclude/projects",
        "the connection's sync fails",
    ),
    (
        "gitlab",
        r#""url": "https://gl.example.test", "groups": {L}"#,
        "groups",
        "is not known",
    ),
    (
        "gitea",
        r#""url": "https://tea.example.test", "users": {L}"#,
        "users",
        "is not known",
    ),
    (
        "bitbucket",
        r#""deploymentType": "cloud", "workspaces": {L}"#,
        "workspaces",
        "is not known",
    ),
];

#[test]
fn an_empty_entry_refuses_the_connection_in_every_position() {
    for (kind, body, key, reaction) in CASES {
        // The list's valid entry, for its key.
        let good = match *key {
            "revisions/branches" => "release/*",
            "revisions/tags" => "v*",
            "projects" | "exclude/projects" => "p/x",
            "exclude/repos" => "acme/x",
            "topics" | "exclude/topics" => "t",
            "groups" => "g",
            "users" => "u",
            _ => "w",
        };
        for (list, at) in [
            (format!(r#"["", "{good}"]"#), 0),
            (format!(r#"["{good}", "", "{good}2"]"#), 1),
            (format!(r#"["{good}", ""]"#), 1),
            (r#"[""]"#.to_string(), 0),
        ] {
            let b = body.replace("{L}", &list);
            let input = format!(r#"{{"connections": {{"c": {{"type": "{kind}", {b}}}}}}}"#);
            let p = plan(&input, &answers(kind)).unwrap_or_else(|e| panic!("{input}: {e}"));
            let c = p.conns.iter().find(|c| c.label == "c").unwrap();
            assert_eq!(c.status, ConnStatus::Refused, "{input}");
            assert!(p.hosts.is_empty(), "{input}");
            assert_eq!(p.exit_code(), 2, "{input}");
            let ptr = format!("/connections/c/{key}/{at}");
            // One refusal at the entry (a selection entry of a refused
            // connection is also named as not indexed, §11.4).
            let it: Vec<_> = p
                .items
                .iter()
                .filter(|i| i.pointer == ptr && i.class != Class::FalseNegative)
                .collect();
            assert_eq!(it.len(), 1, "{input}: one item at {ptr}: {it:#?}");
            assert_eq!(it[0].class, Class::Refused, "{input}");
            assert!(it[0].text.contains(reaction), "{input}: {}", it[0].text);
            // Never "not indexed" as if the entry had simply been dropped.
            assert!(!it[0].text.contains("the refs it matches are not indexed"));
        }
    }
}

/// Lists whose items carry a schema pattern reject the empty string in
/// the schema: the whole file is refused (exit 1).
#[test]
fn an_empty_entry_in_a_patterned_list_refuses_the_file() {
    for (kind, body) in [
        ("github", r#""orgs": ["acme", ""]"#),
        ("github", r#""repos": ["", "acme/x"]"#),
        (
            "gitea",
            r#""url": "https://tea.example.test", "repos": [""]"#,
        ),
        (
            "azuredevops",
            r#""deploymentType": "cloud", "token": {"env": "T"}, "orgs": [""]"#,
        ),
    ] {
        let input = format!(r#"{{"connections": {{"c": {{"type": "{kind}", {body}}}}}}}"#);
        let e = plan(&input, &answers(kind)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Schema, "{input}");
    }
}

/// A non-empty entry is not caught by this rule: a blank is a literal
/// pattern the source accepts.
#[test]
fn a_blank_entry_is_not_an_empty_one() {
    let input = r#"{"connections": {"c": {"type": "github", "orgs": ["acme"], "revisions": {"branches": ["release/*", " "]}}}}"#;
    let p = plan(input, &answers("github")).unwrap();
    assert!(
        !p.items
            .iter()
            .any(|i| i.text.contains("an empty string in")),
        "{:#?}",
        p.items
    );
}

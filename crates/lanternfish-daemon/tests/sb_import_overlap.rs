//! Overlapping connections (design `sb-import.md` §5.1.1, review 5 item D).
//!
//! Sourcebot keeps one repository row per repository; when two connections
//! select it, it is indexed with the branches and tags of whichever synced
//! last. lanternfish would index each connection's set, so two connections
//! that reach the same instance with different revisions are both refused.
//! Instance identity is canonical: scheme and host case, the default port
//! and trailing slashes do not make two instances.

use lanternfish_daemon::sbimport::{self, Answers, Class, ConnStatus, Opts, Plan};

fn plan(input: &str, a: &Answers) -> Plan {
    sbimport::plan(input.as_bytes(), a, &Opts::new("/etc/lanternfish/secrets"))
        .unwrap_or_else(|e| panic!("{input}: {e}"))
}

fn status(p: &Plan, l: &str) -> ConnStatus {
    p.conns.iter().find(|c| c.label == l).unwrap().status
}

fn wide(kind: &str, labels: &[&str]) -> Answers {
    let mut a = Answers::default();
    for l in labels {
        let c = a.conn(kind, l);
        c.accept_wider_listing = true;
        c.username = Some("lf".into());
    }
    a
}

fn clash_named(p: &Plan, l: &str, other: &str) -> bool {
    p.items.iter().any(|i| {
        i.pointer == format!("/connections/{l}")
            && i.class == Class::Refused
            && i.text
                .contains(&format!("connection {other} reach the same instance"))
    })
}

#[test]
fn different_revisions_on_one_instance_refuse_both() {
    for (u1, u2) in [
        ("https://g.example.test", "https://g.example.test"),
        ("https://G.EXAMPLE.TEST:443/", "https://g.example.test"),
        ("https://g.example.test//", "https://g.Example.test:443"),
    ] {
        let input = format!(
            r#"{{"connections": {{
              "a": {{"type": "gitea", "url": "{u1}", "orgs": ["acme"], "revisions": {{"branches": ["release/*"]}}}},
              "b": {{"type": "gitea", "url": "{u2}", "orgs": ["other"], "repos": ["ACME/web"]}}
            }}}}"#
        );
        let p = plan(&input, &wide("gitea", &["a", "b"]));
        for (l, o) in [("a", "b"), ("b", "a")] {
            assert_eq!(status(&p, l), ConnStatus::Refused, "{input}");
            assert!(clash_named(&p, l, o), "{input}: {:#?}", p.items);
        }
        assert!(p.hosts.is_empty(), "{input}");
        assert_eq!(p.exit_code(), 2);
    }
}

#[test]
fn equal_revisions_on_one_instance_are_not_refused() {
    for (r1, r2) in [
        ("", ""),
        (r#", "revisions": {}"#, ""),
        (
            r#", "revisions": {"branches": []}"#,
            r#", "revisions": {"tags": []}"#,
        ),
        (
            r#", "revisions": {"branches": ["a", "b"], "tags": ["v*"]}"#,
            r#", "revisions": {"tags": ["v*"], "branches": ["b", "a", "b"]}"#,
        ),
    ] {
        let input = format!(
            r#"{{"connections": {{
              "a": {{"type": "gitea", "url": "https://G.example.test:443/", "orgs": ["acme"]{r1}}},
              "b": {{"type": "gitea", "url": "https://g.example.test", "orgs": ["other"]{r2}}}
            }}}}"#
        );
        let p = plan(&input, &wide("gitea", &["a", "b"]));
        assert_ne!(
            status(&p, "a"),
            ConnStatus::Refused,
            "{input}: {:#?}",
            p.items
        );
        assert_ne!(status(&p, "b"), ConnStatus::Refused, "{input}");
        // The two hosts are still named as one instance (canonical base URL).
        assert!(
            p.items.iter().any(|i| i.pointer == "/connections/b"
                && i.text.contains("reaches the same instance as connection a")),
            "{input}: {:#?}",
            p.items
        );
    }
}

/// A repository has one owner: connections whose owners are disjoint
/// cannot select the same one, so they are not refused; a side that may
/// select the whole instance meets every other.
#[test]
fn disjoint_owners_do_not_clash_and_the_whole_instance_meets_all() {
    let input = r#"{"connections": {
      "a": {"type": "gitea", "url": "https://g.example.test", "orgs": ["acme"], "revisions": {"branches": ["x"]}},
      "b": {"type": "gitea", "url": "https://g.example.test", "orgs": ["other"], "repos": ["third/web"]}
    }}"#;
    let p = plan(input, &wide("gitea", &["a", "b"]));
    assert_ne!(status(&p, "a"), ConnStatus::Refused, "{:#?}", p.items);
    assert_ne!(status(&p, "b"), ConnStatus::Refused);
    let input = r#"{"connections": {
      "a": {"type": "gitlab", "url": "https://gl.example.test", "groups": ["acme/sub"], "revisions": {"branches": ["x"]}},
      "b": {"type": "gitlab", "url": "https://gl.example.test", "all": true},
      "c": {"type": "gitlab", "url": "https://gl.example.test", "projects": ["other/p"], "revisions": {"branches": ["x"]}}
    }}"#;
    let mut a = Answers::default();
    for l in ["a", "b", "c"] {
        a.conn("gitlab", l).accept_wider_listing = true;
    }
    let p = plan(input, &a);
    assert_eq!(status(&p, "a"), ConnStatus::Refused, "{:#?}", p.items);
    assert_eq!(status(&p, "b"), ConnStatus::Refused);
    assert_eq!(status(&p, "c"), ConnStatus::Refused);
    assert!(clash_named(&p, "a", "b") && clash_named(&p, "c", "b"));
    // a and c (owners acme, other) do not meet each other.
    assert!(!clash_named(&p, "a", "c") && !clash_named(&p, "c", "a"));
}

#[test]
fn other_instances_and_other_kinds_do_not_clash() {
    let input = r#"{"connections": {
      "a": {"type": "gitea", "url": "https://g.example.test", "orgs": ["acme"], "revisions": {"branches": ["x"]}},
      "b": {"type": "gitea", "url": "https://g.example.test:8443", "orgs": ["acme"]},
      "c": {"type": "gitlab", "url": "https://g.example.test", "groups": ["acme"]}
    }}"#;
    let mut a = wide("gitea", &["a", "b"]);
    a.conn("gitlab", "c").accept_wider_listing = true;
    let p = plan(input, &a);
    for l in ["a", "b", "c"] {
        assert_ne!(status(&p, l), ConnStatus::Refused, "{l}: {:#?}", p.items);
    }
}

#[test]
fn plain_git_same_repository_with_different_revisions_is_refused() {
    let input = r#"{"connections": {
      "a": {"type": "git", "url": "https://git.example.test/team/x.git", "revisions": {"branches": ["main", "dev"]}},
      "b": {"type": "git", "url": "https://GIT.example.test:443/team/x", "revisions": {"branches": ["main"]}},
      "c": {"type": "git", "url": "https://git.example.test/team/y.git", "revisions": {"branches": ["dev"]}}
    }}"#;
    let p = plan(input, &Answers::default());
    assert_eq!(status(&p, "a"), ConnStatus::Refused);
    assert_eq!(status(&p, "b"), ConnStatus::Refused);
    assert!(clash_named(&p, "a", "b") && clash_named(&p, "b", "a"));
    assert_ne!(status(&p, "c"), ConnStatus::Refused);
    // With the same revisions, one repository, not refused.
    let input = r#"{"connections": {
      "a": {"type": "git", "url": "https://git.example.test/team/x.git", "revisions": {"branches": ["main"]}},
      "b": {"type": "git", "url": "https://git.example.test/team/x.git", "revisions": {"branches": ["main"]}}
    }}"#;
    let p = plan(input, &Answers::default());
    assert_ne!(status(&p, "a"), ConnStatus::Refused);
    assert_ne!(status(&p, "b"), ConnStatus::Refused);
    assert!(p.items.iter().any(|i| {
        i.text
            .contains("also named by another connection with the same revisions")
    }));
}

#[test]
fn azure_devops_clashes_per_organization() {
    let conn = |org: &str, rev: &str| {
        format!(
            r#"{{"type": "azuredevops", "deploymentType": "cloud", "token": {{"env": "T"}}, "orgs": ["{org}"]{rev}}}"#
        )
    };
    let rev = r#", "revisions": {"branches": ["release/*"]}"#;
    let input = format!(
        r#"{{"connections": {{"a": {}, "b": {}, "c": {}}}}}"#,
        conn("Contoso", rev),
        conn("contoso", ""),
        conn("fabrikam", "")
    );
    let p = plan(&input, &wide("azuredevops", &["a", "b", "c"]));
    assert_eq!(status(&p, "a"), ConnStatus::Refused);
    assert_eq!(status(&p, "b"), ConnStatus::Refused);
    assert_ne!(status(&p, "c"), ConnStatus::Refused, "{:#?}", p.items);
}

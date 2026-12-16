//! The permanent differential check of the importer against the source's
//! matcher (design `sb-import.md` §5.1.5, "Differential fixture").
//!
//! `tests/fixtures/sourcebot/differential/differential.tsv` holds, for
//! every generated pattern, which candidate names micromatch 4.0.8 matches
//! with no options (the call Sourcebot v5.1.16 makes). It is produced by
//! `generate.js` in that directory, a development-time tool outside the
//! build. For every pattern, on every host kind (exclusions) and for
//! branches and tags (refs), the importer is run with the pattern as its
//! own connection and the generated policy is evaluated with the real
//! policy matcher:
//! - rule 2 (never widen): a repository whose source string the pattern
//!   matches is excluded; a ref the generated include matches is matched
//!   by the source;
//! - rule 1 (nothing dropped silently): a repository the policy excludes
//!   but the source does not, and a ref the source matches but the policy
//!   does not, is covered by a report item that is not "exact";
//! - a pattern the grammar refuses generates nothing: its connection is
//!   refused (exclusions) or its ref pattern is dropped and named;
//! - round 6: whole lists too, and a list on which the source throws (an
//!   `error` row: an empty entry first, in the middle or last) refuses the
//!   connection at that entry; a list the source's schema rejects (a
//!   non-string entry) refuses the whole file.
//!
//! The model `glob::source_matches` is also checked against every accepted
//! row, as the reading the report's definite-loss check relies on.

use std::collections::BTreeMap;

use lanternfish_daemon::sbimport::glob::{self, Pat, source_matches};
use lanternfish_daemon::sbimport::{self, Answers, Class, ConnStatus, ErrorKind, Opts, Plan};
use lanternfish_scm::model::{HostId, HostRepoId, RepoKey, RepoMeta, Visibility};
use lanternfish_scm::policy::{Glob, PolicySet};

const FIXTURE: &str = include_str!("fixtures/sourcebot/differential/differential.tsv");
/// Connections per plan (the input bound is 1,000).
const BATCH: usize = 500;

/// (`repo` or `ref`, the pattern list, matched-name mask or `None` when the
/// call threw).
type Row = (&'static str, Vec<String>, Option<Vec<bool>>);

struct Fixture {
    repo_names: Vec<&'static str>,
    ref_names: Vec<&'static str>,
    /// (`repo` or `ref`, the pattern list, matched-name mask or `None`
    /// when the call threw). Single-pattern rows are lists of one.
    rows: Vec<Row>,
}

fn fixture() -> Fixture {
    let mut f = Fixture {
        repo_names: Vec::new(),
        ref_names: Vec::new(),
        rows: Vec::new(),
    };
    for line in FIXTURE.lines() {
        if let Some(rest) = line.strip_prefix("#names\t") {
            let mut it = rest.split('\t');
            let kind = it.next().unwrap();
            let names: Vec<&str> = it.collect();
            match kind {
                "repo" => f.repo_names = names,
                "ref" => f.ref_names = names,
                k => panic!("unknown names line {k}"),
            }
            continue;
        }
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let v: Vec<&str> = line.split('\t').collect();
        assert_eq!(v.len(), 3, "malformed row {line:?}");
        let (group, pats) = match v[0] {
            "repo" | "ref" => (v[0], vec![v[1].to_string()]),
            "repolist" => ("repo", serde_json::from_str(v[1]).unwrap()),
            "reflist" => ("ref", serde_json::from_str(v[1]).unwrap()),
            k => panic!("unknown row kind {k}"),
        };
        let n = if group == "repo" {
            f.repo_names.len()
        } else {
            f.ref_names.len()
        };
        let mask = (v[2] != "error").then(|| {
            let digits: Vec<u8> = v[2]
                .chars()
                .map(|c| c.to_digit(16).unwrap() as u8)
                .collect();
            assert_eq!(digits.len(), n.div_ceil(4), "{line:?}");
            (0..n)
                .map(|i| digits[i / 4] & (8 >> (i % 4)) != 0)
                .collect()
        });
        f.rows.push((group, pats, mask));
    }
    assert!(!f.repo_names.is_empty() && !f.ref_names.is_empty());
    f
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

fn plan(input: &str, a: &Answers) -> Plan {
    sbimport::plan(input.as_bytes(), a, &Opts::new("/etc/lanternfish/secrets"))
        .unwrap_or_else(|e| panic!("{e}"))
}

fn meta(host: &str, path: &str) -> Option<RepoMeta> {
    Some(RepoMeta {
        key: RepoKey::new(HostId::new(host).ok()?, HostRepoId::new(path).ok()?),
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
    })
}

/// One host kind of the exclusion check.
struct Kind {
    name: &'static str,
    /// The source type and its exclude field.
    ty: &'static str,
    field: &'static str,
    /// The connection body without `exclude` (a JSON object's members).
    body: &'static str,
    /// The host id of connection `label`.
    host: fn(&str) -> String,
    /// The (source string, lanternfish path) pairs this kind can have,
    /// from the fixture's names.
    cands: fn(&[&'static str]) -> Vec<(usize, String)>,
}

const OWN: [&str; 3] = ["a", "b", "x"];

fn segs(n: &str) -> Vec<&str> {
    n.split('/').collect()
}

fn kinds() -> Vec<Kind> {
    vec![
        Kind {
            name: "github",
            ty: "github",
            field: "repos",
            body: r#""type": "github", "orgs": ["a", "b", "x"]"#,
            host: |l| l.to_string(),
            // The configured owner is the lowercase login; the API's
            // canonical spelling may differ in case.
            cands: |ns| {
                ns.iter()
                    .enumerate()
                    .filter_map(|(i, n)| {
                        let s = segs(n);
                        let o = s[0].to_ascii_lowercase();
                        (s.len() == 2 && OWN.contains(&o.as_str()))
                            .then(|| (i, format!("{o}/{}", s[1])))
                    })
                    .collect()
            },
        },
        Kind {
            name: "gitea",
            ty: "gitea",
            field: "repos",
            body: r#""type": "gitea", "url": "https://gitea.example.test", "orgs": ["a", "b", "x"]"#,
            host: |l| l.to_string(),
            cands: |ns| {
                ns.iter()
                    .enumerate()
                    .filter(|(_, n)| {
                        let s = segs(n);
                        s.len() == 2 && OWN.contains(&s[0])
                    })
                    .map(|(i, n)| (i, n.to_string()))
                    .collect()
            },
        },
        Kind {
            name: "gitlab",
            ty: "gitlab",
            field: "projects",
            body: r#""type": "gitlab", "url": "https://gitlab.example.test", "groups": ["a", "b", "x"]"#,
            host: |l| l.to_string(),
            cands: |ns| {
                ns.iter()
                    .enumerate()
                    .filter(|(_, n)| {
                        let s = segs(n);
                        s.len() >= 2 && OWN.contains(&s[0])
                    })
                    .map(|(i, n)| (i, n.to_string()))
                    .collect()
            },
        },
        Kind {
            name: "gerrit",
            ty: "gerrit",
            field: "projects",
            body: r#""type": "gerrit", "url": "https://review.example.test""#,
            host: |l| l.to_string(),
            cands: |ns| {
                ns.iter()
                    .enumerate()
                    .map(|(i, n)| (i, n.to_string()))
                    .collect()
            },
        },
        Kind {
            name: "bbc",
            ty: "bitbucket",
            field: "repos",
            body: r#""type": "bitbucket", "deploymentType": "cloud", "workspaces": ["a", "b", "x"]"#,
            host: |l| l.to_string(),
            // The source string is workspace/KEY/slug; lanternfish's path
            // has the configured (lowercase) workspace and no key. A project
            // key starts with a letter (Bitbucket's rule), never a dot.
            cands: |ns| {
                ns.iter()
                    .enumerate()
                    .filter_map(|(i, n)| {
                        let s = segs(n);
                        let w = s[0].to_ascii_lowercase();
                        (s.len() == 3
                            && OWN.contains(&w.as_str())
                            && s[1].starts_with(|c: char| c.is_ascii_alphabetic()))
                        .then(|| (i, format!("{w}/{}", s[2])))
                    })
                    .collect()
            },
        },
        Kind {
            name: "ado-repos",
            ty: "azuredevops",
            field: "repos",
            body: r#""type": "azuredevops", "token": {"env": "ADO"}, "deploymentType": "cloud", "orgs": ["contoso"]"#,
            host: |l| format!("{l}-contoso"),
            // lanternfish never fetches an ADO name starting with `.`.
            cands: |ns| {
                ns.iter()
                    .enumerate()
                    .filter(|(_, n)| {
                        let s = segs(n);
                        s.len() == 2 && s.iter().all(|x| !x.starts_with('.'))
                    })
                    .map(|(i, n)| (i, n.to_string()))
                    .collect()
            },
        },
        Kind {
            name: "ado-projects",
            ty: "azuredevops",
            field: "projects",
            body: r#""type": "azuredevops", "token": {"env": "ADO"}, "deploymentType": "cloud", "orgs": ["contoso"]"#,
            host: |l| format!("{l}-contoso"),
            // Source string: the project (a one-segment name); the
            // lanternfish path: a repository in it.
            cands: |ns| {
                let mut out = Vec::new();
                for (i, n) in ns.iter().enumerate() {
                    if n.contains('/') || n.starts_with('.') {
                        continue;
                    }
                    for r in ["a", "x"] {
                        out.push((i, format!("{n}/{r}")));
                    }
                }
                out
            },
        },
    ]
}

fn answers(k: &Kind, labels: &[String]) -> Answers {
    let mut a = Answers::default();
    for l in labels {
        let c = a.conn(k.ty, l);
        c.accept_wider_listing = true;
        if k.ty == "github" {
            c.orgs = OWN
                .iter()
                .enumerate()
                .map(|(i, o)| (o.to_string(), i as i64 + 1))
                .collect();
        }
        if k.ty == "gerrit" {
            c.username = Some("lf".into());
        }
    }
    a
}

#[derive(Default, Debug)]
struct Tally {
    patterns: usize,
    accepted: usize,
    refused: usize,
    dead: usize,
    pairs: usize,
    source_matches: usize,
    over_named: usize,
    host_refused: usize,
    lists: usize,
    errors: usize,
}

/// The exclusion differential, every repo row on every kind.
#[test]
fn exclusions_agree_with_the_source_on_every_generated_pattern() {
    let f = fixture();
    let rows: Vec<_> = f.rows.iter().filter(|r| r.0 == "repo").collect();
    let mut problems: Vec<String> = Vec::new();
    let mut tallies = BTreeMap::new();
    for k in kinds() {
        let cands = (k.cands)(&f.repo_names);
        let mut t = Tally::default();
        for chunk in rows.chunks(BATCH) {
            let labels: Vec<String> = (0..chunk.len()).map(|i| format!("c{i}")).collect();
            let conns: Vec<String> = chunk
                .iter()
                .zip(&labels)
                .map(|(r, l)| {
                    let list: Vec<String> = r.1.iter().map(|x| json_str(x)).collect();
                    format!(
                        r#""{l}": {{{}, "exclude": {{"{}": [{}]}}}}"#,
                        k.body,
                        k.field,
                        list.join(", ")
                    )
                })
                .collect();
            let input = format!(r#"{{"connections": {{{}}}}}"#, conns.join(", "));
            let p = plan(&input, &answers(&k, &labels));
            for (r, l) in chunk.iter().zip(&labels) {
                t.patterns += 1;
                let pats = &r.1;
                let one = pats.len() == 1;
                if !one {
                    t.lists += 1;
                }
                let ptrs: Vec<String> = (0..pats.len())
                    .map(|j| format!("/connections/{l}/exclude/{}/{j}", k.field))
                    .collect();
                let items: Vec<_> = p
                    .for_conn(l)
                    .filter(|i| ptrs.contains(&i.pointer))
                    .collect();
                let status = p.conns.iter().find(|c| &c.label == l).unwrap().status;
                let host = (k.host)(l);
                let Some(mask) = &r.2 else {
                    // The source throws: its sync fails, nothing of the
                    // connection is indexed. The importer must refuse the
                    // connection at the empty entry, never drop it.
                    t.errors += 1;
                    let at = pats.iter().position(|x| x.is_empty());
                    let named = at.is_some_and(|j| {
                        items.iter().any(|i| {
                            i.pointer == ptrs[j]
                                && i.class == Class::Refused
                                && i.text.contains("an empty string in")
                        })
                    });
                    if status != ConnStatus::Refused || p.host(&host).is_some() || !named {
                        problems.push(format!(
                            "{}: {pats:?} throws in the source but the connection is not refused at its empty entry",
                            k.name
                        ));
                    }
                    continue;
                };
                let checked: Result<Vec<Pat>, _> = pats.iter().map(|x| Pat::check(x)).collect();
                let Ok(pps) = checked else {
                    // A refused entry refuses the connection: nothing is
                    // generated.
                    t.refused += 1;
                    if status != ConnStatus::Refused || p.host(&host).is_some() {
                        problems.push(format!(
                            "{}: refused pattern in {pats:?} not refused",
                            k.name
                        ));
                    }
                    continue;
                };
                t.accepted += 1;
                let dead = one && items.iter().any(|i| i.text.contains("dead pattern"));
                if dead {
                    t.dead += 1;
                }
                // The importer's model of the source agrees with it.
                if one {
                    for &(i, _) in &cands {
                        let name = f.repo_names[i];
                        if source_matches(&pps[0], name, false) != mask[i] {
                            problems.push(format!(
                                "{}: source_matches({:?}, {name:?}) disagrees with micromatch",
                                k.name, pats[0]
                            ));
                        }
                    }
                }
                let Some(h) = p.host(&host) else {
                    // A host left with nothing: refused and named.
                    t.host_refused += 1;
                    if !items.iter().any(|i| i.class == Class::Refused) {
                        problems.push(format!("{}: {pats:?}: no host and no refusal", k.name));
                    }
                    continue;
                };
                let set = PolicySet::compile(&h.policy).unwrap();
                let texts: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
                let classes: Vec<Class> = items.iter().map(|i| i.class).collect();
                let host_item = |needle: &str| {
                    p.for_conn(l).any(|i| {
                        i.pointer == format!("/connections/{l}/exclude")
                            && i.class == Class::PossibleFalseNegative
                            && i.text.contains(needle)
                            && ptrs.iter().any(|x| i.text.contains(x.as_str()))
                    })
                };
                for (i, path) in &cands {
                    let Some(m) = meta(&host, path) else { continue };
                    let pol = &set.select(&m).name;
                    if pol == "sb-not-selected" {
                        continue;
                    }
                    t.pairs += 1;
                    let s = mask[*i];
                    let l_ex = pol == "sb-excluded";
                    if s {
                        t.source_matches += 1;
                        if dead {
                            problems.push(format!(
                                "{}: {pats:?} called dead but the source matches {:?}",
                                k.name, f.repo_names[*i]
                            ));
                        }
                    }
                    if s && !l_ex {
                        problems.push(format!(
                            "WIDEN {}: {pats:?} source matches {:?}, lanternfish indexes {path} ({pol})",
                            k.name, f.repo_names[*i]
                        ));
                    }
                    if l_ex && !s {
                        t.over_named += 1;
                        let named = classes.iter().any(|c| {
                            matches!(
                                c,
                                Class::PossibleFalseNegative
                                    | Class::FalseNegative
                                    | Class::Refused
                            )
                        });
                        let src = f.repo_names[*i];
                        let case_ok = texts.iter().any(|t| t.contains("except for letter case"))
                            && pps.iter().any(|pp| source_matches(pp, src, true))
                            && host_item("letter case");
                        let dot_ok = texts
                            .iter()
                            .any(|t| t.contains("names starting with a dot"))
                            && path.split('/').any(|x| x.starts_with('.'))
                            && host_item("starts with a dot");
                        if !(named || case_ok || dot_ok) {
                            problems.push(format!(
                                "SILENT {}: {pats:?} excludes {path} (source {src:?} not matched); items {texts:?}",
                                k.name
                            ));
                        }
                    }
                }
            }
        }
        tallies.insert(k.name, t);
    }
    eprintln!("{tallies:#?}");
    problems.sort();
    problems.dedup();
    assert!(
        problems.is_empty(),
        "{} disagreements:\n{}",
        problems.len(),
        problems
            .iter()
            .take(60)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    // The enumeration must reach every kind with matches, refusals and
    // over-exclusions, or the check proves little.
    for (k, t) in &tallies {
        assert!(t.accepted > 1000 && t.refused > 500, "{k}: {t:?}");
        assert!(t.source_matches > 300 && t.over_named > 200, "{k}: {t:?}");
        assert!(t.lists >= 1500 && t.errors > 300, "{k}: {t:?}");
    }
}

/// The ref differential: every ref row as a branch and as a tag pattern.
#[test]
fn refs_agree_with_the_source_on_every_generated_pattern() {
    let f = fixture();
    let rows: Vec<_> = f.rows.iter().filter(|r| r.0 == "ref").collect();
    let mut problems: Vec<String> = Vec::new();
    let (mut accepted, mut refused, mut translated, mut pairs, mut matches) = (0, 0, 0, 0, 0);
    let (mut lists, mut errors) = (0, 0);
    for chunk in rows.chunks(BATCH) {
        let labels: Vec<String> = (0..chunk.len()).map(|i| format!("c{i}")).collect();
        let conns: Vec<String> = chunk
            .iter()
            .zip(&labels)
            .map(|(r, l)| {
                let p: Vec<String> = r.1.iter().map(|x| json_str(x)).collect();
                let p = p.join(", ");
                format!(
                    // One instance per connection: two connections with
                    // different revisions on one instance are refused (§5.1.1).
                    r#""{l}": {{"type": "gitea", "url": "https://{l}.gitea.example.test", "orgs": ["acme"],
                      "revisions": {{"branches": [{p}], "tags": [{p}]}}}}"#
                )
            })
            .collect();
        let input = format!(r#"{{"connections": {{{}}}}}"#, conns.join(", "));
        let mut a = Answers::default();
        for l in &labels {
            a.conn("gitea", l).accept_wider_listing = true;
        }
        let p = plan(&input, &a);
        for (r, l) in chunk.iter().zip(&labels) {
            let pats = &r.1;
            if pats.len() > 1 {
                lists += 1;
            }
            let Some(mask) = &r.2 else {
                // The source throws for every repository (branches): the
                // connection is refused at the empty entry, never dropped.
                errors += 1;
                let at = pats.iter().position(|x| x.is_empty());
                let named = at.is_some_and(|j| {
                    p.for_conn(l).any(|i| {
                        i.pointer == format!("/connections/{l}/revisions/branches/{j}")
                            && i.class == Class::Refused
                            && i.text.contains("an empty string in revisions.branches")
                    })
                });
                let status = p.conns.iter().find(|c| &c.label == l).unwrap().status;
                if status != ConnStatus::Refused || p.host(l).is_some() || !named {
                    problems.push(format!(
                        "{pats:?} throws in the source but the connection is not refused at its empty entry"
                    ));
                }
                continue;
            };
            let h = p.host(l).unwrap_or_else(|| {
                panic!(
                    "{pats:?}: no host: {:#?}",
                    p.for_conn(l).collect::<Vec<_>>()
                )
            });
            let include: Vec<&String> = h
                .policy
                .policy
                .iter()
                .find(|s| s.name == "sb-selected")
                .unwrap()
                .refs
                .include
                .iter()
                .filter(|g| g.as_str() != "@default")
                .collect();
            // Accepted: inside the grammar and translatable as a ref.
            let ok: Vec<bool> = pats
                .iter()
                .map(|x| {
                    Pat::check(x)
                        .and_then(|pp| glob::ref_glob("refs/heads/", &pp))
                        .is_ok()
                })
                .collect();
            if ok.iter().all(|x| *x) {
                accepted += 1;
            } else {
                refused += 1;
            }
            for (field, prefix) in [("branches", "refs/heads/"), ("tags", "refs/tags/")] {
                let dropped: Vec<bool> = (0..pats.len())
                    .map(|j| {
                        let ptr = format!("/connections/{l}/revisions/{field}/{j}");
                        p.for_conn(l)
                            .any(|i| i.pointer == ptr && i.class == Class::FalseNegative)
                    })
                    .collect();
                let globs: Vec<Glob> = include
                    .iter()
                    .filter(|g| g.starts_with(prefix))
                    .map(|g| Glob::parse(g).unwrap())
                    .collect();
                // A refused entry is dropped and named; an accepted one is
                // not dropped.
                for (j, x) in pats.iter().enumerate() {
                    if ok[j] == dropped[j] {
                        problems.push(format!(
                            "{field}: entry {x:?} of {pats:?}: accepted {} but dropped {}",
                            ok[j], dropped[j]
                        ));
                    }
                }
                if ok.iter().all(|x| !*x) && !globs.is_empty() {
                    problems.push(format!("{field}: refused {pats:?} generated {globs:?}"));
                    continue;
                }
                if !globs.is_empty() {
                    translated += 1;
                }
                for (i, n) in f.ref_names.iter().enumerate() {
                    pairs += 1;
                    let s = mask[i];
                    matches += usize::from(s);
                    let full = format!("{prefix}{n}");
                    let l_in = globs.iter().any(|g| g.matches(&full));
                    if l_in && !s {
                        problems.push(format!(
                            "WIDEN {field} {pats:?} indexes {n} (source does not)"
                        ));
                    }
                    if s && !l_in && !dropped.iter().any(|d| *d) {
                        problems.push(format!("SILENT {field} {pats:?} loses {n} unnamed"));
                    }
                }
            }
        }
    }
    eprintln!(
        "ref rows: {accepted} all-accepted, {refused} with a refused entry, {lists} lists, \
         {errors} throwing; {translated} translated (per field); {pairs} (field, row, name) \
         pairs, {matches} source matches"
    );
    problems.sort();
    problems.dedup();
    assert!(
        problems.is_empty(),
        "{} disagreements:\n{}",
        problems.len(),
        problems
            .iter()
            .take(60)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(accepted > 500 && translated > 1500 && refused > 500 && matches > 5000);
    assert!(
        lists >= 600 && errors > 100,
        "{lists} lists, {errors} errors"
    );
}

/// Lists the source's schema rejects refuse the whole file (exit 1): a
/// non-string entry beside every 10th generated pattern, in each list the
/// differential uses, first and last.
#[test]
fn schema_invalid_lists_refuse_the_file() {
    let f = fixture();
    let mut n = 0;
    for (i, r) in f
        .rows
        .iter()
        .enumerate()
        .filter(|(i, r)| i % 10 == 0 && r.1.len() == 1)
    {
        let p = json_str(&r.1[0]);
        let bad = ["1", "null", "{}", "[]", "true"][i % 5];
        for list in [format!("[{p}, {bad}]"), format!("[{bad}, {p}]")] {
            let body = if r.0 == "repo" {
                format!(
                    r#""type": "gitlab", "url": "https://gl.example.test", "groups": ["a"], "exclude": {{"projects": {list}}}"#
                )
            } else {
                format!(
                    r#""type": "gitea", "url": "https://gitea.example.test", "orgs": ["acme"], "revisions": {{"tags": {list}}}"#
                )
            };
            let input = format!(r#"{{"connections": {{"c": {{{body}}}}}}}"#);
            let e = sbimport::plan(
                input.as_bytes(),
                &Answers::default(),
                &Opts::new("/etc/lanternfish/secrets"),
            )
            .err()
            .unwrap_or_else(|| panic!("{input}: accepted"));
            assert_eq!(e.kind(), ErrorKind::Schema, "{input}: {e}");
            n += 1;
        }
    }
    assert!(n > 2000, "{n}");
}

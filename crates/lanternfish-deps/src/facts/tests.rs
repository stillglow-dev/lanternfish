//! Build-facts tests: the §5.3 selector, the Maven and Gradle resolvers on
//! synthetic fixtures (design §9c), and hidden-equals-absent leak checks
//! (design §9d).

use std::collections::BTreeMap;

use super::maven::{MavenCorpus, MavenSnapshot};
use super::*;
use crate::parser::{FileKind, Limits, SourceFile};

// ------------------------------------------------------------ helpers

fn snap(repo: &str, rf: &str) -> SnapshotId {
    SnapshotId {
        repo_id: repo.to_string(),
        ref_name: rf.to_string(),
        commit: format!("c-{repo}-{rf}"),
    }
}

fn files(spec: &[(&str, &str)]) -> Vec<SourceFile> {
    spec.iter()
        .map(|(p, t)| SourceFile {
            path: (*p).to_string(),
            blob_oid: format!("b{:x}", fxhash(p, t)),
            kind: FileKind::Manifest,
            bytes: t.as_bytes().to_vec(),
        })
        .collect()
}

fn fxhash(p: &str, t: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in p.bytes().chain(t.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

type Spec<'a> = (&'a str, &'a str, Vec<(&'a str, &'a str)>);

fn maven_snaps(spec: &[Spec<'_>]) -> Vec<MavenSnapshot> {
    spec.iter()
        .map(|(repo, rf, fs)| {
            MavenSnapshot::from_files(&snap(repo, rf), &files(fs), &Limits::DEFAULT)
        })
        .collect()
}

fn module_facts(snaps: &[MavenSnapshot], repo: &str, rf: &str, path: &str) -> ModuleFacts {
    let c = MavenCorpus::new(snaps, &Limits::DEFAULT);
    let si = snaps
        .iter()
        .position(|s| s.snapshot.repo_id == repo && s.snapshot.ref_name == rf)
        .expect("snapshot");
    c.resolve_snapshot(si)
        .into_iter()
        .find(|m| m.manifest_path == path)
        .expect("module")
}

fn fact<'a>(m: &'a ModuleFacts, name: &str, role: Role) -> &'a Fact {
    m.facts
        .iter()
        .find(|f| f.name == name && f.role == role && f.condition.is_none())
        .unwrap_or_else(|| panic!("no {role:?} fact {name}: {:#?}", names(m)))
}

fn names(m: &ModuleFacts) -> Vec<(String, Role, Option<String>)> {
    m.facts
        .iter()
        .map(|f| (f.name.clone(), f.role, f.condition.clone()))
        .collect()
}

fn build(m: &ModuleFacts, f: &Fact) -> Selection {
    select_all(&m.sources, f, Slot::Build).expect("selection")
}

/// Every visible fact of a module, rendered, for byte comparison.
fn rendered(m: &ModuleFacts, vis: &dyn Fn(&str, &str) -> bool) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for f in &m.facts {
        for slot in [Slot::Build, Slot::Declared] {
            if let Some(s) = select(&m.sources, f, slot, vis) {
                out.insert(
                    format!(
                        "{} {:?} {:?} {:?} {}",
                        f.name,
                        f.role,
                        f.scope,
                        f.condition,
                        slot.as_str()
                    ),
                    serde_json::to_string(&s).expect("json"),
                );
            }
        }
    }
    out
}

/// Hidden equals absent: the module's facts over the full corpus for a
/// principal who cannot see `hidden`, against the facts over the corpus
/// without `hidden`, every snapshot visible.
fn assert_hidden_equals_absent(
    spec: &[Spec<'_>],
    repo: &str,
    rf: &str,
    path: &str,
    hidden: &dyn Fn(&str, &str) -> bool,
) -> BTreeMap<String, String> {
    let full = maven_snaps(spec);
    let m_full = module_facts(&full, repo, rf, path);
    let vis = |r: &str, f: &str| !hidden(r, f);
    let seen = rendered(&m_full, &vis);
    let absent_spec: Vec<Spec<'_>> = spec
        .iter()
        .filter(|(r, f, _)| !hidden(r, f))
        .cloned()
        .collect();
    let part = maven_snaps(&absent_spec);
    let m_part = module_facts(&part, repo, rf, path);
    let all = rendered(&m_part, &|_, _| true);
    assert_eq!(seen, all, "hidden != absent");
    seen
}

// ------------------------------------------------------------ selector

fn local_src(seq: u32) -> Source {
    Source {
        seq,
        kind: if seq == 0 {
            SourceKind::SelfModule
        } else {
            SourceKind::Parent
        },
        blocking: true,
        local: true,
        ga: None,
        version: None,
        cite: Cite::new(
            &snap("me", "refs/heads/main"),
            "pom.xml",
            Some(seq + 1),
            "b",
        ),
        publishers: Vec::new(),
        under: None,
        notes: Vec::new(),
    }
}

fn cross_src(seq: u32, kind: SourceKind, blocking: bool, pubs: &[&str]) -> Source {
    Source {
        seq,
        kind,
        blocking,
        local: false,
        ga: Some(format!("org.x:src{seq}")),
        version: Some("1.0".into()),
        cite: Cite::new(
            &snap("me", "refs/heads/main"),
            "pom.xml",
            Some(100 + seq),
            "b",
        ),
        publishers: pubs
            .iter()
            .map(|r| Publisher {
                repo_id: (*r).to_string(),
                ref_name: "refs/tags/v1.0".into(),
                at: Cite::new(&snap(r, "refs/tags/v1.0"), "pom.xml", Some(1), "p"),
                notes: Vec::new(),
            })
            .collect(),
        under: None,
        notes: Vec::new(),
    }
}

fn cand(rank: u32, tie: u32, v: &str, kind: ValueKind) -> Candidate {
    Candidate {
        slot: Slot::Build,
        rank,
        tie,
        value: Some(v.to_string()),
        kind,
        source: "managed".into(),
        reason: None,
        hops: vec![Hop::new(
            "managed_entry",
            Cite::new(
                &snap(&format!("r{rank}t{tie}"), "x"),
                "pom.xml",
                Some(rank),
                "b",
            ),
        )],
        needs: Vec::new(),
        scope: None,
    }
}

fn managed_fact(cands: Vec<Candidate>, combine: Combine) -> Fact {
    Fact {
        ecosystem: Ecosystem::Maven,
        name: "g:x".into(),
        scope: Scope::Compile,
        condition: None,
        role: Role::Managed,
        check: CheckKind::Agree,
        combine,
        declared_at: None,
        candidates: cands,
        notes: Vec::new(),
    }
}

#[test]
fn selector_blocking_unknown_source_stops_the_walk() {
    // self(0) silent, bom#1 unknown, bom#2 manages X: answer is #1's reason.
    let sources = vec![
        local_src(0),
        cross_src(1, SourceKind::Bom, true, &[]),
        cross_src(2, SourceKind::Bom, true, &["b2"]),
    ];
    let f = managed_fact(vec![cand(2, 1, "1.0", ValueKind::Exact)], Combine::First);
    let s = select_all(&sources, &f, Slot::Build).expect("exists");
    assert_eq!(s.kind, ValueKind::Unresolved);
    assert_eq!(s.reason.as_deref(), Some("external_bom org.x:src1:1.0"));
    assert_eq!(s.hops.first().map(|h| h.at.line), Some(Some(101)));
}

#[test]
fn selector_non_blocking_unknown_continues_with_a_note() {
    let sources = vec![
        local_src(0),
        cross_src(1, SourceKind::Platform, false, &[]),
        cross_src(2, SourceKind::Platform, false, &["p2"]),
    ];
    let f = managed_fact(
        vec![
            cand(0, 0, ">=1.2", ValueKind::Range),
            cand(2, 1, ">=1.5", ValueKind::Range),
        ],
        Combine::MaxLowerBound,
    );
    let s = select_all(&sources, &f, Slot::Build).expect("exists");
    assert_eq!(s.kind, ValueKind::Range);
    assert_eq!(s.value.as_deref(), Some(">=1.5"));
    assert_eq!(s.notes, ["unknown_platform org.x:src1:1.0"]);
}

/// The highest minimum does not depend on the order in which they are found,
/// also where Gradle's rule does not order two of them (`RC` and `rc`).
#[test]
fn the_highest_minimum_is_the_same_in_every_order() {
    let of = |values: &[&str]| {
        let texts: Vec<String> = values.iter().map(|v| format!(">={v}")).collect();
        let cands = texts.iter().map(|v| cand(0, 0, v, ValueKind::Range));
        let f = managed_fact(cands.collect(), Combine::MaxLowerBound);
        let s = select_all(&[local_src(0)], &f, Slot::Build).expect("exists");
        s.value.expect("a value")
    };
    for (values, want) in [
        (
            ["1.0-RC-5", "1.0-rc-2", "1.0-RC-7"],
            ">=1.0-RC-7, >=1.0-rc-2",
        ),
        (["1.0-RC-5", "1.0-rc-2", "1.0"], ">=1.0"),
        (["1.0.0.SP1", "1.0.0", "0.9"], ">=1.0.0"),
        (["1.0", "latest", "0.9"], ">=1.0, >=latest"),
    ] {
        let [a, b, c] = values;
        for turned in [
            [a, b, c],
            [a, c, b],
            [b, a, c],
            [b, c, a],
            [c, a, b],
            [c, b, a],
        ] {
            assert_eq!(of(&turned), want, "{turned:?}");
        }
    }
}

#[test]
fn selector_known_silent_source_is_skipped_and_walk_can_end() {
    let sources = vec![
        local_src(0),
        cross_src(1, SourceKind::Bom, true, &["b1"]),
        cross_src(2, SourceKind::Bom, true, &["b2"]),
    ];
    let f = managed_fact(vec![cand(2, 1, "2.0", ValueKind::Exact)], Combine::First);
    let s = select_all(&sources, &f, Slot::Build).expect("exists");
    assert_eq!(s.value.as_deref(), Some("2.0"));
    // A direct fact with nothing supplying a version ends with no_version.
    let mut d = managed_fact(Vec::new(), Combine::First);
    d.role = Role::Direct;
    d.declared_at = Some(local_src(0).cite);
    let s = select_all(&sources, &d, Slot::Build).expect("direct facts exist");
    assert_eq!(s.reason.as_deref(), Some("no_version"));
    // A managed fact with no candidate at all does not exist.
    assert!(
        select_all(
            &sources,
            &managed_fact(Vec::new(), Combine::First),
            Slot::Build
        )
        .is_none()
    );
}

#[test]
fn selector_ties_equal_agree_and_unequal_are_ambiguous() {
    let sources = vec![
        local_src(0),
        cross_src(1, SourceKind::Bom, true, &["fa", "fb"]),
    ];
    let eq = managed_fact(
        vec![
            cand(1, 1, "1.0", ValueKind::Exact),
            cand(1, 2, "1.0", ValueKind::Exact),
        ],
        Combine::First,
    );
    let s = select_all(&sources, &eq, Slot::Build).expect("exists");
    assert_eq!(s.value.as_deref(), Some("1.0"));
    assert_eq!(s.also.len(), 1, "the other publisher is cited: {s:?}");
    let ne = managed_fact(
        vec![
            cand(1, 1, "1.0", ValueKind::Exact),
            cand(1, 2, "2.0", ValueKind::Exact),
        ],
        Combine::First,
    );
    let s = select_all(&sources, &ne, Slot::Build).expect("exists");
    assert_eq!(s.reason.as_deref(), Some("ambiguous_source"));
    // One publisher manages X, the other does not: also ambiguous.
    let one = managed_fact(vec![cand(1, 1, "1.0", ValueKind::Exact)], Combine::First);
    let s = select_all(&sources, &one, Slot::Build).expect("exists");
    assert_eq!(s.reason.as_deref(), Some("ambiguous_source"));
    // With fork b hidden, the visible fork's value stands (leak case 3).
    let vis = |r: &str, _: &str| r != "fb";
    let s = select(&sources, &ne, Slot::Build, &vis).expect("exists");
    assert_eq!(s.value.as_deref(), Some("1.0"));
    assert!(s.also.is_empty());
}

#[test]
fn selector_needs_on_an_unknown_source_answer_as_that_source() {
    // Self's own entry takes its version from parent#1's property.
    let sources = vec![local_src(0), cross_src(1, SourceKind::Parent, true, &["p"])];
    let mut c = cand(0, 0, "1.0", ValueKind::Exact);
    c.needs = vec![(1, 1)];
    let f = managed_fact(vec![c], Combine::First);
    assert_eq!(
        select_all(&sources, &f, Slot::Build).and_then(|s| s.value),
        Some("1.0".into())
    );
    let hidden = select(&sources, &f, Slot::Build, &|r, _| r != "p").expect("exists");
    let absent_src = vec![local_src(0), cross_src(1, SourceKind::Parent, true, &[])];
    let absent = managed_fact(
        vec![{
            let mut u = absent_src[1].unknown_candidate(Slot::Build, 0);
            u.tie = 0;
            u
        }],
        Combine::First,
    );
    let absent = select_all(&absent_src, &absent, Slot::Build).expect("exists");
    assert_eq!(hidden, absent);
    assert_eq!(
        hidden.reason.as_deref(),
        Some("external_parent org.x:src1:1.0")
    );
}

/// The two planted mutants of design §9d.8, as alternative selectors.
fn mutant_no_eligibility(sources: &[Source], f: &Fact) -> Option<Selection> {
    // Ignores visibility: sees every publisher.
    select_all(sources, f, Slot::Build)
}

fn mutant_fall_through(
    sources: &[Source],
    f: &Fact,
    vis: &dyn Fn(&str, &str) -> bool,
) -> Option<Selection> {
    // Drops unknown sources instead of stopping at them.
    let kept: Vec<Source> = sources
        .iter()
        .filter(|s| s.local || s.publishers.iter().any(|p| vis(&p.repo_id, &p.ref_name)))
        .cloned()
        .collect();
    select(&kept, f, Slot::Build, vis)
}

// ------------------------------------------------------------ property test

/// A small deterministic PRNG (no new dependency).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
}

#[test]
fn selector_hidden_equals_absent_on_random_corpora() {
    let mut rng = Lcg(0x5eed_b0f5);
    let repos = ["ra", "rb", "rc", "rd", "re"];
    for _round in 0..400 {
        // Random sources: self, then 1..5 cross sources with 0..3 publishers.
        let n = 1 + rng.below(5) as u32;
        let mut pubs_of: Vec<Vec<&str>> = Vec::new();
        let mut sources = vec![local_src(0)];
        for seq in 1..=n {
            let k = rng.below(4) as usize;
            let mut ps: Vec<&str> = Vec::new();
            for _ in 0..k {
                let r = repos[rng.below(repos.len() as u64) as usize];
                if !ps.contains(&r) {
                    ps.push(r);
                }
            }
            ps.sort();
            let kind = if rng.below(3) == 0 {
                SourceKind::Platform
            } else {
                SourceKind::Bom
            };
            let blocking = kind == SourceKind::Bom;
            sources.push(cross_src(seq, kind, blocking, &ps));
            pubs_of.push(ps);
        }
        // Random candidates per (source, publisher repo).
        let combine = if rng.below(2) == 0 {
            Combine::First
        } else {
            Combine::MaxLowerBound
        };
        let mut by_repo: Vec<(u32, &str, String, ValueKind)> = Vec::new();
        if rng.below(2) == 0 {
            by_repo.push((0, "", format!("1.{}", rng.below(5)), ValueKind::Range));
        }
        for (i, ps) in pubs_of.iter().enumerate() {
            for r in ps {
                if rng.below(2) == 0 {
                    let kind = if rng.below(3) == 0 {
                        ValueKind::Exact
                    } else {
                        ValueKind::Range
                    };
                    by_repo.push(((i + 1) as u32, r, format!("1.{}", rng.below(5)), kind));
                }
            }
        }
        let hidden: Vec<&str> = repos
            .iter()
            .copied()
            .filter(|_| rng.below(3) == 0)
            .collect();
        let mk = |sources: &[Source]| -> Fact {
            let mut cands = Vec::new();
            for (seq, r, v, kind) in &by_repo {
                let tie = if *seq == 0 {
                    Some(0)
                } else {
                    sources
                        .iter()
                        .find(|s| s.seq == *seq)
                        .and_then(|s| s.publishers.iter().position(|p| p.repo_id == *r))
                        .map(|k| k as u32 + 1)
                };
                if let Some(tie) = tie {
                    let mut c = cand(*seq, tie, v, *kind);
                    c.hops = vec![Hop::new(
                        "managed_entry",
                        Cite::new(
                            &snap(if r.is_empty() { "me" } else { r }, "x"),
                            "p",
                            Some(*seq),
                            "b",
                        ),
                    )];
                    cands.push(c);
                }
            }
            managed_fact(cands, combine)
        };
        let full_fact = mk(&sources);
        let vis = |r: &str, _: &str| !hidden.contains(&r);
        let seen = select(&sources, &full_fact, Slot::Build, &vis);
        let absent_sources: Vec<Source> = sources
            .iter()
            .map(|s| {
                let mut s = s.clone();
                s.publishers
                    .retain(|p| !hidden.contains(&p.repo_id.as_str()));
                s
            })
            .collect();
        let absent_fact = mk(&absent_sources);
        let want = select_all(&absent_sources, &absent_fact, Slot::Build);
        assert_eq!(
            seen, want,
            "round sources={sources:#?} cands={by_repo:?} hidden={hidden:?}"
        );
    }
}

// ------------------------------------------------------------ Maven fixtures

const P_ROOT: &str = r#"<project>
  <groupId>org.acme</groupId><artifactId>root</artifactId><version>1.0</version>
  <packaging>pom</packaging>
  <properties>
    <codec.version>1.15</codec.version>
  </properties>
</project>"#;

const P_MID: &str = r#"<project>
  <parent><groupId>org.acme</groupId><artifactId>root</artifactId><version>1.0</version></parent>
  <artifactId>mid</artifactId>
  <packaging>pom</packaging>
  <properties>
    <lang.version>3.12</lang.version>
  </properties>
</project>"#;

const P_LEAF: &str = r#"<project>
  <parent><groupId>org.acme</groupId><artifactId>mid</artifactId><version>1.0</version></parent>
  <artifactId>leaf</artifactId>
  <dependencies>
    <dependency><groupId>org.example</groupId><artifactId>codec</artifactId><version>${codec.version}</version></dependency>
    <dependency><groupId>org.example</groupId><artifactId>lang</artifactId><version>${lang.version}</version></dependency>
    <dependency><groupId>org.example</groupId><artifactId>nope</artifactId><version>${nope.version}</version></dependency>
    <dependency><groupId>org.example</groupId><artifactId>ranged</artifactId><version>[1.2,2.0)</version></dependency>
    <dependency><groupId>org.example</groupId><artifactId>latest</artifactId><version>LATEST</version></dependency>
    <dependency><groupId>org.example</groupId><artifactId>me</artifactId><version>${project.version}</version></dependency>
  </dependencies>
</project>"#;

#[test]
fn maven_property_through_a_two_level_parent_chain() {
    let spec: Vec<Spec<'_>> = vec![(
        "acme",
        "refs/heads/main",
        vec![
            ("pom.xml", P_ROOT),
            ("mid/pom.xml", P_MID),
            ("mid/leaf/pom.xml", P_LEAF),
        ],
    )];
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "acme", "refs/heads/main", "mid/leaf/pom.xml");
    let s = build(&m, fact(&m, "org.example:codec", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some("1.15"), ValueKind::Exact)
    );
    // declares hop, then the property hop in the root POM (two levels up).
    let roles: Vec<&str> = s.hops.iter().map(|h| h.role.as_str()).collect();
    assert_eq!(roles, ["declares", "property"]);
    assert_eq!(s.hops[1].at.render(), "acme@main:pom.xml#L5");
    assert_eq!(s.hops[1].note.as_deref(), Some("codec.version=1.15"));
    let s = build(&m, fact(&m, "org.example:lang", Role::Direct));
    assert_eq!(s.value.as_deref(), Some("3.12"));
    assert_eq!(s.hops[1].at.render(), "acme@main:mid/pom.xml#L6");
    // Near-miss: a property defined nowhere.
    let s = build(&m, fact(&m, "org.example:nope", Role::Direct));
    assert_eq!(s.kind, ValueKind::Unresolved);
    assert_eq!(
        s.reason.as_deref(),
        Some("external_property ${nope.version}")
    );
    // Range and dynamic versions.
    let s = build(&m, fact(&m, "org.example:ranged", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some("[1.2,2.0)"), ValueKind::Range)
    );
    let s = build(&m, fact(&m, "org.example:latest", Role::Direct));
    assert_eq!(s.reason.as_deref(), Some("dynamic_version LATEST"));
    // project.version falls back to the parent's version.
    let s = build(&m, fact(&m, "org.example:me", Role::Direct));
    assert_eq!(s.value.as_deref(), Some("1.0"));
}

const BOM_320: &str = r#"<project>
  <groupId>org.example</groupId><artifactId>platform</artifactId><version>3.2.0</version>
  <packaging>pom</packaging>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.example</groupId><artifactId>codec</artifactId><version>${codec.v}</version></dependency>
    <dependency><groupId>${project.groupId}</groupId><artifactId>io</artifactId><version>2.0</version></dependency>
  </dependencies></dependencyManagement>
  <properties><codec.v>1.15</codec.v></properties>
</project>"#;

const BOM_330: &str = r#"<project>
  <groupId>org.example</groupId><artifactId>platform</artifactId><version>3.3.0</version>
  <packaging>pom</packaging>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.example</groupId><artifactId>codec</artifactId><version>1.16</version></dependency>
  </dependencies></dependencyManagement>
</project>"#;

fn consumer(bom_version: &str) -> String {
    format!(
        r#"<project>
  <groupId>org.acme</groupId><artifactId>api</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.example</groupId><artifactId>platform</artifactId><version>{bom_version}</version><type>pom</type><scope>import</scope></dependency>
  </dependencies></dependencyManagement>
  <dependencies>
    <dependency><groupId>org.example</groupId><artifactId>codec</artifactId></dependency>
  </dependencies>
</project>"#
    )
}

#[test]
fn maven_bom_binds_only_at_the_exact_version() {
    let c320 = consumer("3.2.0");
    let spec: Vec<Spec<'_>> = vec![
        (
            "acme/api",
            "refs/heads/main",
            vec![("pom.xml", c320.as_str())],
        ),
        (
            "acme/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
        (
            "acme/platform",
            "refs/heads/main",
            vec![("pom.xml", BOM_330)],
        ),
    ];
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "acme/api", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.example:codec", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some("1.15"), ValueKind::Exact)
    );
    assert_eq!(s.source, "bom");
    let rendered: Vec<String> = s
        .hops
        .iter()
        .map(|h| format!("{} {}", h.role, h.at.render()))
        .collect();
    assert_eq!(
        rendered,
        [
            "bom_import acme/api@main:pom.xml#L4",
            "bom acme/platform@refs/tags/v3.2.0:pom.xml#L2",
            "managed_entry acme/platform@refs/tags/v3.2.0:pom.xml#L5",
            "property acme/platform@refs/tags/v3.2.0:pom.xml#L8",
        ]
    );
    // `${project.groupId}` in the BOM is the BOM's own group.
    let s = build(&m, fact(&m, "org.example:io", Role::Managed));
    assert_eq!(s.value.as_deref(), Some("2.0"));

    // Near-miss: a version no snapshot publishes is never bound to another.
    let c340 = consumer("3.4.0");
    let spec: Vec<Spec<'_>> = vec![
        (
            "acme/api",
            "refs/heads/main",
            vec![("pom.xml", c340.as_str())],
        ),
        (
            "acme/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
        (
            "acme/platform",
            "refs/heads/main",
            vec![("pom.xml", BOM_330)],
        ),
    ];
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "acme/api", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.example:codec", Role::Direct));
    assert_eq!(s.kind, ValueKind::Unresolved);
    assert_eq!(
        s.reason.as_deref(),
        Some("external_bom org.example:platform:3.4.0")
    );
    assert_eq!(s.hops[0].at.render(), "acme/api@main:pom.xml#L4");
}

const BOM_A: &str = r#"<project>
  <groupId>org.bom</groupId><artifactId>a</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.example</groupId><artifactId>x</artifactId><version>1.0</version></dependency>
  </dependencies></dependencyManagement>
</project>"#;

const BOM_B: &str = r#"<project>
  <groupId>org.bom</groupId><artifactId>b</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.example</groupId><artifactId>x</artifactId><version>2.0</version></dependency>
    <dependency><groupId>org.example</groupId><artifactId>y</artifactId><version>2.0</version></dependency>
  </dependencies></dependencyManagement>
</project>"#;

const BOM_SILENT: &str = r#"<project>
  <groupId>org.bom</groupId><artifactId>silent</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.example</groupId><artifactId>other</artifactId><version>9</version></dependency>
  </dependencies></dependencyManagement>
</project>"#;

fn two_imports(first: &str, second: &str, own_x: bool) -> String {
    let own = if own_x {
        r#"<dependency><groupId>org.example</groupId><artifactId>x</artifactId><version>0.9</version></dependency>"#
    } else {
        ""
    };
    format!(
        r#"<project>
  <groupId>org.acme</groupId><artifactId>app</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    {own}
    <dependency><groupId>org.bom</groupId><artifactId>{first}</artifactId><version>1</version><scope>import</scope><type>pom</type></dependency>
    <dependency><groupId>org.bom</groupId><artifactId>{second}</artifactId><version>1</version><scope>import</scope><type>pom</type></dependency>
  </dependencies></dependencyManagement>
  <dependencies><dependency><groupId>org.example</groupId><artifactId>x</artifactId></dependency></dependencies>
</project>"#
    )
}

fn bom_corpus(app: &str) -> Vec<Spec<'_>> {
    vec![
        ("app", "refs/heads/main", vec![("pom.xml", app)]),
        ("bom-a", "refs/heads/main", vec![("pom.xml", BOM_A)]),
        ("bom-b", "refs/heads/main", vec![("pom.xml", BOM_B)]),
        ("bom-s", "refs/heads/main", vec![("pom.xml", BOM_SILENT)]),
    ]
}

#[test]
fn maven_first_import_wins_and_own_management_beats_imports() {
    let app = two_imports("a", "b", false);
    let snaps = maven_snaps(&bom_corpus(&app));
    let m = module_facts(&snaps, "app", "refs/heads/main", "pom.xml");
    assert_eq!(
        build(&m, fact(&m, "org.example:x", Role::Direct))
            .value
            .as_deref(),
        Some("1.0")
    );
    let app = two_imports("b", "a", false);
    let snaps = maven_snaps(&bom_corpus(&app));
    let m = module_facts(&snaps, "app", "refs/heads/main", "pom.xml");
    assert_eq!(
        build(&m, fact(&m, "org.example:x", Role::Direct))
            .value
            .as_deref(),
        Some("2.0")
    );
    let app = two_imports("a", "b", true);
    let snaps = maven_snaps(&bom_corpus(&app));
    let m = module_facts(&snaps, "app", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.example:x", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.source.as_str()),
        (Some("0.9"), "managed")
    );
    // Managed facts exist for every managed coordinate, transitive ones too.
    let s = build(&m, fact(&m, "org.example:y", Role::Managed));
    assert_eq!(s.value.as_deref(), Some("2.0"));
}

#[test]
fn maven_external_bom_above_a_corpus_bom_blocks() {
    // `ext` is in no snapshot: it ranks first, so the corpus BOM's value is
    // never reported in its place.
    let app = two_imports("ext", "b", false);
    let snaps = maven_snaps(&bom_corpus(&app));
    let m = module_facts(&snaps, "app", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.example:x", Role::Direct));
    assert_eq!(s.reason.as_deref(), Some("external_bom org.bom:ext:1"));
    // The corpus BOM below still makes y a (blocked) managed fact.
    let s = build(&m, fact(&m, "org.example:y", Role::Managed));
    assert_eq!(s.reason.as_deref(), Some("external_bom org.bom:ext:1"));
}

#[test]
fn maven_leak_cases_hidden_bom_equals_absent() {
    // Case 1: the only BOM supplying x is hidden.
    let app = two_imports("silent", "b", false);
    let spec = bom_corpus(&app);
    let out = assert_hidden_equals_absent(&spec, "app", "refs/heads/main", "pom.xml", &|r, _| {
        r == "bom-b"
    });
    // The walk reaches the hidden BOM and stops there, as for an absent one.
    assert!(
        out.values().any(|v| v.contains("external_bom org.bom:b:1")),
        "{out:#?}"
    );

    // Case 2: both manage x, the higher-precedence one is hidden.
    let app = two_imports("a", "b", false);
    let spec = bom_corpus(&app);
    let out = assert_hidden_equals_absent(&spec, "app", "refs/heads/main", "pom.xml", &|r, _| {
        r == "bom-a"
    });
    let x = out
        .iter()
        .find(|(k, _)| k.starts_with("org.example:x Direct") && k.ends_with("build"))
        .map(|(_, v)| v.clone())
        .expect("x");
    assert!(x.contains("external_bom org.bom:a:1"), "{x}");
    assert!(!x.contains("2.0"), "the lower BOM never answers: {x}");

    // Case 2b: a hidden BOM that does not manage x, above the visible one.
    let app = two_imports("silent", "b", false);
    let spec = bom_corpus(&app);
    let out = assert_hidden_equals_absent(&spec, "app", "refs/heads/main", "pom.xml", &|r, _| {
        r == "bom-s"
    });
    let x = out
        .iter()
        .find(|(k, _)| k.starts_with("org.example:x Direct") && k.ends_with("build"))
        .map(|(_, v)| v.clone())
        .expect("x");
    assert!(x.contains("external_bom org.bom:silent:1"), "{x}");
}

#[test]
fn maven_leak_case_3_forked_bom_tie() {
    let app = consumer("3.2.0");
    let fork = BOM_320.replace("<version>${codec.v}</version>", "<version>1.99</version>");
    let spec: Vec<Spec<'_>> = vec![
        (
            "acme/api",
            "refs/heads/main",
            vec![("pom.xml", app.as_str())],
        ),
        (
            "acme/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
        (
            "fork/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", fork.as_str())],
        ),
    ];
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "acme/api", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.example:codec", Role::Direct));
    assert_eq!(s.reason.as_deref(), Some("ambiguous_source"));
    let out =
        assert_hidden_equals_absent(&spec, "acme/api", "refs/heads/main", "pom.xml", &|r, _| {
            r == "fork/platform"
        });
    assert!(out.values().any(|v| v.contains("\"1.15\"")), "{out:#?}");
    assert!(!out.values().any(|v| v.contains("fork/")), "{out:#?}");
}

#[test]
fn maven_leak_case_4_bom_on_a_hidden_ref() {
    let app = consumer("3.2.0");
    let spec: Vec<Spec<'_>> = vec![
        (
            "acme/api",
            "refs/heads/main",
            vec![("pom.xml", app.as_str())],
        ),
        (
            "acme/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
        (
            "acme/platform",
            "refs/heads/main",
            vec![("pom.xml", BOM_330)],
        ),
    ];
    let out =
        assert_hidden_equals_absent(&spec, "acme/api", "refs/heads/main", "pom.xml", &|r, f| {
            r == "acme/platform" && f == "refs/tags/v3.2.0"
        });
    assert!(out.values().all(|v| !v.contains("v3.2.0")), "{out:#?}");
    assert!(
        out.values()
            .any(|v| v.contains("external_bom org.example:platform:3.2.0"))
    );
}

#[test]
fn maven_planted_mutants_fail_the_leak_cases() {
    // Mutant 1 (no eligibility check) answers case 2 with the hidden BOM's
    // value; mutant 2 (fall through past unknown) answers it with the lower
    // BOM's value. The real selector answers external_bom.
    let app = two_imports("a", "b", false);
    let spec = bom_corpus(&app);
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "app", "refs/heads/main", "pom.xml");
    let f = fact(&m, "org.example:x", Role::Direct);
    let vis = |r: &str, _: &str| r != "bom-a";
    let real = select(&m.sources, f, Slot::Build, &vis).expect("x");
    let m1 = mutant_no_eligibility(&m.sources, f).expect("x");
    let m2 = mutant_fall_through(&m.sources, f, &vis).expect("x");
    assert_eq!(real.reason.as_deref(), Some("external_bom org.bom:a:1"));
    assert_eq!(m1.value.as_deref(), Some("1.0"));
    assert_eq!(m2.value.as_deref(), Some("2.0"));
    assert_ne!(real, m1);
    assert_ne!(real, m2);
    // Case 2b: the fall-through mutant reveals "silent does not manage x".
    let app = two_imports("silent", "b", false);
    let snaps = maven_snaps(&bom_corpus(&app));
    let m = module_facts(&snaps, "app", "refs/heads/main", "pom.xml");
    let f = fact(&m, "org.example:x", Role::Direct);
    let vis = |r: &str, _: &str| r != "bom-s";
    let real = select(&m.sources, f, Slot::Build, &vis).expect("x");
    let m2 = mutant_fall_through(&m.sources, f, &vis).expect("x");
    assert_eq!(
        real.reason.as_deref(),
        Some("external_bom org.bom:silent:1")
    );
    assert_eq!(m2.value.as_deref(), Some("2.0"));
}

const CORP_PARENT_V2: &str = r#"<project>
  <groupId>org.corp</groupId><artifactId>corp-parent</artifactId><version>2</version>
  <packaging>pom</packaging>
  <properties><guava.version>33.0</guava.version></properties>
  <dependencyManagement><dependencies>
    <dependency><groupId>com.google</groupId><artifactId>guava</artifactId><version>${guava.version}</version></dependency>
  </dependencies></dependencyManagement>
</project>"#;

const CORP_PARENT_V1: &str = r#"<project>
  <groupId>org.corp</groupId><artifactId>corp-parent</artifactId><version>1</version>
  <packaging>pom</packaging>
  <properties><guava.version>31.0</guava.version></properties>
</project>"#;

const CORP_CHILD: &str = r#"<project>
  <parent><groupId>org.corp</groupId><artifactId>corp-parent</artifactId><version>2</version></parent>
  <artifactId>svc</artifactId>
  <properties><guava.version>33.1</guava.version></properties>
  <dependencies>
    <dependency><groupId>com.google</groupId><artifactId>guava</artifactId></dependency>
    <dependency><groupId>org.x</groupId><artifactId>y</artifactId><version>${guava.version}</version></dependency>
  </dependencies>
</project>"#;

const CORP_CHILD_INHERITS: &str = r#"<project>
  <parent><groupId>org.corp</groupId><artifactId>corp-parent</artifactId><version>2</version></parent>
  <artifactId>svc</artifactId>
  <dependencies>
    <dependency><groupId>org.x</groupId><artifactId>y</artifactId><version>${guava.version}</version></dependency>
  </dependencies>
</project>"#;

#[test]
fn maven_cross_repo_parent_at_the_exact_version() {
    let spec: Vec<Spec<'_>> = vec![
        ("svc", "refs/heads/main", vec![("pom.xml", CORP_CHILD)]),
        ("corp", "refs/tags/v1", vec![("pom.xml", CORP_PARENT_V1)]),
        ("corp", "refs/tags/v2", vec![("pom.xml", CORP_PARENT_V2)]),
    ];
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "svc", "refs/heads/main", "pom.xml");
    // The parent's managed entry, interpolated with the child's property.
    let s = build(&m, fact(&m, "com.google:guava", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.source.as_str()),
        (Some("33.1"), "parent")
    );
    assert!(
        s.hops
            .iter()
            .any(|h| h.at.render() == "corp@refs/tags/v2:pom.xml#L6")
    );

    // A property only the hidden parent defines reads as an unknown parent.
    let spec: Vec<Spec<'_>> = vec![
        (
            "svc",
            "refs/heads/main",
            vec![("pom.xml", CORP_CHILD_INHERITS)],
        ),
        ("corp", "refs/tags/v1", vec![("pom.xml", CORP_PARENT_V1)]),
        ("corp", "refs/tags/v2", vec![("pom.xml", CORP_PARENT_V2)]),
    ];
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "svc", "refs/heads/main", "pom.xml");
    assert_eq!(
        build(&m, fact(&m, "org.x:y", Role::Direct))
            .value
            .as_deref(),
        Some("33.0")
    );
    let out = assert_hidden_equals_absent(&spec, "svc", "refs/heads/main", "pom.xml", &|r, f| {
        r == "corp" && f == "refs/tags/v2"
    });
    assert!(
        out.values()
            .any(|v| v.contains("external_parent org.corp:corp-parent:2")),
        "{out:#?}"
    );
    assert!(
        !out.values().any(|v| v.contains("31.0")),
        "never the v1 parent: {out:#?}"
    );
}

#[test]
fn maven_parent_import_order_nearest_link_first() {
    // The child's own import outranks the parent's import. (Maven merges
    // the child's dependencyManagement before the parent's; pinned here so
    // a change is deliberate.)
    let parent = r#"<project>
  <groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version><packaging>pom</packaging>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.bom</groupId><artifactId>a</artifactId><version>1</version><scope>import</scope><type>pom</type></dependency>
  </dependencies></dependencyManagement>
</project>"#;
    let child = r#"<project>
  <parent><groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version></parent>
  <artifactId>c</artifactId>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.bom</groupId><artifactId>b</artifactId><version>1</version><scope>import</scope><type>pom</type></dependency>
  </dependencies></dependencyManagement>
  <dependencies><dependency><groupId>org.example</groupId><artifactId>x</artifactId></dependency></dependencies>
</project>"#;
    let spec: Vec<Spec<'_>> = vec![
        (
            "app",
            "refs/heads/main",
            vec![("pom.xml", parent), ("c/pom.xml", child)],
        ),
        ("bom-a", "refs/heads/main", vec![("pom.xml", BOM_A)]),
        ("bom-b", "refs/heads/main", vec![("pom.xml", BOM_B)]),
    ];
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "app", "refs/heads/main", "c/pom.xml");
    assert_eq!(
        build(&m, fact(&m, "org.example:x", Role::Direct))
            .value
            .as_deref(),
        Some("2.0")
    );
}

#[test]
fn maven_ci_friendly_revision_from_maven_config() {
    let root = r#"<project>
  <groupId>org.acme</groupId><artifactId>lib</artifactId><version>${revision}</version>
  <properties><revision>0.0-SNAPSHOT</revision></properties>
  <dependencies>
    <dependency><groupId>org.acme</groupId><artifactId>other</artifactId><version>${revision}</version></dependency>
  </dependencies>
</project>"#;
    let cfg = "-Drevision=1.4.0 -T 4\n--define changelist=\n";
    let consumer = r#"<project>
  <groupId>org.use</groupId><artifactId>u</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.acme</groupId><artifactId>lib</artifactId><version>1.4.0</version><scope>import</scope><type>pom</type></dependency>
  </dependencies></dependencyManagement>
</project>"#;
    let spec: Vec<Spec<'_>> = vec![
        (
            "lib",
            "refs/heads/main",
            vec![("pom.xml", root), (".mvn/maven.config", cfg)],
        ),
        ("use", "refs/heads/main", vec![("pom.xml", consumer)]),
    ];
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "lib", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.acme:other", Role::Direct));
    assert_eq!(
        s.value.as_deref(),
        Some("1.4.0"),
        "user property beats the POM"
    );
    assert_eq!(s.hops[1].at.render(), "lib@main:.mvn/maven.config#L1");
    // The publication version is the expanded revision, so the import of
    // 1.4.0 binds (the BOM itself manages nothing: no blocking).
    let u = module_facts(&snaps, "use", "refs/heads/main", "pom.xml");
    assert!(
        u.sources
            .iter()
            .any(|s| s.kind == SourceKind::Bom && s.publishers.len() == 1)
    );
}

#[test]
fn maven_profiles_are_conditions_and_plugins_use_plugin_management() {
    let parent = r#"<project>
  <groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version><packaging>pom</packaging>
  <build><pluginManagement><plugins>
    <plugin><artifactId>maven-surefire-plugin</artifactId><version>3.2.5</version></plugin>
  </plugins></pluginManagement></build>
</project>"#;
    let child = r#"<project>
  <parent><groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version></parent>
  <artifactId>c</artifactId>
  <dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId><version>1.0</version></dependency></dependencies>
  <build><plugins><plugin><artifactId>maven-surefire-plugin</artifactId></plugin></plugins></build>
  <profiles><profile><id>legacy</id>
    <properties><a.version>0.9</a.version></properties>
    <dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId><version>${a.version}</version></dependency></dependencies>
  </profile></profiles>
</project>"#;
    let spec: Vec<Spec<'_>> = vec![(
        "app",
        "refs/heads/main",
        vec![("pom.xml", parent), ("c/pom.xml", child)],
    )];
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "app", "refs/heads/main", "c/pom.xml");
    assert_eq!(
        build(&m, fact(&m, "g:a", Role::Direct)).value.as_deref(),
        Some("1.0")
    );
    let pf = m
        .facts
        .iter()
        .find(|f| f.name == "g:a" && f.condition.as_deref() == Some("profile:legacy"))
        .expect("profile fact");
    assert_eq!(build(&m, pf).value.as_deref(), Some("0.9"));
    let plugin = m
        .facts
        .iter()
        .find(|f| f.name == "org.apache.maven.plugins:maven-surefire-plugin")
        .expect("plugin fact");
    assert_eq!(plugin.scope, Scope::BuildPlugin);
    assert_eq!(build(&m, plugin).value.as_deref(), Some("3.2.5"));
}

#[test]
fn maven_hostile_inputs_are_bounded() {
    // Parent cycle across two repos, a property bomb, a self-importing BOM.
    let a = r#"<project>
  <parent><groupId>o</groupId><artifactId>b</artifactId><version>1</version><relativePath/></parent>
  <groupId>o</groupId><artifactId>a</artifactId><version>1</version>
  <properties><x>${x}${x}</x></properties>
  <dependencyManagement><dependencies>
    <dependency><groupId>o</groupId><artifactId>a</artifactId><version>1</version><scope>import</scope></dependency>
  </dependencies></dependencyManagement>
  <dependencies><dependency><groupId>g</groupId><artifactId>z</artifactId><version>${x}</version></dependency></dependencies>
</project>"#;
    let b = r#"<project>
  <parent><groupId>o</groupId><artifactId>a</artifactId><version>1</version><relativePath/></parent>
  <groupId>o</groupId><artifactId>b</artifactId><version>1</version>
</project>"#;
    let spec: Vec<Spec<'_>> = vec![
        ("ra", "refs/heads/main", vec![("pom.xml", a)]),
        ("rb", "refs/heads/main", vec![("pom.xml", b)]),
    ];
    let snaps = maven_snaps(&spec);
    let m = module_facts(&snaps, "ra", "refs/heads/main", "pom.xml");
    assert!(
        m.reasons.iter().any(|r| r.contains("cycle")),
        "{:?}",
        m.reasons
    );
    let s = build(&m, fact(&m, "g:z", Role::Direct));
    assert_eq!(s.kind, ValueKind::Unresolved);
    // Garbage never panics.
    for junk in [
        "",
        "<project",
        "<project><parent/></project>",
        "\u{feff}<x/>",
    ] {
        let spec: Vec<Spec<'_>> = vec![("j", "refs/heads/main", vec![("pom.xml", junk)])];
        let snaps = maven_snaps(&spec);
        let c = MavenCorpus::new(&snaps, &Limits::DEFAULT);
        let _ = c.resolve_snapshot(0);
    }
}

// ------------------------------------------------------------ Gradle fixtures

use super::gradle::GradleSnapshot;

fn gradle_facts(spec: &[Spec<'_>], repo: &str, path: &str) -> ModuleFacts {
    let msnaps = maven_snaps(spec);
    let mc = MavenCorpus::new(&msnaps, &Limits::DEFAULT);
    let si = spec.iter().position(|(r, _, _)| *r == repo).expect("repo");
    let (r, f, fs) = &spec[si];
    let g = GradleSnapshot::from_files(&snap(r, f), &files(fs), &Limits::DEFAULT);
    g.resolve(Some((&mc, si)), &Limits::DEFAULT)
        .into_iter()
        .find(|m| m.manifest_path == path)
        .expect("module")
}

fn gfact<'a>(m: &'a ModuleFacts, name: &str, role: Role) -> &'a Fact {
    m.facts
        .iter()
        .find(|f| f.name == name && f.role == role)
        .unwrap_or_else(|| panic!("no {role:?} fact {name}: {:#?}", names(m)))
}

const G_REQ: &str = r#"
plugins { `java-library` }
dependencyLocking { lockAllConfigurations() }
dependencies {
    implementation("org.ex:codec:1.2")
    constraints {
        implementation("org.ex:codec:1.3")
    }
    implementation("org.ex:pinned:1.0!!")
    implementation("org.ex:rich") { version { strictly("2.0"); reject("2.1") } }
    implementation("org.ex:dyn:1.+")
}
"#;

#[test]
fn gradle_requirement_is_a_lower_bound_without_lock() {
    let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", vec![("build.gradle.kts", G_REQ)])];
    let m = gradle_facts(&spec, "g", "build.gradle.kts");
    let f = gfact(&m, "org.ex:codec", Role::Direct);
    let s = build(&m, f);
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some(">=1.3"), ValueKind::Range)
    );
    assert_eq!(f.check, CheckKind::NoLock);
    assert!(s.hops.iter().any(|h| h.role == "constraint"), "{s:?}");
    let s = build(&m, gfact(&m, "org.ex:pinned", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some("1.0"), ValueKind::Exact)
    );
    let f = gfact(&m, "org.ex:rich", Role::Direct);
    let s = build(&m, f);
    assert_eq!(
        (s.value.as_deref(), s.kind, s.source.as_str()),
        (Some("2.0"), ValueKind::Exact, "strictly")
    );
    assert!(f.notes.iter().any(|n| n == "reject 2.1"), "{:?}", f.notes);
    // Dynamic without a lock: unresolved with a reason, never guessed.
    let s = build(&m, gfact(&m, "org.ex:dyn", Role::Direct));
    assert_eq!(s.kind, ValueKind::Unresolved);
    assert_eq!(s.reason.as_deref(), Some("dynamic_version 1.+"));
    // The constraint is also its own fact.
    assert_eq!(
        gfact(&m, "org.ex:codec", Role::Constraint).scope,
        Scope::Compile
    );
}

#[test]
fn gradle_force_and_lock_make_it_exact() {
    let forced = format!(
        "{G_REQ}\nconfigurations.all {{\n    resolutionStrategy {{\n        force(\"org.ex:codec:1.1\")\n    }}\n}}\n"
    );
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![("build.gradle.kts", forced.as_str())],
    )];
    let m = gradle_facts(&spec, "g", "build.gradle.kts");
    let s = build(&m, gfact(&m, "org.ex:codec", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.kind, s.source.as_str()),
        (Some("1.1"), ValueKind::Exact, "force")
    );
    // A forced coordinate is also a managed fact (it applies transitively).
    assert_eq!(
        build(&m, gfact(&m, "org.ex:codec", Role::Managed))
            .value
            .as_deref(),
        Some("1.1")
    );

    let lock = "# lock\norg.ex:codec:1.4=compileClasspath,runtimeClasspath\norg.ex:dyn:1.7=compileClasspath\norg.ex:trans:0.3=runtimeClasspath\nempty=\n";
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![("build.gradle.kts", G_REQ), ("gradle.lockfile", lock)],
    )];
    let m = gradle_facts(&spec, "g", "build.gradle.kts");
    let f = gfact(&m, "org.ex:codec", Role::Direct);
    let s = build(&m, f);
    assert_eq!(
        (s.value.as_deref(), s.kind, s.source.as_str()),
        (Some("1.4"), ValueKind::Exact, "lockfile")
    );
    assert_eq!(s.hops[0].at.render(), "g@main:gradle.lockfile#L2");
    // Lockfile beats the declaration, which is still recorded.
    let d = select_all(&m.sources, f, Slot::Declared).expect("declared");
    assert_eq!(d.value.as_deref(), Some(">=1.3"));
    assert_eq!(f.check, CheckKind::LockWithinRange);
    // The lock pins the dynamic version.
    assert_eq!(
        build(&m, gfact(&m, "org.ex:dyn", Role::Direct))
            .value
            .as_deref(),
        Some("1.7")
    );
    // Transitive lock entries are lock_only facts.
    let t = gfact(&m, "org.ex:trans", Role::LockOnly);
    assert_eq!((t.scope, t.check), (Scope::Runtime, CheckKind::LockOnly));
    assert_eq!(build(&m, t).value.as_deref(), Some("0.3"));
    // A lock below the declared floor is flagged.
    let stale = "org.ex:codec:1.0=compileClasspath\n";
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![("build.gradle.kts", G_REQ), ("gradle.lockfile", stale)],
    )];
    let m = gradle_facts(&spec, "g", "build.gradle.kts");
    assert_eq!(
        gfact(&m, "org.ex:codec", Role::Direct).check,
        CheckKind::LockOutsideDeclared
    );
}

#[test]
fn gradle_each_dependency_literal_forces_and_computed_is_a_reason() {
    let src = r#"
dependencies { implementation "org.ex:codec:1.2" }
configurations.all {
    resolutionStrategy.eachDependency { details ->
        if (details.requested.group == "org.ex" && details.requested.name == "codec") {
            details.useVersion("1.9")
        }
    }
}
"#;
    let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", vec![("build.gradle", src)])];
    let m = gradle_facts(&spec, "g", "build.gradle");
    let s = build(&m, gfact(&m, "org.ex:codec", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.source.as_str()),
        (Some("1.9"), "force")
    );
    assert!(m.reasons.is_empty(), "{:?}", m.reasons);
    let computed = src.replace("details.requested.name == \"codec\"", "isCodec(details)");
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![("build.gradle", computed.as_str())],
    )];
    let m = gradle_facts(&spec, "g", "build.gradle");
    assert!(
        m.reasons.iter().any(|r| r == "computed_config"),
        "{:?}",
        m.reasons
    );
    // `isCodec` can do anything with what it is given.
    let s = build(&m, gfact(&m, "org.ex:codec", Role::Direct));
    assert_eq!(s.value.as_deref(), None);
}

/// An enforced platform that the script gives itself with others is one that is
/// not read, and a project of another build can replace the package.
#[test]
fn a_gradle_fact_is_open_where_all_versions_are() {
    let dep = "dependencies { implementation 'g:a:1.7' }\n";
    let all = "allprojects { dependencies { implementation enforcedPlatform('b:o:1') } }\n";
    let included = "includeBuild 'inc'\n";
    for (settings, root, want) in [
        ("", format!("{all}{dep}"), None),
        (included, dep.to_string(), None),
        ("", dep.to_string(), Some(">=1.7")),
    ] {
        let files = vec![
            ("settings.gradle", settings),
            ("build.gradle", root.as_str()),
            ("inc/settings.gradle", "rootProject.name = 'a'\n"),
            ("inc/build.gradle", ""),
        ];
        let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", files)];
        let m = gradle_facts(&spec, "g", "build.gradle");
        let s = build(&m, gfact(&m, "g:a", Role::Direct));
        assert_eq!(s.value.as_deref(), want, "{settings}{root}");
    }
}

/// What is computed or stands under a condition is not known, and neither is
/// what holds for a part of the classpaths only.
#[test]
fn gradle_facts_keep_to_what_always_holds() {
    let conditional = "conditional_version";
    for (body, want) in [
        (
            "implementation('g:a:1.4') { version { strictly('1.' + '5') } }",
            Err("unevaluated_expression strictly"),
        ),
        (
            "implementation('g:a:1.4') { version { strictly(v) } }",
            Err("unevaluated_expression strictly"),
        ),
        (
            "implementation('g:a:1.4') { version { if (x) { strictly '1.5' } } }",
            Err(conditional),
        ),
        (
            "implementation('g:a:1.4') { version { if (x) strictly '1.5' } }",
            Err(conditional),
        ),
        (
            "implementation('g:a:1.4') { version { if (x) { reject '1.5' } } }",
            Ok(">=1.4"),
        ),
        (
            "implementation('g:a:1.4') { version { strictly '1.5' } }",
            Ok("1.5"),
        ),
        (
            "implementation('g:a:1.4!!') { version { require '1.5' } }",
            Ok(">=1.5"),
        ),
        (
            "implementation('g:a:1.4') { version { prefer '1.5' } }",
            Ok(">=1.4"),
        ),
        (
            "implementation 'g:a:1.4'\n if (x) { implementation 'g:a:1.7' }",
            Ok(">=1.4"),
        ),
        (
            "implementation 'g:a:1.4'\n if (x) { implementation 'g:a:1.3' }",
            Ok(">=1.4"),
        ),
        (
            "implementation 'g:a:1.4'\n if (x) { implementation 'g:a:1.7!!' }",
            Ok(">=1.4"),
        ),
        ("if (x) { implementation 'g:a:1.7' }", Ok(">=1.7")),
        (
            "implementation 'g:a'\n if (x) { implementation 'g:a:1.7!!' }",
            Err(conditional),
        ),
        (
            "if (x) { api 'g:a:1.7' } else { api 'g:a:1.4' }",
            Ok(">=1.4"),
        ),
        (
            "if (x) { api 'g:a:1.7!!' } else { api 'g:a:1.4' }",
            Ok(">=1.4"),
        ),
        (
            "if (x) { api 'g:a:1.7' } else { api 'g:a:1.4!!' }",
            Ok(">=1.4"),
        ),
        (
            "if (x) { api 'g:a:1.7' } else { api \"g:a:$y\" }",
            Err(conditional),
        ),
        (
            "if (x) { api 'g:a:1.7' } else { api 'g:a:[1.2,1.5]' }",
            Err(conditional),
        ),
        (
            "implementation 'g:a:1.4'\n testImplementation 'g:a:1.7'",
            Ok(">=1.4"),
        ),
        (
            "implementation 'g:a:1.4'\n runtimeOnly 'g:a:1.7!!'",
            Ok(">=1.4"),
        ),
        (
            "implementation 'g:a:1.4'\n runtimeOnly 'g:a:1.3'",
            Ok(">=1.4"),
        ),
    ] {
        let src = format!("dependencies {{\n {body}\n}}\n");
        let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", vec![("build.gradle", &src)])];
        let m = gradle_facts(&spec, "g", "build.gradle");
        let direct = |f: &&Fact| f.name == "g:a" && f.role == Role::Direct;
        let f = m
            .facts
            .iter()
            .filter(direct)
            .min_by_key(|f| f.scope != Scope::Compile);
        let s = build(&m, f.expect("fact"));
        match want {
            Ok(value) => assert_eq!(s.value.as_deref(), Some(value), "{body}"),
            Err(reason) => {
                assert_eq!(
                    (s.value.as_deref(), s.reason.as_deref()),
                    (None, Some(reason)),
                    "{body}"
                );
            }
        }
    }
    // A forced version is one where it is forced for all, in any case.
    let force = "resolutionStrategy { force 'g:a:1.5' }";
    let each = "resolutionStrategy.eachDependency { d ->\n if (d.requested.name == 'a') { d.useVersion('1.5') }\n }";
    for rule in [force, each] {
        for (block, forced) in [
            (format!("configurations.all {{ {rule} }}"), true),
            (format!("configurations {{ all {{ {rule} }} }}"), true),
            (
                format!("configurations.testRuntimeClasspath {{ {rule} }}"),
                false,
            ),
            (
                format!("if (x) {{ configurations.all {{ {rule} }} }}"),
                false,
            ),
        ] {
            let src = format!("dependencies {{\n implementation 'g:a:1.4'\n}}\n{block}\n");
            let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", vec![("build.gradle", &src)])];
            let m = gradle_facts(&spec, "g", "build.gradle");
            let s = build(&m, gfact(&m, "g:a", Role::Direct));
            let want = if forced { "1.5" } else { ">=1.4" };
            assert_eq!(s.value.as_deref(), Some(want), "{block}");
            let said = m.reasons.iter().any(|r| r == "computed_config");
            assert_eq!(said, !forced, "{block}");
        }
    }
}

/// The value, or the reason, of `g:a` in `app` of a build of these scripts.
fn app_fact(files: &[(&str, &str)], scope: Scope) -> Result<String, String> {
    let settings = [("settings.gradle", "include 'app', 'lib'\n")];
    let files: Vec<(&str, &str)> = settings.iter().chain(files).copied().collect();
    let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", files)];
    let m = gradle_facts(&spec, "g", "app/build.gradle");
    let f =
        (m.facts.iter()).find(|f| f.name == "g:a" && f.scope == scope && f.role == Role::Direct);
    let s = build(&m, f.expect("fact"));
    s.value.ok_or(s.reason.unwrap_or_default())
}

/// A version that another script of the build forces is the one of the fact,
/// and cites the line that forces it. By Gradle 8.14 and 9.2.
#[test]
fn a_gradle_fact_goes_by_what_other_scripts_force() {
    let force = |v: &str| format!("configurations.all {{ resolutionStrategy.force 'g:a:{v}' }}");
    let app = "dependencies { implementation 'g:a:1.7' }\n";
    let applied = format!("apply from: \"$rootDir/gradle/pins.gradle\"\n{app}");
    let open = Err("conditional_version".to_string());
    let least = Ok(">=1.7".to_string());
    let five = Ok("1.5".to_string());
    let of = |block: &str, v: &str| format!("{block} {{ {} }}", force(v));
    let rule = "configurations.all { resolutionStrategy.eachDependency { \
                if (requested.name == 'a') { useVersion('1.5') } } }";
    for (root, pins, app, want) in [
        (of("subprojects", "1.5"), String::new(), app, &five),
        (of("allprojects", "1.5"), String::new(), app, &five),
        (of("project(':app')", "1.5"), String::new(), app, &five),
        (of("project(':lib')", "1.5"), String::new(), app, &least),
        (
            format!("subprojects {{ {rule} }}"),
            String::new(),
            app,
            &five,
        ),
        (force("1.5"), String::new(), app, &least),
        // What an enforced platform has is not known here.
        (
            "allprojects { dependencies { implementation enforcedPlatform('b:o:1') } }".into(),
            String::new(),
            app,
            &open,
        ),
        (String::new(), force("1.5"), &applied, &five),
        (String::new(), rule.to_string(), &applied, &five),
        (String::new(), of("if (x)", "1.5"), &applied, &open),
        (String::new(), "println 'x'".to_string(), &applied, &least),
        // What may be forced is no lower: the bound still holds.
        (String::new(), of("if (x)", "1.7"), &applied, &least),
        (String::new(), of("if (x)", "1.8"), &applied, &least),
        (of("subprojects", "1.5"), force("1.6"), &applied, &open),
        (of("subprojects", "1.5"), force("1.5"), &applied, &five),
        (
            of("if (x) { subprojects", "1.5") + " }",
            String::new(),
            app,
            &open,
        ),
        (
            format!("subprojects {{ {} }}", force("$v")),
            String::new(),
            app,
            &open,
        ),
        (
            String::new(),
            force("1.5").replace("all", "runtimeClasspath"),
            &applied,
            &open,
        ),
        (
            String::new(),
            force("1.5").replace("all", "testRuntimeClasspath"),
            &applied,
            &least,
        ),
        (
            String::new(),
            force("1.5").replace("g:a", "g:b"),
            &applied,
            &least,
        ),
        (
            format!("buildscript {{ {} }}", force("1.5")),
            String::new(),
            app,
            &least,
        ),
    ] {
        let mut files = vec![("build.gradle", root.as_str()), ("app/build.gradle", app)];
        if !pins.is_empty() {
            files.push(("gradle/pins.gradle", pins.as_str()));
        }
        assert_eq!(&app_fact(&files, Scope::Compile), want, "{root} / {pins}");
    }
    // A script that is not there.
    let missing = [("app/build.gradle", applied.as_str())];
    assert_eq!(app_fact(&missing, Scope::Compile), open);

    let pins = format!("// pins\n{}\n", force("1.5"));
    let files = vec![
        ("settings.gradle", "include 'app'\n"),
        ("gradle/pins.gradle", pins.as_str()),
        ("app/build.gradle", applied.as_str()),
    ];
    let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", files)];
    let m = gradle_facts(&spec, "g", "app/build.gradle");
    let s = build(&m, gfact(&m, "g:a", Role::Direct));
    assert_eq!((s.source.as_str(), s.hops.len()), ("force", 1));
    assert_eq!(s.hops[0].at.render(), "g@main:gradle/pins.gradle#L2");
    assert!(
        m.inputs.iter().any(|i| i.2 == "gradle/pins.gradle"),
        "{:?}",
        m.inputs
    );
    // A package that only another script forces is no fact of this one.
    assert!(
        m.facts.iter().all(|f| f.role == Role::Direct),
        "{:?}",
        m.facts
    );
}

/// The element of a closure can have any name, and a block for other projects
/// says nothing of this one. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_gradle_fact_goes_by_what_a_closure_is_given() {
    let app = "dependencies { implementation 'g:a:1.6' }\n";
    let of = |v: &str| Ok(v.to_string());
    let open = || Err("conditional_version".to_string());
    for (more, want) in [
        (
            "configurations.all { it.resolutionStrategy { force 'g:a:1.4' } }",
            of("1.4"),
        ),
        (
            "configurations.all { c -> c.resolutionStrategy.force 'g:a:1.4' }",
            of("1.4"),
        ),
        (
            "configurations.each { it.resolutionStrategy.force 'g:a:1.4' }",
            open(),
        ),
        (
            "def c = configurations.testRuntimeClasspath\nc.resolutionStrategy.force 'g:a:1.4'",
            of(">=1.6"),
        ),
        (
            "project(':lib') { configurations.all { it.resolutionStrategy.force 'g:a:1.4' } }",
            of(">=1.6"),
        ),
        (
            "project(':lib').dependencies { implementation 'g:a:1.8' }",
            of(">=1.6"),
        ),
        (
            "[project(':lib')].each { p -> p.dependencies { implementation 'g:a:1.8' } }",
            of(">=1.6"),
        ),
        (
            "project.dependencies { implementation 'g:a:1.8' }",
            of(">=1.8"),
        ),
        (
            "dependencies { [1].each { implementation 'g:a:1.8' } }",
            of(">=1.6"),
        ),
        (
            "def p = new Properties()\ndependencies { implementation \"g:a:${p.getProperty('v')}\" }",
            of(">=1.6"),
        ),
    ] {
        let text = format!("{app}{more}\n");
        let files = [
            ("gradle.properties", "v=1.8\n"),
            ("app/build.gradle", text.as_str()),
        ];
        assert_eq!(app_fact(&files, Scope::Compile), want, "{more}");
    }
    // What the root script says in a loop over the others is none of its own.
    let root = "subprojects.each { p -> p.dependencies { implementation 'g:a:1.8' } }\n";
    let files = vec![
        ("settings.gradle", "include 'app'\n"),
        ("build.gradle", root),
        ("app/build.gradle", app),
    ];
    let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", files)];
    assert!(gradle_facts(&spec, "g", "build.gradle").facts.is_empty());
    let reasons = gradle_facts(&spec, "g", "app/build.gradle").reasons;
    assert!(
        reasons.iter().any(|r| r == "cross_project_config"),
        "{reasons:?}"
    );
    // A version of a file that is read is not that of the project.
    let text =
        "def p = new Properties()\ndependencies { implementation \"g:a:${p.getProperty('v')}\" }\n";
    let files = [("gradle.properties", "v=1.8\n"), ("app/build.gradle", text)];
    assert_eq!(
        app_fact(&files, Scope::Compile),
        Err("unevaluated_expression ${p.getProperty('v')}".to_string())
    );
}

/// The dependencies of a source set are those of the project around it, and
/// those of a block that is not read may be for any.
#[test]
fn a_gradle_fact_is_one_of_a_block_that_is_known() {
    for (block, want) in [
        (
            "kotlin { sourceSets { commonMain.dependencies { DEP } } }",
            true,
        ),
        (
            "kotlin { sourceSets { commonMain { dependencies { DEP } } } }",
            true,
        ),
        (
            "testing { suites { withType<JvmTestSuite> { dependencies { DEP } } } }",
            true,
        ),
        ("jib { dependencies { DEP } }", true),
        ("fun JvmTestSuite.x() { dependencies { DEP } }", false),
        ("x { dependencies { DEP } }", false),
        ("x.dependencies { DEP }", false),
        ("project(\":app\").dependencies { DEP }", false),
    ] {
        let text = block.replace("DEP", "implementation(\"g:a:1.7\")") + "\n";
        let files = vec![("build.gradle.kts", text.as_str())];
        let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", files)];
        let m = gradle_facts(&spec, "g", "build.gradle.kts");
        let has = m.facts.iter().any(|f| f.name == "g:a");
        assert_eq!(has, want, "{block}: {:?}", m.facts);
    }
}

/// The strict versions and the ways of a build script alone.
#[test]
fn a_gradle_fact_with_one_exact_version_keeps_it() {
    let open = Err("conditional_version".to_string());
    let of = |v: &str| Ok(v.to_string());
    for (script, want) in [
        (
            "implementation 'g:a:1.5!!'\n}\nif (x) { configurations.all { resolutionStrategy.force 'g:a:1.5' }",
            of("1.5"),
        ),
        (
            "implementation 'g:a:1.5!!'\n}\nif (x) { configurations.all { resolutionStrategy.force 'g:a:1.6' }",
            open.clone(),
        ),
        (
            "implementation 'g:a:1.5!!'\n api 'g:a:1.7'\n}\nif (x) { configurations.all { resolutionStrategy.force 'g:a:1.7' }",
            open.clone(),
        ),
        ("implementation 'g:a:1.4'\n api \"g:a:$x\"", of(">=1.4")),
        ("implementation 'g:a:' + '1.4'", of(">=1.4")),
        (
            "implementation 'g:a:' + find()",
            Err("unevaluated_expression ${?}".to_string()),
        ),
        (
            "implementation 'g:a:1.7'\n}\nconfigurations.all { resolutionStrategy.eachDependency { d -> d.useVersion(y) }",
            open.clone(),
        ),
        (
            "implementation 'g:a:1.7'\n}\nconfigurations.all { resolutionStrategy.eachDependency { d -> d.useVersion('1.5') }",
            of("1.5"),
        ),
        (
            "switch (x) {\n case 'a': implementation 'g:a:1.7!!'\n break\n default: implementation 'g:a:1.7!!'\n }",
            of("1.7"),
        ),
    ] {
        let app = format!("dependencies {{\n {script}\n}}\n");
        assert_eq!(
            app_fact(&[("app/build.gradle", &app)], Scope::Compile),
            want,
            "{script}"
        );
    }
}

/// A configuration has a say in a fact only where one that is asked for
/// extends it. By Gradle 8.14 and 9.2.
#[test]
fn a_gradle_fact_goes_by_the_configurations_that_count() {
    let of = |v: &str| Ok(v.to_string());
    for (more, extends, scope, want) in [
        (
            "testAnnotationProcessor 'g:a:1.7'",
            "",
            Scope::Compile,
            of(">=1.4"),
        ),
        (
            "testAnnotationProcessor 'g:a:1.7!!'",
            "",
            Scope::Compile,
            of(">=1.4"),
        ),
        (
            "testFixturesImplementation 'g:a:1.7!!'",
            "",
            Scope::Compile,
            of(">=1.4"),
        ),
        (
            "mine 'g:a:1.7!!'",
            "configurations { mine }",
            Scope::Compile,
            of(">=1.4"),
        ),
        ("madeByAPlugin 'g:a:1.7!!'", "", Scope::Compile, of(">=1.4")),
        (
            "annotationProcessor 'g:a:1.7!!'",
            "",
            Scope::Compile,
            of(">=1.4"),
        ),
        (
            "mine 'g:a:1.7'",
            "configurations { mine\n implementation.extendsFrom mine }",
            Scope::Compile,
            of(">=1.7"),
        ),
        (
            "mine 'g:a:1.7'",
            "configurations { mine }",
            Scope::Other,
            of(">=1.7"),
        ),
        // Each of the two is asked for.
        (
            "testImplementation 'g:a:1.5'\n testAnnotationProcessor 'g:a:1.7'",
            "",
            Scope::Test,
            of(">=1.4"),
        ),
        (
            "annotationProcessor 'g:a:1.5'\n testAnnotationProcessor 'g:a:1.7'",
            "",
            Scope::Build,
            of(">=1.5"),
        ),
        ("testRuntimeOnly 'g:a:1.7'", "", Scope::Test, of(">=1.4")),
        ("testImplementation 'g:a:1.7'", "", Scope::Test, of(">=1.7")),
        (
            "testImplementation 'g:a:1.7'",
            "",
            Scope::Compile,
            of(">=1.4"),
        ),
        ("compileOnly 'g:a:1.7'", "", Scope::Provided, of(">=1.7")),
        ("compileOnly 'g:a:1.7'", "", Scope::Compile, of(">=1.4")),
    ] {
        let app = format!("{extends}\ndependencies {{\n implementation 'g:a:1.4'\n {more}\n}}\n");
        assert_eq!(
            app_fact(&[("app/build.gradle", &app)], scope),
            want,
            "{more} {extends}"
        );
    }
    // What another script declares may be all there is, or come beside.
    let root = "subprojects { dependencies { implementation 'g:a:1.3' } }";
    let app = "dependencies {\n if (x) { implementation 'g:a:1.7' }\n}\n";
    let files = [("build.gradle", root), ("app/build.gradle", app)];
    assert_eq!(
        app_fact(&files, Scope::Compile),
        Err("conditional_version".to_string())
    );
}

/// A variable of a fact has one value in all, or none. By Gradle 8.14 and 9.2.
#[test]
fn a_gradle_fact_has_no_variable_that_can_change() {
    let row = "dependencies { implementation \"g:a:$v\" }\n";
    let known = |v: &str| Ok(format!(">={v}"));
    let open = Err("unevaluated_expression ${v}".to_string());
    for (root, pins, app, props, want) in [
        ("", "", "def v = '1.4'", "", known("1.4")),
        ("", "", "def v = '1.4'\nif (x) v = '1.7'", "", open.clone()),
        (
            "",
            "",
            "def v = '1.4'\n[1].each { v = '1.7' }",
            "",
            open.clone(),
        ),
        ("", "", "def v = '1.4'\nv = '1.7'", "", known("1.7")),
        ("", "", "def v = '1.4'\nif (x) v = '1.4'", "", known("1.4")),
        ("", "", "if (x) ext.v = '1.7'", "v=1.4", open.clone()),
        ("", "", "", "v=1.4", known("1.4")),
        ("", "", "def w = '1.4'\ndef v = w", "", known("1.4")),
        ("ext.v = '1.7'", "", "", "v=1.4", known("1.4")),
        ("ext.v = '1.7'", "", "", "", open.clone()),
        (
            "",
            "",
            "def v = '1.4'\nprintln rootProject.ext.v",
            "",
            known("1.4"),
        ),
        ("ext.v = '1.7'", "", "ext.v = '1.4'", "", known("1.4")),
        (
            "subprojects { ext.v = '1.7' }",
            "",
            "",
            "v=1.4",
            open.clone(),
        ),
        (
            "",
            "ext.v = '1.7'",
            "ext.v = '1.4'\napply from: '../gradle/pins.gradle'",
            "",
            open.clone(),
        ),
        (
            "",
            "ext.w = '1.7'",
            "ext.v = '1.4'\napply from: '../gradle/pins.gradle'",
            "",
            known("1.4"),
        ),
    ] {
        let app = format!("{app}\n{row}");
        let files = [
            ("build.gradle", root),
            ("gradle/pins.gradle", pins),
            ("gradle.properties", props),
            ("app/build.gradle", app.as_str()),
        ];
        assert_eq!(
            app_fact(&files, Scope::Compile),
            want,
            "{root} / {pins} / {app} / {props}"
        );
    }
    // The property file of the module comes before the root project.
    let files = [
        ("build.gradle", "ext.v = '1.7'"),
        ("gradle.properties", "v=1.6"),
        ("app/gradle.properties", "v=1.4"),
        ("app/build.gradle", row),
    ];
    assert_eq!(app_fact(&files, Scope::Compile), known("1.4"));
    // Every project has the file of the root as its own, and that of a
    // project in between is one that the fact does not read.
    for (root_file, want) in [("v=1.6", Some(">=1.6")), ("", None)] {
        let files = vec![
            ("settings.gradle", "include 'mid', 'mid:app'\n"),
            ("gradle.properties", root_file),
            ("mid/gradle.properties", "v=1.4"),
            ("mid/build.gradle", ""),
            ("mid/app/build.gradle", row),
        ];
        let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", files)];
        let m = gradle_facts(&spec, "g", "mid/app/build.gradle");
        let s = build(&m, gfact(&m, "g:a", Role::Direct));
        assert_eq!(s.value.as_deref(), want, "{root_file}");
    }
    // What the root project has by name is not what this one has.
    let of_root = "dependencies { implementation \"g:a:${rootProject.ext['v']}\" }\n";
    let own = format!("ext.v = '1.4'\n{of_root}");
    let own_extra = own.replace("rootProject.ext", "rootProject.extra");
    let of_extra = of_root.replace("rootProject.ext", "rootProject.extra");
    for (app, props) in [
        (own.as_str(), ""),
        (of_root, "v=1.4"),
        (own_extra.as_str(), ""),
        (of_extra.as_str(), "v=1.4"),
    ] {
        let files = [
            ("build.gradle", "ext.v = '1.7'"),
            ("gradle.properties", props),
            ("app/build.gradle", app),
        ];
        let got = app_fact(&files, Scope::Compile);
        assert!(got.is_err(), "{app}: {got:?}");
    }
    // Any other call with a text is no variable of that name.
    let call = "def a = '1.7'\ndependencies { implementation \"g:a:${find('a')}\" }\n";
    let got = app_fact(&[("app/build.gradle", call)], Scope::Compile);
    assert!(got.is_err(), "{got:?}");
    let app = "val vs = mapOf(\"a\" to \"1.4\")\nval a = \"1.7\"\n\
               dependencies { implementation(\"g:a:${vs[\"a\"]}\") }\n";
    let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", vec![("build.gradle.kts", app)])];
    let m = gradle_facts(&spec, "g", "build.gradle.kts");
    let s = build(&m, gfact(&m, "g:a", Role::Direct));
    assert_eq!(s.value.as_deref(), Some(">=1.4"));
}

const CATALOG: &str = r#"
[versions]
codec = "1.15"
strict = { strictly = "3.0" }

[libraries]
codec = { module = "org.ex:codec", version.ref = "codec" }
strict-lib = { group = "org.ex", name = "strict", version.ref = "strict" }
plain = "org.ex:plain:0.5"

[bundles]
both = ["codec", "plain"]
"#;

const BUILD_SRC_VERSIONS: &str = r#"
package buildlogic

object Versions {
    const val okio = "3.9.0"
}
const val topLevel = "7.1"
"#;

#[test]
fn gradle_catalog_constants_and_properties() {
    let script = r#"
val localVer = "2.2"
dependencies {
    implementation(libs.codec)
    implementation(libs.strict.lib)
    implementation(libs.bundles.both)
    implementation("com.squareup.okio:okio:${Versions.okio}")
    implementation("org.ex:top:$topLevel")
    implementation("org.ex:prop:${property("propVer")}")
    implementation("org.ex:local:$localVer")
    implementation("org.ex:missing:$nowhere")
}
"#;
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![
            (
                "settings.gradle.kts",
                "rootProject.name = \"x\"\ninclude(\":app\")\n",
            ),
            ("app/build.gradle.kts", script),
            ("gradle/libs.versions.toml", CATALOG),
            ("gradle.properties", "# p\npropVer=4.4\n"),
            ("buildSrc/src/main/kotlin/Versions.kt", BUILD_SRC_VERSIONS),
        ],
    )];
    let m = gradle_facts(&spec, "g", "app/build.gradle.kts");
    let s = build(&m, gfact(&m, "org.ex:codec", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.source.as_str()),
        (Some(">=1.15"), "catalog")
    );
    let roles: Vec<String> = s
        .hops
        .iter()
        .map(|h| format!("{} {}", h.role, h.at.render()))
        .collect();
    assert!(
        roles.contains(&"catalog g@main:gradle/libs.versions.toml#L7".to_string()),
        "{roles:?}"
    );
    assert!(
        roles.contains(&"catalog_version g@main:gradle/libs.versions.toml#L3".to_string()),
        "{roles:?}"
    );
    let s = build(&m, gfact(&m, "org.ex:strict", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some("3.0"), ValueKind::Exact)
    );
    assert_eq!(
        build(&m, gfact(&m, "org.ex:plain", Role::Direct))
            .value
            .as_deref(),
        Some(">=0.5")
    );
    let s = build(&m, gfact(&m, "com.squareup.okio:okio", Role::Direct));
    assert_eq!(s.value.as_deref(), Some(">=3.9.0"));
    assert!(
        s.hops.iter().any(|h| h.role == "constant"
            && h.at.render() == "g@main:buildSrc/src/main/kotlin/Versions.kt#L5"),
        "{s:?}"
    );
    assert_eq!(
        build(&m, gfact(&m, "org.ex:top", Role::Direct))
            .value
            .as_deref(),
        Some(">=7.1")
    );
    assert_eq!(
        build(&m, gfact(&m, "org.ex:prop", Role::Direct))
            .value
            .as_deref(),
        Some(">=4.4")
    );
    assert_eq!(
        build(&m, gfact(&m, "org.ex:local", Role::Direct))
            .value
            .as_deref(),
        Some(">=2.2")
    );
    let s = build(&m, gfact(&m, "org.ex:missing", Role::Direct));
    assert_eq!(
        s.reason.as_deref(),
        Some("unevaluated_expression ${nowhere}")
    );
}

#[test]
fn gradle_groovy_command_form_and_map_notation() {
    let src = r#"
def ver = '1.5'
ext.other = "2.5"
dependencies {
    implementation "org.ex:a:$ver"
    implementation 'org.ex:b:$ver'
    testImplementation group: 'org.ex', name: 'c', version: "${other}"
}
"#;
    let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", vec![("build.gradle", src)])];
    let m = gradle_facts(&spec, "g", "build.gradle");
    assert_eq!(
        build(&m, gfact(&m, "org.ex:a", Role::Direct))
            .value
            .as_deref(),
        Some(">=1.5")
    );
    // A single-quoted Groovy string is not a template.
    let s = build(&m, gfact(&m, "org.ex:b", Role::Direct));
    assert_eq!(s.kind, ValueKind::Unresolved);
    let f = gfact(&m, "org.ex:c", Role::Direct);
    assert_eq!(f.scope, Scope::Test);
    assert_eq!(build(&m, f).value.as_deref(), Some(">=2.5"));
}

#[test]
fn gradle_local_platform_project() {
    let app = r#"
dependencies {
    implementation(platform(project(":bom")))
    implementation("org.ex:codec:1.2")
    implementation("org.ex:io")
}
"#;
    let bom = r#"
plugins { `java-platform` }
dependencies {
    constraints {
        api("org.ex:codec:1.6")
        api("org.ex:io:2.0")
    }
}
"#;
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![
            ("settings.gradle.kts", "include(\":app\", \":bom\")\n"),
            ("app/build.gradle.kts", app),
            ("bom/build.gradle.kts", bom),
        ],
    )];
    let m = gradle_facts(&spec, "g", "app/build.gradle.kts");
    let s = build(&m, gfact(&m, "org.ex:codec", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some(">=1.6"), ValueKind::Range)
    );
    assert!(
        s.hops
            .iter()
            .any(|h| h.at.render() == "g@main:bom/build.gradle.kts#L5"),
        "{s:?}"
    );
    let s = build(&m, gfact(&m, "org.ex:io", Role::Direct));
    assert_eq!(s.value.as_deref(), Some(">=2.0"));
}

fn gradle_platform_app(enforced: bool, v: &str) -> String {
    let f = if enforced {
        "enforcedPlatform"
    } else {
        "platform"
    };
    format!(
        r#"
dependencies {{
    implementation({f}("org.example:platform:{v}"))
    implementation("org.example:codec:1.10")
    implementation("org.example:unmanaged:0.1")
}}
"#
    )
}

#[test]
fn gradle_cross_repo_platform_binds_a_maven_bom_at_the_exact_version() {
    for (enforced, want, kind) in [
        (false, ">=1.15", ValueKind::Range),
        (true, "1.15", ValueKind::Exact),
    ] {
        let app = gradle_platform_app(enforced, "3.2.0");
        let spec: Vec<Spec<'_>> = vec![
            (
                "g",
                "refs/heads/main",
                vec![("build.gradle.kts", app.as_str())],
            ),
            (
                "acme/platform",
                "refs/tags/v3.2.0",
                vec![("pom.xml", BOM_320)],
            ),
        ];
        let m = gradle_facts(&spec, "g", "build.gradle.kts");
        let s = build(&m, gfact(&m, "org.example:codec", Role::Direct));
        assert_eq!(
            (s.value.as_deref(), s.kind),
            (Some(want), kind),
            "enforced={enforced}"
        );
        assert!(
            s.hops.iter().any(|h| h.at.repo_id == "acme/platform"),
            "{s:?}"
        );
        assert_eq!(
            build(&m, gfact(&m, "org.example:unmanaged", Role::Direct))
                .value
                .as_deref(),
            Some(">=0.1")
        );
    }
    // Near-miss: no snapshot publishes 9.9.9. A platform does not block
    // (the own requirement stands, noted); an enforced platform does.
    let app = gradle_platform_app(false, "9.9.9");
    let spec: Vec<Spec<'_>> = vec![
        (
            "g",
            "refs/heads/main",
            vec![("build.gradle.kts", app.as_str())],
        ),
        (
            "acme/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
    ];
    let m = gradle_facts(&spec, "g", "build.gradle.kts");
    let s = build(&m, gfact(&m, "org.example:codec", Role::Direct));
    assert_eq!(s.value.as_deref(), Some(">=1.10"));
    assert_eq!(s.notes, ["unknown_platform org.example:platform:9.9.9"]);
    let app = gradle_platform_app(true, "9.9.9");
    let spec: Vec<Spec<'_>> = vec![
        (
            "g",
            "refs/heads/main",
            vec![("build.gradle.kts", app.as_str())],
        ),
        (
            "acme/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
    ];
    let m = gradle_facts(&spec, "g", "build.gradle.kts");
    let s = build(&m, gfact(&m, "org.example:codec", Role::Direct));
    assert_eq!(
        s.reason.as_deref(),
        Some("external_platform org.example:platform:9.9.9")
    );
}

#[test]
fn gradle_platform_hidden_equals_absent() {
    for enforced in [false, true] {
        let app = gradle_platform_app(enforced, "3.2.0");
        let spec: Vec<Spec<'_>> = vec![
            (
                "g",
                "refs/heads/main",
                vec![("build.gradle.kts", app.as_str())],
            ),
            (
                "acme/platform",
                "refs/tags/v3.2.0",
                vec![("pom.xml", BOM_320)],
            ),
        ];
        let full = gradle_facts(&spec, "g", "build.gradle.kts");
        let seen = rendered(&full, &|r, _| r != "acme/platform");
        let absent: Vec<Spec<'_>> = spec
            .iter()
            .filter(|s| s.0 != "acme/platform")
            .cloned()
            .collect();
        let part = gradle_facts(&absent, "g", "build.gradle.kts");
        assert_eq!(seen, rendered(&part, &|_, _| true), "enforced={enforced}");
        assert!(!seen.values().any(|v| v.contains("acme/platform")));
    }
}

#[test]
fn gradle_hostile_scripts_are_bounded() {
    let deep = format!(
        "dependencies {{ {} implementation(\"a:b:1\") {} }}",
        "x {".repeat(200),
        "}".repeat(200)
    );
    for junk in [
        "",
        "dependencies {",
        "dependencies { implementation( }",
        "dependencies { implementation(\"$\") }",
        "val x = \"${x}\"\ndependencies { implementation(\"a:b:$x\") }",
        "configurations.all { resolutionStrategy { force(someList) } }",
        deep.as_str(),
    ] {
        let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", vec![("build.gradle.kts", junk)])];
        let _ = gradle_facts(&spec, "g", "build.gradle.kts");
    }
}

// ------------------------------------------------------------ store

#[test]
fn store_round_trips_module_facts() {
    let app = gradle_platform_app(false, "3.2.0");
    let c320 = consumer("3.2.0");
    let spec: Vec<Spec<'_>> = vec![
        (
            "g",
            "refs/heads/main",
            vec![
                ("build.gradle.kts", app.as_str()),
                (
                    "gradle.lockfile",
                    "org.example:codec:1.20=compileClasspath\n",
                ),
            ],
        ),
        (
            "acme/api",
            "refs/heads/main",
            vec![("pom.xml", c320.as_str())],
        ),
        (
            "acme/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
    ];
    let mods = [
        gradle_facts(&spec, "g", "build.gradle.kts"),
        module_facts(
            &maven_snaps(&spec),
            "acme/api",
            "refs/heads/main",
            "pom.xml",
        ),
    ];
    let conn = rusqlite::Connection::open_in_memory().expect("db");
    conn.execute_batch(super::store::BF_SCHEMA).expect("schema");
    for (i, m) in mods.iter().enumerate() {
        super::store::write_module(&conn, 1, i as i64 + 1, m, &|_| None).expect("write");
    }
    for (i, m) in mods.iter().enumerate() {
        let back = super::store::read_module(&conn, i as i64 + 1, &m.snapshot)
            .expect("read")
            .expect("present");
        assert_eq!(&back, m);
        assert_eq!(
            super::store::input_digest(&back),
            super::store::input_digest(m)
        );
    }
    assert!(
        super::store::read_module(&conn, 99, &mods[0].snapshot)
            .expect("read")
            .is_none()
    );
    // The digest moves with any input blob.
    let mut other = mods[1].clone();
    if let Some(i) = other.inputs.first_mut() {
        i.3.push('x');
    }
    assert_ne!(
        super::store::input_digest(&other),
        super::store::input_digest(&mods[1])
    );
}

#[test]
fn graph_write_carries_build_facts_joined_to_modules_and_dependencies() {
    use crate::parser::{EcosystemParser, ParseInput};
    let c320 = consumer("3.2.0");
    let spec: Vec<Spec<'_>> = vec![
        (
            "acme/api",
            "refs/heads/main",
            vec![("pom.xml", c320.as_str())],
        ),
        (
            "acme/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
    ];
    let mut corpus = crate::Corpus::default();
    for (repo, rf, fs) in &spec {
        let sid = snap(repo, rf);
        let fl = files(fs);
        let output = crate::jvm::JvmParser.parse(&ParseInput {
            snapshot: &sid,
            files: &fl,
            unread: &[],
            gitlinks: &[],
            superproject_url: "",
            limits: &Limits::DEFAULT,
        });
        corpus.repos.push(crate::RepoMeta {
            repo_id: (*repo).to_string(),
            clone_url: format!("https://{repo}.git"),
            ref_commits: vec![sid.commit.clone()],
            ref_names: vec![(*rf).to_string()],
            default_branch: (*rf).to_string(),
            history: Default::default(),
        });
        corpus.snapshots.push(crate::SnapshotResult {
            facts: FactsInput::from_files(&sid, &fl, &Limits::DEFAULT),
            snapshot: sid,
            files_read: Default::default(),
            bytes_read: 0,
            output,
        });
    }
    let resolved = crate::resolve::resolve(&mut corpus);
    let mut conn = rusqlite::Connection::open_in_memory().expect("db");
    crate::store::write_conn(&mut conn, &corpus, &resolved, &[]).expect("write");
    assert!(super::store::has_build_facts(&conn));
    let (mid, dep): (i64, Option<i64>) = conn
        .query_row(
            "SELECT module_id, dependency_id FROM bf_fact
              WHERE name = 'org.example:codec' AND role = 'direct'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("fact row");
    let dep = dep.expect("joined to its dependency row");
    let (dname, dmod): (String, i64) = conn
        .query_row(
            "SELECT name, module_id FROM dependency WHERE id = ?1",
            [dep],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("dependency");
    assert_eq!((dname.as_str(), dmod), ("org.example:codec", mid));
    let m = super::store::read_module(&conn, mid, &snap("acme/api", "refs/heads/main"))
        .expect("read")
        .expect("facts");
    let s = build(&m, fact(&m, "org.example:codec", Role::Direct));
    assert_eq!(s.value.as_deref(), Some("1.15"));
    // A principal who cannot see the BOM's tag gets the absent answer.
    let hidden = select(
        &m.sources,
        fact(&m, "org.example:codec", Role::Direct),
        Slot::Build,
        &|r, _| r != "acme/platform",
    )
    .expect("x");
    assert_eq!(
        hidden.reason.as_deref(),
        Some("external_bom org.example:platform:3.2.0")
    );
}

#[test]
fn gradle_convention_and_script_plugins_are_module_reasons() {
    let app = "plugins { id(\"my.java-conventions\"); `java-library` }\ndependencies { implementation(\"a:b:1\") }\n";
    let plain = "plugins { `java-library` }\ndependencies { implementation(\"a:b:1\") }\n";
    let groovy = "apply from: 'gradle/extra.gradle'\ndependencies { implementation 'a:b:1' }\n";
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![
            (
                "settings.gradle.kts",
                "include(\":app\", \":lib\", \":old\")\n",
            ),
            ("app/build.gradle.kts", app),
            ("lib/build.gradle.kts", plain),
            ("old/build.gradle", groovy),
            (
                "build-logic/src/main/kotlin/my.java-conventions.gradle.kts",
                "plugins { java }\n",
            ),
        ],
    )];
    let m = gradle_facts(&spec, "g", "app/build.gradle.kts");
    assert_eq!(m.reasons, ["convention_plugin"]);
    let m = gradle_facts(&spec, "g", "lib/build.gradle.kts");
    assert!(m.reasons.is_empty(), "{:?}", m.reasons);
    let m = gradle_facts(&spec, "g", "old/build.gradle");
    assert_eq!(m.reasons, ["script_plugin"]);
}

/// An intermediate parent project's `subprojects {}` block (not only the
/// root's) lands on its children: `cross_project_config`.
#[test]
fn gradle_intermediate_parent_cross_project_block_is_a_module_reason() {
    let child = "plugins { `java-library` }\ndependencies { implementation(\"a:b:1\") }\n";
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![
            (
                "settings.gradle.kts",
                "include(\":libs:core\", \":other\")\n",
            ),
            ("build.gradle.kts", ""),
            (
                "libs/build.gradle.kts",
                "subprojects {\n    dependencies { add(\"implementation\", \"c:d:1\") }\n}\n",
            ),
            ("libs/core/build.gradle.kts", child),
            ("other/build.gradle.kts", child),
        ],
    )];
    let m = gradle_facts(&spec, "g", "libs/core/build.gradle.kts");
    assert!(
        m.reasons.iter().any(|r| r == "cross_project_config"),
        "{:?}",
        m.reasons
    );
    // A project outside that parent is not affected.
    let m = gradle_facts(&spec, "g", "other/build.gradle.kts");
    assert!(m.reasons.is_empty(), "{:?}", m.reasons);
}

#[test]
fn gradle_prefer_only_is_no_lower_bound() {
    let src = r#"
dependencies {
    implementation("org.ex:pref") { version { prefer("1.5") } }
    implementation(libs.cat)
}
"#;
    let cat = "[libraries]\ncat = { module = \"org.ex:cat\", version = { prefer = \"2.0\" } }\n";
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![
            ("build.gradle.kts", src),
            ("gradle/libs.versions.toml", cat),
        ],
    )];
    let m = gradle_facts(&spec, "g", "build.gradle.kts");
    for name in ["org.ex:pref", "org.ex:cat"] {
        let s = build(&m, gfact(&m, name, Role::Direct));
        assert_eq!(
            (s.value.as_deref(), s.kind),
            (None, ValueKind::Unresolved),
            "{name}"
        );
        assert!(
            s.reason
                .as_deref()
                .is_some_and(|r| r.starts_with("prefer_only")),
            "{name}: {s:?}"
        );
    }
}

#[test]
fn gradle_lock_line_must_match_the_scope_and_locking_be_enabled() {
    let src = r#"
dependencyLocking { lockAllConfigurations() }
dependencies {
    testImplementation("org.ex:t:1.0")
    implementation("org.ex:c:1.0")
}
"#;
    let lock = "org.ex:t:3.0=runtimeClasspath\norg.ex:c:1.2=compileClasspath,runtimeClasspath\n";
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![("build.gradle.kts", src), ("gradle.lockfile", lock)],
    )];
    let m = gradle_facts(&spec, "g", "build.gradle.kts");
    // Locked only for runtimeClasspath: says nothing of the test scope.
    let t = gfact(&m, "org.ex:t", Role::Direct);
    let s = build(&m, t);
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some(">=1.0"), ValueKind::Range)
    );
    assert!(t.notes.iter().any(|n| n == "not_locked_for_scope"));
    // Near miss: locked for its own scope.
    let c = build(&m, gfact(&m, "org.ex:c", Role::Direct));
    assert_eq!(
        (c.value.as_deref(), c.kind),
        (Some("1.2"), ValueKind::Exact)
    );

    // A stale lockfile in a build that never enables locking is ignored.
    let plain = "dependencies { implementation(\"org.ex:locked:1.0\") }\n";
    let spec: Vec<Spec<'_>> = vec![(
        "g",
        "refs/heads/main",
        vec![
            ("build.gradle.kts", plain),
            ("gradle.lockfile", "org.ex:locked:1.9=compileClasspath\n"),
        ],
    )];
    let m = gradle_facts(&spec, "g", "build.gradle.kts");
    let s = build(&m, gfact(&m, "org.ex:locked", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some(">=1.0"), ValueKind::Range)
    );
    assert!(
        m.reasons
            .iter()
            .any(|r| r.starts_with("lockfile_without_locking"))
    );
}

// ------------------------------------------------- Maven model rules (v4)

fn one_repo(files: Vec<(&'static str, &'static str)>) -> Vec<Spec<'static>> {
    vec![("app", "refs/heads/main", files)]
}

#[test]
fn maven_profile_property_override_qualifies_the_main_value() {
    let pom = |activation: &str| {
        format!(
            r#"<project>
  <groupId>org.acme</groupId><artifactId>app</artifactId><version>1</version>
  <properties><spark.version>2.4.8</spark.version></properties>
  <dependencies><dependency><groupId>org.apache.spark</groupId><artifactId>spark-core</artifactId><version>${{spark.version}}</version></dependency></dependencies>
  <profiles><profile><id>spark3</id>{activation}
    <properties><spark.version>3.5.1</spark.version></properties>
  </profile></profiles>
</project>"#
        )
    };
    let active = pom("<activation><activeByDefault>true</activeByDefault></activation>");
    let spec: Vec<Spec<'_>> = vec![("app", "refs/heads/main", vec![("pom.xml", active.as_str())])];
    let m = module_facts(&maven_snaps(&spec), "app", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.apache.spark:spark-core", Role::Direct));
    assert_eq!(s.kind, ValueKind::Unresolved, "{s:?}");
    assert_eq!(s.reason.as_deref(), Some("profile_dependent spark3"));
    let pf = m
        .facts
        .iter()
        .find(|f| {
            f.name == "org.apache.spark:spark-core"
                && f.condition.as_deref() == Some("profile:spark3")
        })
        .expect("profile fact");
    assert_eq!(build(&m, pf).value.as_deref(), Some("3.5.1"));
    // Near miss: a profile only `-P` activates leaves the default exact.
    let manual = pom("");
    let spec: Vec<Spec<'_>> = vec![("app", "refs/heads/main", vec![("pom.xml", manual.as_str())])];
    let m = module_facts(&maven_snaps(&spec), "app", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.apache.spark:spark-core", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some("2.4.8"), ValueKind::Exact)
    );
    assert!(
        m.facts
            .iter()
            .any(|f| f.condition.as_deref() == Some("profile:spark3"))
    );
}

#[test]
fn maven_local_parent_profiles_are_noted() {
    let parent = r#"<project>
  <groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version>
  <profiles><profile><id>x</id><properties><a>1</a></properties></profile></profiles>
</project>"#;
    let child = r#"<project>
  <parent><groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version></parent>
  <artifactId>c</artifactId>
</project>"#;
    let snaps = maven_snaps(&one_repo(vec![("pom.xml", parent), ("c/pom.xml", child)]));
    let m = module_facts(&snaps, "app", "refs/heads/main", "c/pom.xml");
    assert!(
        m.sources.iter().any(|s| s.kind == SourceKind::Parent
            && s.notes.iter().any(|n| n.starts_with("profiles_ignored"))),
        "{:?}",
        m.sources
    );
}

#[test]
fn maven_child_bom_import_discards_the_parents_import_of_the_same_bom() {
    let parent = r#"<project>
  <groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.bom</groupId><artifactId>b</artifactId><version>1</version><type>pom</type><scope>import</scope></dependency>
  </dependencies></dependencyManagement>
</project>"#;
    let child = r#"<project>
  <parent><groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version></parent>
  <artifactId>c</artifactId>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.bom</groupId><artifactId>b</artifactId><version>2</version><type>pom</type><scope>import</scope></dependency>
  </dependencies></dependencyManagement>
  <dependencies><dependency><groupId>org.example</groupId><artifactId>x</artifactId></dependency></dependencies>
</project>"#;
    let b1 = r#"<project><groupId>org.bom</groupId><artifactId>b</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.example</groupId><artifactId>x</artifactId><version>1.0</version></dependency>
  </dependencies></dependencyManagement></project>"#;
    let b2 = r#"<project><groupId>org.bom</groupId><artifactId>b</artifactId><version>2</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.example</groupId><artifactId>other</artifactId><version>9</version></dependency>
  </dependencies></dependencyManagement></project>"#;
    let spec: Vec<Spec<'_>> = vec![
        (
            "app",
            "refs/heads/main",
            vec![("pom.xml", parent), ("c/pom.xml", child)],
        ),
        ("bom", "refs/tags/v1", vec![("pom.xml", b1)]),
        ("bom", "refs/tags/v2", vec![("pom.xml", b2)]),
    ];
    let m = module_facts(&maven_snaps(&spec), "app", "refs/heads/main", "c/pom.xml");
    let s = build(&m, fact(&m, "org.example:x", Role::Direct));
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (None, ValueKind::Unresolved),
        "{s:?}"
    );
    assert!(
        !m.facts
            .iter()
            .any(|f| f.name == "org.example:x" && f.role == Role::Managed)
    );
}

#[test]
fn maven_management_keys_on_type_and_classifier() {
    let parent = r#"<project>
  <groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>g</groupId><artifactId>a</artifactId><version>1.0</version></dependency>
  </dependencies></dependencyManagement>
</project>"#;
    let child = r#"<project>
  <parent><groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version></parent>
  <artifactId>c</artifactId>
  <dependencyManagement><dependencies>
    <dependency><groupId>g</groupId><artifactId>a</artifactId><version>2.0</version><type>test-jar</type></dependency>
  </dependencies></dependencyManagement>
  <dependencies>
    <dependency><groupId>g</groupId><artifactId>a</artifactId></dependency>
    <dependency><groupId>g</groupId><artifactId>a</artifactId><type>test-jar</type><scope>test</scope></dependency>
  </dependencies>
</project>"#;
    let snaps = maven_snaps(&one_repo(vec![("pom.xml", parent), ("c/pom.xml", child)]));
    let m = module_facts(&snaps, "app", "refs/heads/main", "c/pom.xml");
    let jar = m
        .facts
        .iter()
        .find(|f| f.name == "g:a" && f.role == Role::Direct && f.scope == Scope::Compile)
        .expect("jar fact");
    assert_eq!(build(&m, jar).value.as_deref(), Some("1.0"));
    let tj = m
        .facts
        .iter()
        .find(|f| f.name == "g:a" && f.role == Role::Direct && f.scope == Scope::Test)
        .expect("test-jar fact");
    assert_eq!(build(&m, tj).value.as_deref(), Some("2.0"));
}

#[test]
fn maven_parent_dependencies_are_inherited_facts() {
    let parent = r#"<project>
  <groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.bom</groupId><artifactId>lb</artifactId><version>1</version><type>pom</type><scope>import</scope></dependency>
  </dependencies></dependencyManagement>
  <dependencies>
    <dependency><groupId>org.projectlombok</groupId><artifactId>lombok</artifactId><version>1.18.30</version></dependency>
    <dependency><groupId>g</groupId><artifactId>over</artifactId><version>1</version></dependency>
  </dependencies>
</project>"#;
    let child = r#"<project>
  <parent><groupId>org.acme</groupId><artifactId>p</artifactId><version>1</version></parent>
  <artifactId>c</artifactId>
  <dependencies><dependency><groupId>g</groupId><artifactId>over</artifactId><version>2</version></dependency></dependencies>
</project>"#;
    let lb = r#"<project><groupId>org.bom</groupId><artifactId>lb</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.projectlombok</groupId><artifactId>lombok</artifactId><version>1.18.32</version></dependency>
  </dependencies></dependencyManagement></project>"#;
    let spec: Vec<Spec<'_>> = vec![
        (
            "app",
            "refs/heads/main",
            vec![("pom.xml", parent), ("c/pom.xml", child)],
        ),
        ("lb", "refs/heads/main", vec![("pom.xml", lb)]),
    ];
    let m = module_facts(&maven_snaps(&spec), "app", "refs/heads/main", "c/pom.xml");
    let l = fact(&m, "org.projectlombok:lombok", Role::Direct);
    assert!(l.declared_at.is_none());
    assert!(l.notes.iter().any(|n| n == "inherited"));
    let s = build(&m, l);
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some("1.18.30"), ValueKind::Exact)
    );
    assert_eq!(
        s.hops.last().map(|h| h.at.render()).as_deref(),
        Some("app@main:pom.xml#L7")
    );
    // The child's own declaration replaces the parent's.
    let over: Vec<&Fact> = m
        .facts
        .iter()
        .filter(|f| f.name == "g:over" && f.role == Role::Direct)
        .collect();
    assert_eq!(over.len(), 1);
    assert_eq!(build(&m, over[0]).value.as_deref(), Some("2"));
}

#[test]
fn maven_inherited_dependency_of_a_hidden_parent_equals_absent() {
    let parent = |v: &str| {
        format!(
            r#"<project>
  <groupId>org.acme</groupId><artifactId>corp-parent</artifactId><version>7</version>
  <dependencies>
    <dependency><groupId>org.secret</groupId><artifactId>agent</artifactId><version>{v}</version><scope>test</scope></dependency>
  </dependencies>
</project>"#
        )
    };
    let child = r#"<project>
  <parent><groupId>org.acme</groupId><artifactId>corp-parent</artifactId><version>7</version><relativePath/></parent>
  <artifactId>svc</artifactId>
</project>"#;
    let (p1, p2) = (parent("1.0"), parent("2.0"));
    let spec: Vec<Spec<'_>> = vec![
        ("app", "refs/heads/main", vec![("pom.xml", child)]),
        ("parent", "refs/tags/v7", vec![("pom.xml", p1.as_str())]),
        ("fork", "refs/tags/v7", vec![("pom.xml", p2.as_str())]),
    ];
    let out = assert_hidden_equals_absent(&spec, "app", "refs/heads/main", "pom.xml", &|r, _| {
        r == "parent"
    });
    assert!(out.values().any(|v| v.contains("2.0")), "{out:#?}");
    let out = assert_hidden_equals_absent(&spec, "app", "refs/heads/main", "pom.xml", &|r, _| {
        r != "app"
    });
    assert!(out.is_empty(), "{out:#?}");
    // Both visible: one fact, the two publishers disagree.
    let m = module_facts(&maven_snaps(&spec), "app", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.secret:agent", Role::Direct));
    assert_eq!(s.reason.as_deref(), Some("ambiguous_source"));
}

// --------------------------------------------- caps, ties and scope (v4)

fn wide_bom(n: usize) -> String {
    let mut s = String::from(
        "<project><groupId>org.bom</groupId><artifactId>t</artifactId><version>1</version>\n<dependencyManagement><dependencies>\n",
    );
    for i in 0..n {
        s.push_str(&format!(
            "<dependency><groupId>org.ext</groupId><artifactId>e{i}</artifactId><version>1</version><type>pom</type><scope>import</scope></dependency>\n"
        ));
    }
    s.push_str("</dependencies></dependencyManagement></project>");
    s
}

#[test]
fn maven_hidden_bom_cannot_spend_a_visible_bom_s_budget() {
    let t = wide_bom(300);
    let app = two_imports("t", "b", false);
    let spec: Vec<Spec<'_>> = vec![
        ("app", "refs/heads/main", vec![("pom.xml", app.as_str())]),
        ("bom-t", "refs/heads/main", vec![("pom.xml", t.as_str())]),
        ("bom-b", "refs/heads/main", vec![("pom.xml", BOM_B)]),
    ];
    let out = assert_hidden_equals_absent(&spec, "app", "refs/heads/main", "pom.xml", &|r, _| {
        r == "bom-t"
    });
    assert!(
        out.keys().any(|k| k.starts_with("org.example:y Managed")),
        "{out:#?}"
    );
    // The module reasons carry no cap: bom-t's subtree spent its own budget.
    let m = module_facts(&maven_snaps(&spec), "app", "refs/heads/main", "pom.xml");
    assert!(m.reasons.is_empty(), "{:?}", m.reasons);
    // bom-t's subtree past its budget is a sentinel nested under bom-t.
    assert!(
        m.sources
            .iter()
            .any(|s| s.notes.iter().any(|n| n == CAP_SENTINEL) && s.under.is_some()),
        "{:?}",
        m.sources.len()
    );
    // The module's own imports past its budget are a sentinel, not silence.
    let own = wide_bom(300).replace("<artifactId>t</artifactId>", "<artifactId>app</artifactId>");
    let spec: Vec<Spec<'_>> = vec![("app", "refs/heads/main", vec![("pom.xml", own.as_str())])];
    let m = module_facts(&maven_snaps(&spec), "app", "refs/heads/main", "pom.xml");
    assert!(m.reasons.iter().any(|r| r == "bom_cap"), "{:?}", m.reasons);
    assert!(
        m.sources
            .iter()
            .any(|s| s.notes.iter().any(|n| n == CAP_SENTINEL))
    );
}

#[test]
fn maven_managed_scope_comes_from_the_selected_entry() {
    let t = r#"<project><groupId>org.bom</groupId><artifactId>t</artifactId><version>1</version>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.example</groupId><artifactId>y</artifactId><version>9</version><scope>test</scope></dependency>
  </dependencies></dependencyManagement></project>"#;
    let app = two_imports("t", "b", false);
    let spec: Vec<Spec<'_>> = vec![
        ("app", "refs/heads/main", vec![("pom.xml", app.as_str())]),
        ("bom-t", "refs/heads/main", vec![("pom.xml", t)]),
        ("bom-b", "refs/heads/main", vec![("pom.xml", BOM_B)]),
    ];
    let out = assert_hidden_equals_absent(&spec, "app", "refs/heads/main", "pom.xml", &|r, _| {
        r == "bom-t"
    });
    assert!(!out.keys().any(|k| k.contains("Test")), "{out:#?}");
    // Every visible: bom-t's entry is selected, with its scope.
    let m = module_facts(&maven_snaps(&spec), "app", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.example:y", Role::Managed));
    assert_eq!(
        (s.value.as_deref(), s.scope),
        (Some("9"), Some(Scope::Test))
    );
    // Order swapped: bom-b's entry (no scope) wins.
    let app = two_imports("b", "t", false);
    let spec: Vec<Spec<'_>> = vec![
        ("app", "refs/heads/main", vec![("pom.xml", app.as_str())]),
        ("bom-t", "refs/heads/main", vec![("pom.xml", t)]),
        ("bom-b", "refs/heads/main", vec![("pom.xml", BOM_B)]),
    ];
    let m = module_facts(&maven_snaps(&spec), "app", "refs/heads/main", "pom.xml");
    let s = build(&m, fact(&m, "org.example:y", Role::Managed));
    assert_eq!(
        (s.value.as_deref(), s.scope),
        (Some("2.0"), Some(Scope::Compile))
    );
}

#[test]
fn maven_hidden_forks_cannot_push_out_a_visible_publisher() {
    let c320 = consumer("3.2.0");
    let forks: Vec<String> = (0..17)
        .map(|i| format!("aa-fork-{i:02}/platform"))
        .collect();
    let mut spec: Vec<Spec<'_>> = vec![
        (
            "acme/api",
            "refs/heads/main",
            vec![("pom.xml", c320.as_str())],
        ),
        (
            "acme/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
    ];
    for f in &forks {
        spec.push((f.as_str(), "refs/tags/v3.2.0", vec![("pom.xml", BOM_320)]));
    }
    let out =
        assert_hidden_equals_absent(&spec, "acme/api", "refs/heads/main", "pom.xml", &|r, _| {
            r.starts_with("aa-fork-")
        });
    let codec = out
        .iter()
        .find(|(k, _)| k.starts_with("org.example:codec Direct") && k.ends_with("build"))
        .map(|(_, v)| v.clone())
        .expect("codec");
    assert!(codec.contains("\"1.15\""), "{codec}");
    // Every visible: 18 publishers exceed MAX_TIES, and the answer says so.
    let m = module_facts(
        &maven_snaps(&spec),
        "acme/api",
        "refs/heads/main",
        "pom.xml",
    );
    let s = build(&m, fact(&m, "org.example:codec", Role::Direct));
    assert_eq!(
        s.reason.as_deref(),
        Some("tie_cap org.example:platform:3.2.0"),
        "{s:?}"
    );
    // More publishers than are stored: unknown for everyone, never silent.
    let many: Vec<String> = (0..70)
        .map(|i| format!("zz-fork-{i:02}/platform"))
        .collect();
    let mut spec: Vec<Spec<'_>> = vec![
        (
            "acme/api",
            "refs/heads/main",
            vec![("pom.xml", c320.as_str())],
        ),
        (
            "acme/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
    ];
    for f in &many {
        spec.push((f.as_str(), "refs/tags/v3.2.0", vec![("pom.xml", BOM_320)]));
    }
    let m = module_facts(
        &maven_snaps(&spec),
        "acme/api",
        "refs/heads/main",
        "pom.xml",
    );
    let f = fact(&m, "org.example:codec", Role::Direct);
    let only_acme = |r: &str, _: &str| r.starts_with("acme/");
    let s = select(&m.sources, f, Slot::Build, &only_acme).expect("selection");
    assert_eq!(
        s.reason.as_deref(),
        Some("tie_cap org.example:platform:3.2.0"),
        "{s:?}"
    );
}

#[test]
fn maven_unstored_publishers_are_a_module_reason() {
    // 64 hidden forks sort before the only visible publisher: it is not
    // stored, so facts only it would supply do not exist. The module
    // reason (shown to every caller) says so.
    let c320 = consumer("3.2.0");
    let forks: Vec<String> = (0..64)
        .map(|i| format!("aa-fork-{i:02}/platform"))
        .collect();
    let mut spec: Vec<Spec<'_>> = vec![
        (
            "acme/api",
            "refs/heads/main",
            vec![("pom.xml", c320.as_str())],
        ),
        (
            "zz-visible/platform",
            "refs/tags/v3.2.0",
            vec![("pom.xml", BOM_320)],
        ),
    ];
    for f in &forks {
        spec.push((f.as_str(), "refs/tags/v3.2.0", vec![("pom.xml", BOM_320)]));
    }
    let m = module_facts(
        &maven_snaps(&spec),
        "acme/api",
        "refs/heads/main",
        "pom.xml",
    );
    assert!(
        m.reasons
            .iter()
            .any(|r| r == "tie_cap org.example:platform:3.2.0"),
        "{:?}",
        m.reasons
    );
    let mine = |r: &str, _: &str| r == "acme/api" || r == "zz-visible/platform";
    let s = select(
        &m.sources,
        fact(&m, "org.example:codec", Role::Direct),
        Slot::Build,
        &mine,
    )
    .expect("selection");
    assert_eq!(
        s.reason.as_deref(),
        Some("tie_cap org.example:platform:3.2.0")
    );
    // Near miss: 63 forks, the visible one is stored and answers.
    let spec: Vec<Spec<'_>> = spec
        .into_iter()
        .filter(|(r, _, _)| *r != "aa-fork-63/platform")
        .collect();
    let m = module_facts(
        &maven_snaps(&spec),
        "acme/api",
        "refs/heads/main",
        "pom.xml",
    );
    assert!(m.reasons.is_empty(), "{:?}", m.reasons);
    let s = select(
        &m.sources,
        fact(&m, "org.example:codec", Role::Direct),
        Slot::Build,
        &mine,
    )
    .expect("selection");
    assert_eq!(s.value.as_deref(), Some("1.15"));
}

// ------------------------------------------------- Kotlin shorthand (§5.3)

fn kt(spec: &[Spec<'_>], path: &str, name: &str) -> Selection {
    let m = gradle_facts(spec, "k", path);
    build(&m, gfact(&m, name, Role::Direct))
}

const STDLIB: &str = "org.jetbrains.kotlin:kotlin-stdlib";

#[test]
fn kotlin_shorthand_explicit_version_is_a_requirement() {
    let spec: Vec<Spec<'_>> = vec![(
        "k",
        "refs/heads/main",
        vec![(
            "build.gradle.kts",
            "plugins { kotlin(\"jvm\") version \"2.0.0\" }\ndependencies {\n    implementation(kotlin(\"stdlib\", \"1.9.22\"))\n    implementation(kotlin(\"reflect\", kotlinVersion))\n}\n",
        )],
    )];
    let s = kt(&spec, "build.gradle.kts", STDLIB);
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some(">=1.9.22"), ValueKind::Range)
    );
    assert_eq!(s.source, "declared");
    let m = gradle_facts(&spec, "k", "build.gradle.kts");
    // A non-literal version argument is not a `kotlin("x", "V")` call
    // with a literal: a computed dependency, never a guessed value.
    assert!(
        m.reasons.iter().any(|r| r == "computed_dependency"),
        "{:?}",
        m.reasons
    );
    assert!(!m.facts.iter().any(|f| f.name.ends_with("kotlin-reflect")));
}

#[test]
fn kotlin_shorthand_defaults_from_core_libraries_then_kgp() {
    let with_core = "plugins { kotlin(\"jvm\") version \"2.0.0\" }\nkotlin { coreLibrariesVersion = \"1.8.0\" }\ndependencies { implementation(kotlin(\"stdlib\")) }\n";
    let spec: Vec<Spec<'_>> = vec![(
        "k",
        "refs/heads/main",
        vec![("build.gradle.kts", with_core)],
    )];
    let s = kt(&spec, "build.gradle.kts", STDLIB);
    assert_eq!(
        (s.value.as_deref(), s.source.as_str()),
        (Some(">=1.8.0"), "core_libraries_version")
    );
    let kgp_only = "plugins { kotlin(\"jvm\") version \"2.0.0\" }\ndependencies {\n    implementation(kotlin(\"stdlib\"))\n    testImplementation(kotlin(\"test\"))\n}\n";
    let spec: Vec<Spec<'_>> = vec![("k", "refs/heads/main", vec![("build.gradle.kts", kgp_only)])];
    let s = kt(&spec, "build.gradle.kts", STDLIB);
    assert_eq!(
        (s.value.as_deref(), s.kind, s.source.as_str()),
        (Some(">=2.0.0"), ValueKind::Range, "kgp_default")
    );
    assert!(
        s.hops
            .iter()
            .any(|h| h.role == "kotlin_plugin" && h.at.render() == "k@main:build.gradle.kts#L1"),
        "{s:?}"
    );
    let s = kt(
        &spec,
        "build.gradle.kts",
        "org.jetbrains.kotlin:kotlin-test",
    );
    assert_eq!(s.value.as_deref(), Some(">=2.0.0"));
}

#[test]
fn kotlin_shorthand_kgp_from_root_settings_catalog_and_classpath() {
    let sub =
        "plugins { kotlin(\"jvm\") }\ndependencies { implementation(kotlin(\"stdlib-jdk8\")) }\n";
    // Root plugins block, `apply false`.
    let spec: Vec<Spec<'_>> = vec![(
        "k",
        "refs/heads/main",
        vec![
            ("settings.gradle.kts", "include(\":lib\")\n"),
            (
                "build.gradle.kts",
                "plugins {\n    kotlin(\"jvm\") version \"1.9.24\" apply false\n}\n",
            ),
            ("lib/build.gradle.kts", sub),
        ],
    )];
    let s = kt(
        &spec,
        "lib/build.gradle.kts",
        "org.jetbrains.kotlin:kotlin-stdlib-jdk8",
    );
    assert_eq!(s.value.as_deref(), Some(">=1.9.24"));
    assert!(
        s.hops
            .iter()
            .any(|h| h.at.render() == "k@main:build.gradle.kts#L2"),
        "{s:?}"
    );
    // Settings `pluginManagement`.
    let spec: Vec<Spec<'_>> = vec![(
        "k",
        "refs/heads/main",
        vec![
            (
                "settings.gradle.kts",
                "pluginManagement {\n    plugins {\n        id(\"org.jetbrains.kotlin.jvm\") version \"2.0.10\"\n    }\n}\ninclude(\":lib\")\n",
            ),
            ("lib/build.gradle.kts", sub),
        ],
    )];
    let s = kt(
        &spec,
        "lib/build.gradle.kts",
        "org.jetbrains.kotlin:kotlin-stdlib-jdk8",
    );
    assert_eq!(s.value.as_deref(), Some(">=2.0.10"));
    assert!(
        s.hops
            .iter()
            .any(|h| h.at.render() == "k@main:settings.gradle.kts#L3"),
        "{s:?}"
    );
    // Catalog plugin alias with `version.ref`.
    let spec: Vec<Spec<'_>> = vec![(
        "k",
        "refs/heads/main",
        vec![
            (
                "gradle/libs.versions.toml",
                "[versions]\nkotlin = \"2.1.0\"\n[plugins]\nkotlin-jvm = { id = \"org.jetbrains.kotlin.jvm\", version.ref = \"kotlin\" }\n",
            ),
            (
                "build.gradle.kts",
                "plugins { alias(libs.plugins.kotlin.jvm) }\ndependencies { implementation(kotlin(\"stdlib\")) }\n",
            ),
        ],
    )];
    let s = kt(&spec, "build.gradle.kts", STDLIB);
    assert_eq!(s.value.as_deref(), Some(">=2.1.0"));
    assert!(
        s.hops.iter().any(|h| h.role == "catalog_version"
            && h.at.render() == "k@main:gradle/libs.versions.toml#L2"),
        "{s:?}"
    );
    // Groovy `buildscript` classpath.
    let spec: Vec<Spec<'_>> = vec![(
        "k",
        "refs/heads/main",
        vec![(
            "build.gradle",
            "buildscript {\n    dependencies {\n        classpath 'org.jetbrains.kotlin:kotlin-gradle-plugin:1.7.21'\n    }\n}\napply plugin: 'kotlin'\ndependencies {\n    implementation kotlin('stdlib')\n}\n",
        )],
    )];
    let s = kt(&spec, "build.gradle", STDLIB);
    assert_eq!(s.value.as_deref(), Some(">=1.7.21"));
}

#[test]
fn kotlin_shorthand_outside_the_family_or_without_kgp_is_unresolved() {
    // Outside {stdlib*, test*, reflect, annotations-common}: the plugin
    // version is not assumed (the documentation is silent).
    let spec: Vec<Spec<'_>> = vec![(
        "k",
        "refs/heads/main",
        vec![(
            "build.gradle.kts",
            "plugins { kotlin(\"jvm\") version \"2.0.0\" }\ndependencies {\n    implementation(kotlin(\"scripting-jvm\"))\n    implementation(kotlin(\"compiler-embeddable\"))\n    constraints { implementation(\"org.jetbrains.kotlin:kotlin-compiler-embeddable:1.9.0\") }\n}\n",
        )],
    )];
    let s = kt(
        &spec,
        "build.gradle.kts",
        "org.jetbrains.kotlin:kotlin-scripting-jvm",
    );
    assert_eq!(s.kind, ValueKind::Unresolved);
    assert_eq!(s.reason.as_deref(), Some("kgp_default_unverified 2.0.0"));
    // Near-miss: a local constraint answers instead of the unverified default.
    let s = kt(
        &spec,
        "build.gradle.kts",
        "org.jetbrains.kotlin:kotlin-compiler-embeddable",
    );
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some(">=1.9.0"), ValueKind::Range)
    );
    // No plugin version anywhere: unresolved, never guessed.
    let spec: Vec<Spec<'_>> = vec![(
        "k",
        "refs/heads/main",
        vec![(
            "build.gradle.kts",
            "plugins { kotlin(\"jvm\") }\ndependencies { implementation(kotlin(\"stdlib\")) }\n",
        )],
    )];
    let s = kt(&spec, "build.gradle.kts", STDLIB);
    assert_eq!(s.kind, ValueKind::Unresolved);
    assert_eq!(s.reason.as_deref(), Some("kotlin_plugin_version"));
    // A plugin version that is not a literal: unresolved with that reason.
    let spec: Vec<Spec<'_>> = vec![(
        "k",
        "refs/heads/main",
        vec![(
            "build.gradle.kts",
            "plugins { kotlin(\"jvm\") version embeddedKotlinVersion }\ndependencies { implementation(kotlin(\"stdlib\")) }\n",
        )],
    )];
    let s = kt(&spec, "build.gradle.kts", STDLIB);
    assert_eq!(s.kind, ValueKind::Unresolved);
    assert_eq!(
        s.reason.as_deref(),
        Some("unevaluated_expression kgp_default")
    );
    // A lock still decides first.
    let spec: Vec<Spec<'_>> = vec![(
        "k",
        "refs/heads/main",
        vec![
            (
                "build.gradle.kts",
                "plugins { kotlin(\"jvm\") version \"2.0.0\" }\ndependencyLocking { lockAllConfigurations() }\ndependencies { implementation(kotlin(\"stdlib\")) }\n",
            ),
            (
                "gradle.lockfile",
                "org.jetbrains.kotlin:kotlin-stdlib:2.0.0=compileClasspath,runtimeClasspath\nempty=\n",
            ),
        ],
    )];
    let s = kt(&spec, "build.gradle.kts", STDLIB);
    assert_eq!(
        (s.value.as_deref(), s.kind),
        (Some("2.0.0"), ValueKind::Exact)
    );
}

/// The project of a platform is where the settings put it.
#[test]
fn a_platform_of_the_build_is_found_by_its_settings() {
    let bom = |v: &str| format!("dependencies {{ constraints {{ api 'g:a:{v}' }} }}\n");
    let (one, other) = (bom("1.7"), bom("1.9"));
    let app = "dependencies {\n  implementation 'g:a:1.4'\n  implementation platform(project(':bom'))\n}\n";
    let value = |settings: &str| {
        let files = vec![
            ("settings.gradle", settings),
            ("app/build.gradle", app),
            ("bom/build.gradle", other.as_str()),
            ("x/build.gradle", one.as_str()),
        ];
        let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", files)];
        let m = gradle_facts(&spec, "g", "app/build.gradle");
        build(&m, gfact(&m, "g:a", Role::Direct)).value
    };
    let include = "include 'app', 'bom'\n";
    assert_eq!(value(include).as_deref(), Some(">=1.9"));
    let moved = format!("{include}project(':bom').projectDir = file('x')\n");
    assert_eq!(value(&moved).as_deref(), Some(">=1.7"));
    let renamed =
        "include 'app', 'bom', 'x'\nproject(':bom').name = 'z'\nproject(':x').name = 'bom'\n";
    assert_eq!(value(renamed).as_deref(), Some(">=1.7"));
    // There is none of that path, and the one in its folder is another.
    let none = format!("{include}project(':bom').name = 'z'\n");
    assert_eq!(value(&none).as_deref(), Some(">=1.4"));
}

/// A project that is not below its settings, or has some of its own, has the
/// forced version of the build that includes it, and so does one whose script
/// has another name.
#[test]
fn a_project_is_one_of_the_build_that_includes_it() {
    let app = "dependencies {\n  implementation 'g:a:1.4'\n}\n";
    let root = "subprojects { configurations.all { resolutionStrategy.force 'g:a:1.5' } }\n";
    let value = |settings: &str, script: &str, more: &[(&str, &str)]| {
        let mut files = vec![
            ("main/settings.gradle", settings),
            ("main/build.gradle", root),
            (script, app),
        ];
        files.extend_from_slice(more);
        let spec: Vec<Spec<'_>> = vec![("g", "refs/heads/main", files)];
        let m = gradle_facts(&spec, "g", script);
        build(&m, gfact(&m, "g:a", Role::Direct)).value
    };
    let beside = "include 'dep'\nproject(':dep').projectDir = file('../node/dep')\n";
    let own = [("main/dep/settings.gradle", "")];
    let named = "include 'dep'\nproject(':dep').buildFileName = 'x.gradle'\n";
    for (settings, script, more) in [
        ("include 'dep'\n", "main/dep/build.gradle", &[][..]),
        ("include 'dep'\n", "main/dep/build.gradle", &own),
        (beside, "node/dep/build.gradle", &[]),
        ("includeFlat 'dep'\n", "dep/build.gradle", &[]),
        (named, "main/dep/x.gradle", &[]),
    ] {
        let value = value(settings, script, more);
        assert_eq!(value.as_deref(), Some("1.5"), "{settings} {script}");
    }
    // Each script has its facts once, whatever its name is.
    let files = [
        (
            "settings.gradle",
            "include 'dep', 'b'\nproject(':dep').buildFileName = 'x.gradle'\n",
        ),
        ("dep/x.gradle", app),
        ("b/build.gradle", app),
    ];
    let g = GradleSnapshot::from_files(&snap("g", "main"), &self::files(&files), &Limits::DEFAULT);
    let all = g.resolve(None, &Limits::DEFAULT);
    let paths: Vec<&str> = all.iter().map(|m| m.manifest_path.as_str()).collect();
    assert_eq!(paths, ["b/build.gradle", "dep/x.gradle"]);
}

//! `published_form` end to end (`docs/design/serving-incremental.md` §7):
//! the transitive-21 shape on a synthetic corpus, the hidden-parent leak
//! case, and a v2 graph read as `not_computed`.
//!
//! The transitive-21 shape: a consumer depends on an aggregate artifact
//! of repo R; the aggregate's *published* POM drops its dependency on a
//! module of R (shaded, with a dependency-reduced POM), and that module
//! depends on the leaf. The graph models source-declared edges, so
//! `impact(leaf)` reaches the consumer; it must still do so (annotate,
//! never filter) and say that the path rests on an edge the published
//! artifact does not carry. All fixtures are synthetic; no build tool runs.

use std::collections::HashSet;
use std::sync::Arc;

use lanternfish_deps::jvm::{JvmCorpusParser, PomIndex};
use lanternfish_deps::query::{self, Filters, IMPACT_DEFAULT_SCOPES, ImpactOut, Visible};
use lanternfish_deps::{
    Corpus, EcosystemParser, FileKind, Limits, ParseInput, RepoMeta, SnapshotId, SnapshotResult,
    SourceFile, resolve, store,
};
use rusqlite::Connection;

const MAIN: &str = "refs/heads/main";

type RepoSpec<'a> = (&'a str, Vec<(&'a str, String)>);

fn source_files(spec: &[(&str, String)]) -> Vec<SourceFile> {
    spec.iter()
        .map(|(p, c)| SourceFile {
            path: (*p).into(),
            blob_oid: format!("{:040x}", blake(p, c)),
            kind: FileKind::Manifest,
            bytes: c.as_bytes().to_vec(),
        })
        .collect()
}

/// A stable fake blob id (no hashing crate needed).
fn blake(p: &str, c: &str) -> u128 {
    p.bytes()
        .chain(c.bytes())
        .fold(1469598103934665603u128, |h, b| {
            (h ^ u128::from(b)).wrapping_mul(1099511628211)
        })
}

fn snap(repo: &str) -> SnapshotId {
    SnapshotId {
        repo_id: repo.into(),
        ref_name: MAIN.into(),
        commit: format!("{:040x}", blake(repo, "")),
    }
}

/// Parse every repo with the corpus-wide POM index, resolve, and write an
/// in-memory graph.
fn graph(repos: &[RepoSpec<'_>]) -> Connection {
    let limits = Limits::DEFAULT;
    let mut index = PomIndex::new();
    for (repo, files) in repos {
        index.add_snapshot(&snap(repo), &source_files(files), &limits);
    }
    let parser = JvmCorpusParser::new(Arc::new(index));
    let mut corpus = Corpus::default();
    for (repo, files) in repos {
        let s = snap(repo);
        let fs = source_files(files);
        let output = parser.parse(&ParseInput {
            snapshot: &s,
            files: &fs,
            gitlinks: &[],
            superproject_url: "",
            limits: &limits,
        });
        corpus.repos.push(RepoMeta {
            repo_id: (*repo).into(),
            clone_url: format!("https://{repo}.git"),
            ref_commits: vec![s.commit.clone()],
            ref_names: vec![MAIN.into()],
            default_branch: MAIN.into(),
            history: Default::default(),
        });
        corpus.snapshots.push(SnapshotResult {
            snapshot: s,
            files_read: Default::default(),
            bytes_read: 0,
            output,
            facts: Default::default(),
        });
    }
    let resolved = resolve::resolve(&mut corpus);
    let mut conn = Connection::open_in_memory().unwrap();
    store::write_conn(&mut conn, &corpus, &resolved, &[("tier", "test".into())]).unwrap();
    conn
}

const LEAF: &str = "example.test/leaf";
const R: &str = "example.test/r";
const C: &str = "example.test/consumer";

fn leaf() -> RepoSpec<'static> {
    (
        LEAF,
        vec![(
            "pom.xml",
            "<project><groupId>org.leaf</groupId><artifactId>leaf</artifactId><version>1</version></project>"
                .into(),
        )],
    )
}

fn consumer() -> RepoSpec<'static> {
    (
        C,
        vec![(
            "pom.xml",
            r#"<project><groupId>org.c</groupId><artifactId>app</artifactId><version>1</version>
  <dependencies><dependency><groupId>org.r</groupId><artifactId>agg</artifactId><version>1</version></dependency></dependencies>
</project>"#
                .into(),
        )],
    )
}

const SHADE: &str = r#"<build><plugins><plugin><artifactId>maven-shade-plugin</artifactId>
  <executions><execution><phase>package</phase><goals><goal>shade</goal></goals></execution></executions>
  <configuration><artifactSet><includes><include>org.r:*</include></includes></artifactSet></configuration>
</plugin></plugins></build>"#;

/// Repo R: a root aggregator, `agg` (depends on `impl` unless
/// `agg_uses_impl` is false; shaded when `shade`), and `impl` (depends on
/// the leaf).
fn repo_r(shade: bool, agg_uses_impl: bool) -> RepoSpec<'static> {
    let root = r#"<project><groupId>org.r</groupId><artifactId>r-root</artifactId><version>1</version>
  <packaging>pom</packaging><modules><module>agg</module><module>impl</module></modules></project>"#;
    let parent = "<parent><groupId>org.r</groupId><artifactId>r-root</artifactId><version>1</version></parent>";
    let agg_dep = if agg_uses_impl {
        "<dependency><groupId>org.r</groupId><artifactId>impl</artifactId><version>1</version></dependency>"
    } else {
        ""
    };
    let agg = format!(
        "<project>{parent}<artifactId>agg</artifactId><dependencies>{agg_dep}</dependencies>{}</project>",
        if shade { SHADE } else { "" }
    );
    let imp = format!(
        r#"<project>{parent}<artifactId>impl</artifactId>
  <dependencies><dependency><groupId>org.leaf</groupId><artifactId>leaf</artifactId><version>1</version></dependency></dependencies>
</project>"#
    );
    (
        R,
        vec![
            ("pom.xml", root.into()),
            ("agg/pom.xml", agg),
            ("impl/pom.xml", imp),
        ],
    )
}

fn impact_of(conn: &Connection, repo: &str, vis: &Visible) -> Vec<ImpactOut> {
    query::impact(
        conn,
        repo,
        &IMPACT_DEFAULT_SCOPES,
        8,
        &Filters::default(),
        vis,
    )
    .unwrap()
    .results
}

fn consumer_result(results: &[ImpactOut]) -> &ImpactOut {
    results
        .iter()
        .find(|r| r.repo == C)
        .expect("the consumer stays an impact result (annotate, never filter)")
}

#[test]
fn transitive_21_shape_is_annotated_not_pruned() {
    let conn = graph(&[leaf(), repo_r(true, true), consumer()]);
    let results = impact_of(&conn, LEAF, &Visible::All);
    let r = consumer_result(&results);
    assert_eq!(r.depth, 2);
    assert_eq!(r.path.len(), 2);
    // Hop 0: consumer -> R through org.r:agg, a plain published edge.
    let h0 = &r.path[0];
    assert_eq!((h0.from.as_str(), h0.to.as_str()), (C, R));
    assert_eq!(h0.coordinate, "maven:org.r:agg");
    assert_eq!(h0.published_form.as_deref(), Some("confirmed"));
    assert!(h0.link.is_none());
    // Hop 1: R -> leaf, declared by `impl`. `agg` (which the consumer
    // consumes) reaches `impl` only through an edge its published POM drops.
    let h1 = &r.path[1];
    assert_eq!((h1.from.as_str(), h1.to.as_str()), (R, LEAF));
    assert_eq!(h1.published_form.as_deref(), Some("confirmed"));
    assert_eq!(h1.link.as_deref(), Some("internal"));
    assert_eq!(h1.link_form.as_deref(), Some("differs"));
    assert_eq!(r.path_form, "differs");
    assert_eq!(r.path_form_counts.differs, 1);
    assert_eq!(r.path_form_counts.confirmed, 1);
    // R itself (depth 1) is a plain result.
    let rr = results.iter().find(|x| x.repo == R).unwrap();
    assert_eq!(rr.path_form, "confirmed");

    // The internal edge itself says why.
    let deps = query::dependencies(
        &conn,
        R,
        &Filters {
            include_internal: true,
            ..Filters::default()
        },
        &Visible::All,
    )
    .unwrap();
    let e = deps
        .results
        .iter()
        .find(|e| e.module == "agg/pom.xml" && e.coordinate == "maven:org.r:impl")
        .expect("agg -> impl edge");
    assert_eq!(e.published_form.as_deref(), Some("differs"));
    assert_eq!(e.published_how.as_deref(), Some("bundled"));
    assert_eq!(e.published_why.as_deref(), Some("shade_reduced_pom"));
    let json = serde_json::to_string(e).unwrap();
    assert!(
        json.contains(r#""published_form":"differs","published_how":"bundled","published_why":"shade_reduced_pom""#),
        "{json}"
    );
}

#[test]
fn near_miss_without_shade_is_confirmed() {
    let conn = graph(&[leaf(), repo_r(false, true), consumer()]);
    let results = impact_of(&conn, LEAF, &Visible::All);
    let r = consumer_result(&results);
    assert_eq!(r.path[1].link.as_deref(), Some("internal"));
    assert_eq!(r.path[1].link_form.as_deref(), Some("confirmed"));
    assert_eq!(r.path_form, "confirmed");
    assert_eq!(r.path_form_counts.confirmed, 2);
}

#[test]
fn near_miss_without_the_internal_edge_is_unlinked() {
    let conn = graph(&[leaf(), repo_r(false, false), consumer()]);
    let results = impact_of(&conn, LEAF, &Visible::All);
    let r = consumer_result(&results);
    assert_eq!(r.path[1].link.as_deref(), Some("unlinked"));
    assert!(r.path[1].link_form.is_none());
    assert_eq!(r.path_form, "unchecked");
}

const PARENT: &str = "example.test/parent";
const USER: &str = "example.test/user";

/// A corpus parent whose only contribution is a shade plugin.
fn parent_repo() -> RepoSpec<'static> {
    (
        PARENT,
        vec![(
            "pom.xml",
            format!(
                "<project><groupId>org.p</groupId><artifactId>p-parent</artifactId><version>1</version><packaging>pom</packaging>{SHADE}</project>"
            ),
        )],
    )
}

fn user_repo() -> RepoSpec<'static> {
    (
        USER,
        vec![(
            "pom.xml",
            r#"<project><parent><groupId>org.p</groupId><artifactId>p-parent</artifactId><version>1</version></parent>
  <groupId>org.u</groupId><artifactId>user</artifactId><version>1</version>
  <dependencies><dependency><groupId>org.r</groupId><artifactId>agg</artifactId><version>1</version></dependency></dependencies>
</project>"#
                .into(),
        )],
    )
}

fn only(repos: &[&str]) -> Visible {
    Visible::Refs(
        repos
            .iter()
            .map(|r| ((*r).to_string(), MAIN.to_string()))
            .collect::<HashSet<_>>(),
    )
}

#[test]
fn a_hidden_parent_reads_like_an_absent_one() {
    let with_parent = graph(&[parent_repo(), user_repo(), repo_r(false, true)]);
    let without_parent = graph(&[user_repo(), repo_r(false, true)]);
    let edge = |conn: &Connection, vis: &Visible| {
        let deps = query::dependencies(conn, USER, &Filters::default(), vis).unwrap();
        let e = deps
            .results
            .iter()
            .find(|e| e.coordinate == "maven:org.r:agg")
            .unwrap()
            .clone();
        (
            e.published_form,
            e.published_how,
            e.published_why,
            serde_json::to_value(&deps.results).unwrap(),
        )
    };
    // Visible parent: the shade it contributes is the verdict.
    let (f, how, _, _) = edge(&with_parent, &Visible::All);
    assert_eq!(f.as_deref(), Some("differs"));
    assert_eq!(how.as_deref(), Some("bundled"));
    // Hidden parent == absent parent, byte for byte on the edge list.
    let vis = only(&[USER, R]);
    let hidden = edge(&with_parent, &vis);
    let absent = edge(&without_parent, &vis);
    assert_eq!(hidden.0.as_deref(), Some("unchecked"));
    assert_eq!(hidden.2.as_deref(), Some("external_parent"));
    assert_eq!(hidden.3, absent.3);
    // Impact paths through the user's edge carry the same masked form.
    let p_hidden = impact_of(&with_parent, R, &vis);
    let p_absent = impact_of(&without_parent, R, &vis);
    assert_eq!(
        serde_json::to_value(&p_hidden).unwrap(),
        serde_json::to_value(&p_absent).unwrap()
    );
}

/// A copy of the parent POM (at `version`) in another repo.
fn parent_copy(repo: &'static str, version: &str) -> RepoSpec<'static> {
    (
        repo,
        vec![(
            "pom.xml",
            format!(
                "<project><groupId>org.p</groupId><artifactId>p-parent</artifactId><version>{version}</version><packaging>pom</packaging>{SHADE}</project>"
            ),
        )],
    )
}

/// The agg edge of USER and the whole `dependencies` + `impact` answers,
/// as `vis` sees them.
fn user_answers(conn: &Connection, vis: &Visible) -> (Option<String>, serde_json::Value) {
    let deps = query::dependencies(conn, USER, &Filters::default(), vis).unwrap();
    let form = deps
        .results
        .iter()
        .find(|e| e.coordinate == "maven:org.r:agg")
        .unwrap()
        .published_form
        .clone();
    let impact = impact_of(conn, R, vis);
    (
        form,
        serde_json::json!([
            serde_json::to_value(&deps.results).unwrap(),
            serde_json::to_value(&deps.diagnostics).unwrap(),
            serde_json::to_value(&impact).unwrap()
        ]),
    )
}

/// A hidden repo that publishes a parent candidate next to a visible one
/// (same GA and version, or the version the child asks for while the
/// visible one has another) must not change what the caller sees: the
/// answer equals the corpus without the hidden repo (§7.4).
#[test]
fn a_hidden_parent_candidate_next_to_a_visible_one_reads_like_an_absent_one() {
    const HIDDEN: &str = "example.test/hidden-parent";
    let vis = only(&[USER, R, PARENT]);
    for (visible_version, hidden_version) in [("1", "1"), ("2", "1"), ("1", "2")] {
        let with_hidden = graph(&[
            parent_copy(PARENT, visible_version),
            parent_copy(HIDDEN, hidden_version),
            user_repo(),
            repo_r(false, true),
        ]);
        let without_hidden = graph(&[
            parent_copy(PARENT, visible_version),
            user_repo(),
            repo_r(false, true),
        ]);
        let a = user_answers(&with_hidden, &vis);
        let b = user_answers(&without_hidden, &vis);
        assert_eq!(a, b, "visible v{visible_version}, hidden v{hidden_version}");
        // A restricted caller never gets a verdict through a corpus parent.
        assert_eq!(a.0.as_deref(), Some("unchecked"));
    }
    // A caller who sees every ref of a corpus still answers per the
    // restricted rule (the server always passes `Visible::Refs`), and
    // `Visible::All` (no ACL) keeps the full verdict.
    let one = graph(&[parent_copy(PARENT, "1"), user_repo(), repo_r(false, true)]);
    let (f, _) = user_answers(&one, &Visible::All);
    assert_eq!(f.as_deref(), Some("differs"));
}

#[test]
fn a_v2_graph_reads_as_not_computed() {
    let dir = std::env::temp_dir().join(format!("lf-published-v2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("g.db");
    {
        let conn = graph(&[leaf(), repo_r(true, true), consumer()]);
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
    }
    {
        // Downgrade to the v2 layout: no published columns or basis table.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "UPDATE meta SET value = '2' WHERE key = 'schema_version';
             DROP TABLE published_basis;
             ALTER TABLE dependency DROP COLUMN published_form;
             ALTER TABLE dependency DROP COLUMN published_how;
             ALTER TABLE dependency DROP COLUMN published_why;",
        )
        .unwrap();
    }
    // It is not opened as it stands, only read by the same queries.
    assert!(store::open_read_only(&path).is_err());
    let conn = Connection::open(&path).unwrap();
    assert!(!store::has_published_form(&conn).unwrap());
    let deps = query::dependencies(
        &conn,
        R,
        &Filters {
            include_internal: true,
            ..Filters::default()
        },
        &Visible::All,
    )
    .unwrap();
    assert!(!deps.results.is_empty());
    for e in &deps.results {
        if e.scopes.iter().any(|s| s == "build-plugin") {
            assert!(e.published_form.is_none(), "{e:?}");
            continue;
        }
        assert_eq!(e.published_form.as_deref(), Some("unchecked"), "{e:?}");
        assert_eq!(e.published_why.as_deref(), Some("not_computed"));
    }
    let results = impact_of(&conn, LEAF, &Visible::All);
    let r = consumer_result(&results);
    assert_eq!(r.path_form, "unchecked");
    assert!(
        r.path
            .iter()
            .all(|h| h.published_why.as_deref() == Some("not_computed"))
    );
    drop(conn);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A graph that was built with other rules is refused by what serves it, and
/// read with a warning by the command line tool.
#[test]
fn a_graph_of_other_rules_is_refused_or_warned_of() {
    let dir = std::env::temp_dir().join(format!("lf-other-rules-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let conn = graph(&[leaf(), repo_r(true, true), consumer()]);
    let own = lanternfish_deps::facts::RESOLVER_VERSION;
    for (name, edit, says) in [
        ("right", "", None),
        (
            "older",
            "UPDATE meta SET value = '5'",
            Some("with version 5 of the rules"),
        ),
        (
            "newer",
            "UPDATE meta SET value = '900'",
            Some("with version 900 of the rules"),
        ),
        (
            "missing",
            "DELETE FROM meta",
            Some("without a version of the rules"),
        ),
    ] {
        let path = dir.join(format!("{name}.db"));
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        if !edit.is_empty() {
            Connection::open(&path)
                .unwrap()
                .execute_batch(&format!("{edit} WHERE key = 'bf_resolver_version'"))
                .unwrap();
        }
        let ran = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"))
            .arg("stats")
            .arg("--db")
            .arg(&path)
            .output()
            .unwrap();
        let warned = String::from_utf8(ran.stderr).unwrap();
        assert!(ran.status.success(), "{name}: {warned}");
        assert!(!ran.stdout.is_empty(), "{name}");
        // Readable all the same.
        store::open_read_only(&path).unwrap();
        let served = store::open_current(&path).map(|_| ());
        let Some(says) = says else {
            served.unwrap();
            assert_eq!(warned, "", "{name}");
            continue;
        };
        for text in [format!("{:#}", served.unwrap_err()), warned] {
            assert!(text.contains(says), "{name}: {text}");
            assert!(
                text.contains(&format!("this program has version {own}")),
                "{name}: {text}"
            );
            assert!(
                text.contains("run `lanternfish-deps build` again"),
                "{name}: {text}"
            );
        }
    }
    drop(conn);
    std::fs::remove_dir_all(&dir).unwrap();
}

// ------------------------------------------------- exposure (build-facts §3)
//
// The full transitive-21 chain (build-facts §9c "aggregate drop"):
// consumer -> starter -> aggregate (shaded with a dependency-reduced POM,
// or flattened with `<dependencies>remove</dependencies>`) -> module ->
// leaf. The consumer must stay an impact result of the leaf, qualified at
// the aggregate's internal link by `link_form = differs` and a
// `link_exposure` that names how the aggregate's published POM loses the
// module.

const STARTER: &str = "example.test/starter";
const APP: &str = "example.test/app";

const FLATTEN: &str = r#"<build><plugins><plugin><groupId>org.codehaus.mojo</groupId><artifactId>flatten-maven-plugin</artifactId>
  <configuration><pomElements><dependencies>remove</dependencies></pomElements></configuration>
  <executions><execution><id>flatten</id><phase>process-resources</phase><goals><goal>flatten</goal></goals></execution></executions>
</plugin></plugins></build>"#;

/// Repo R with `agg` rewritten by `rewrite` (`""` for none).
fn repo_r_with(rewrite: &str) -> RepoSpec<'static> {
    let (id, mut files) = repo_r(false, true);
    let parent = "<parent><groupId>org.r</groupId><artifactId>r-root</artifactId><version>1</version></parent>";
    files[1].1 = format!(
        "<project>{parent}<artifactId>agg</artifactId><dependencies>\
         <dependency><groupId>org.r</groupId><artifactId>impl</artifactId><version>1</version></dependency>\
         </dependencies>{rewrite}</project>"
    );
    (id, files)
}

fn starter() -> RepoSpec<'static> {
    (
        STARTER,
        vec![(
            "pom.xml",
            r#"<project><groupId>org.s</groupId><artifactId>starter</artifactId><version>1</version>
  <dependencies><dependency><groupId>org.r</groupId><artifactId>agg</artifactId><version>1</version></dependency></dependencies>
</project>"#
                .into(),
        )],
    )
}

fn app() -> RepoSpec<'static> {
    (
        APP,
        vec![(
            "pom.xml",
            r#"<project><groupId>org.a</groupId><artifactId>app</artifactId><version>1</version>
  <dependencies><dependency><groupId>org.s</groupId><artifactId>starter</artifactId><version>1</version></dependency></dependencies>
</project>"#
                .into(),
        )],
    )
}

fn r_edge(conn: &Connection, module: &str, coordinate: &str) -> query::EdgeOut {
    query::dependencies(
        conn,
        R,
        &Filters {
            include_internal: true,
            ..Filters::default()
        },
        &Visible::All,
    )
    .unwrap()
    .results
    .into_iter()
    .find(|e| e.module == module && e.coordinate == coordinate)
    .unwrap_or_else(|| panic!("{module} -> {coordinate}"))
}

#[test]
fn transitive_21_full_chain_names_how_the_aggregate_loses_the_module() {
    for (rewrite, how, why) in [
        (SHADE, "bundled", "shade_reduced_pom"),
        (FLATTEN, "dropped", "flatten_removes_dependencies"),
    ] {
        let conn = graph(&[leaf(), repo_r_with(rewrite), starter(), app()]);
        // The module's own edge to the leaf is published as declared.
        let leaf_edge = r_edge(&conn, "impl/pom.xml", "maven:org.leaf:leaf");
        assert_eq!(leaf_edge.published_form.as_deref(), Some("confirmed"));
        assert_eq!(leaf_edge.exposure, "transitive_compile");
        // The aggregate's edge to the module is not.
        let agg_edge = r_edge(&conn, "agg/pom.xml", "maven:org.r:impl");
        assert_eq!(agg_edge.published_form.as_deref(), Some("differs"));
        assert_eq!(agg_edge.published_how.as_deref(), Some(how));
        assert_eq!(agg_edge.published_why.as_deref(), Some(why));
        assert_eq!(agg_edge.exposure, how);

        // impact(leaf) still reaches the app through the starter:
        // annotate, never filter.
        let results = impact_of(&conn, LEAF, &Visible::All);
        let r = results
            .iter()
            .find(|r| r.repo == APP)
            .unwrap_or_else(|| panic!("{how}: app stays an impact result"));
        assert_eq!(r.depth, 3);
        let hops: Vec<(&str, &str)> = r
            .path
            .iter()
            .map(|h| (h.from.as_str(), h.to.as_str()))
            .collect();
        assert_eq!(hops, [(APP, STARTER), (STARTER, R), (R, LEAF)]);
        for h in &r.path {
            assert_eq!(h.published_form.as_deref(), Some("confirmed"), "{h:?}");
            assert_eq!(h.exposure, "transitive_compile", "{h:?}");
        }
        let at_r = &r.path[2];
        assert_eq!(at_r.link.as_deref(), Some("internal"));
        assert_eq!(at_r.link_form.as_deref(), Some("differs"));
        assert_eq!(at_r.link_exposure.as_deref(), Some(how));
        assert_eq!(r.path_form, "differs");
        assert_eq!(r.path_form_counts.differs, 1);
        // The starter's own path is qualified the same way.
        let s = results.iter().find(|r| r.repo == STARTER).unwrap();
        assert_eq!(s.path_form, "differs");
        assert_eq!(s.path[1].link_exposure.as_deref(), Some(how));

        // dependents(leaf) still lists R's module edge, qualified.
        let leaf_coord = query::parse_coordinate("maven:org.leaf:leaf").unwrap();
        let deps = query::dependents(&conn, &leaf_coord, None, &Filters::default(), &Visible::All)
            .unwrap();
        assert!(
            deps.results
                .iter()
                .any(|e| e.repo == R && e.exposure == "transitive_compile"),
            "{how}"
        );
    }
}

#[test]
fn transitive_21_near_miss_without_rewrite_is_transitive_compile() {
    let conn = graph(&[leaf(), repo_r_with(""), starter(), app()]);
    let agg_edge = r_edge(&conn, "agg/pom.xml", "maven:org.r:impl");
    assert_eq!(agg_edge.published_form.as_deref(), Some("confirmed"));
    assert_eq!(agg_edge.exposure, "transitive_compile");
    let results = impact_of(&conn, LEAF, &Visible::All);
    let r = results.iter().find(|r| r.repo == APP).unwrap();
    assert_eq!(r.path_form, "confirmed");
    assert_eq!(r.path[2].link_form.as_deref(), Some("confirmed"));
    assert_eq!(
        r.path[2].link_exposure.as_deref(),
        Some("transitive_compile")
    );
}

/// Exposure follows the verdict the caller sees: a hidden parent's shade
/// never shows as `bundled` (it reads `unknown`, like an absent parent).
#[test]
fn exposure_of_a_hidden_parent_reads_like_an_absent_one() {
    let with_parent = graph(&[parent_repo(), user_repo(), repo_r(false, true)]);
    let without_parent = graph(&[user_repo(), repo_r(false, true)]);
    let exposure = |conn: &Connection, vis: &Visible| {
        query::dependencies(conn, USER, &Filters::default(), vis)
            .unwrap()
            .results
            .into_iter()
            .find(|e| e.coordinate == "maven:org.r:agg")
            .unwrap()
            .exposure
    };
    assert_eq!(exposure(&with_parent, &Visible::All), "bundled");
    let vis = only(&[USER, R]);
    assert_eq!(exposure(&with_parent, &vis), "unknown");
    assert_eq!(exposure(&without_parent, &vis), "unknown");
    let p_hidden = impact_of(&with_parent, R, &vis);
    assert!(p_hidden[0].path.iter().all(|h| h.exposure == "unknown"));
}

/// A graph of an older layout is refused with what to do about it, also where it
/// is only read: its submodule pins are laid out otherwise, and it must not pass
/// for a graph without pins.
#[test]
fn a_graph_of_an_older_schema_is_refused() {
    let dir = std::env::temp_dir().join(format!("lf-old-schema-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for old in ["2", "3", "4", "5", "7", "9"] {
        let path = dir.join(format!("{old}.db"));
        let _ = std::fs::remove_file(&path);
        let conn = graph(&[leaf(), repo_r(true, true), consumer()]);
        conn.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
            [old],
        )
        .unwrap();
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        for opened in [store::open_read_only(&path), store::open_current(&path)] {
            let why = format!("{:#}", opened.map(|_| ()).unwrap_err());
            assert!(why.contains(&format!("graph schema {old} ")), "{why}");
            assert!(why.contains("rebuild it"), "{why}");
        }
        let ran = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"))
            .args(["stats", "--db"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(!ran.status.success());
        assert!(String::from_utf8_lossy(&ran.stderr).contains("rebuild it"));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

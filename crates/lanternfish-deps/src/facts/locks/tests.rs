//! Tests of the shared lock types, their place in `ParseOutput`, and the
//! schema.

use rusqlite::Connection;

use super::*;
use crate::model::{BuildSystem, DiagCode, Module, ModuleRole, Provenance};
use crate::parser::ParseOutput;

fn entry(name: &str) -> LockEntry {
    LockEntry {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        ..LockEntry::default()
    }
}

fn edge(child: u32, parent: u32) -> LockEdge {
    LockEdge {
        child,
        parent,
        kind: EdgeKind::Normal,
        one_of: false,
    }
}

fn draft(entries: usize, edges: Vec<LockEdge>) -> LockDraft {
    let mut g = LockDraft::new(LockFormat::Npm, Some("3".to_string()));
    g.entries = (0..entries).map(|i| entry(&format!("p{i}"))).collect();
    g.edges = edges;
    g
}

fn graph(entries: usize, edges: Vec<LockEdge>) -> LockGraph {
    draft(entries, edges).read_to_end(&LockCaps::DEFAULT)
}

fn occurrence(g: LockGraph) -> LockOccurrence {
    LockOccurrence::read("package-lock.json".into(), "b1".into(), g)
}

fn small() -> LockCaps {
    LockCaps {
        entries: 3,
        edges: 2,
        loose: 2,
        format_version_bytes: 4,
        ..LockCaps::DEFAULT
    }
}

// ------------------------------------------------- `ParseOutput::extend`

fn output(dir: &str, modules: usize, uses: &[u32]) -> ParseOutput {
    let provenance = Provenance {
        path: format!("{dir}/package.json"),
        line: Some(1),
        blob_oid: "b0".into(),
    };
    let mut lock = occurrence(graph(3, vec![edge(1, 0), edge(2, 1)]));
    lock.path = format!("{dir}/package-lock.json");
    lock.loose = vec![
        LockLoose { entry: 1, group: 0 },
        LockLoose { entry: 2, group: 0 },
    ];
    lock.modules = uses
        .iter()
        .map(|m| LockModule {
            module: ModuleIdx(*m),
            state: StartsState::Read,
            starts: vec![LockStart {
                entry: 1,
                kind: StartKind::Own,
            }],
        })
        .collect();
    ParseOutput {
        modules: (0..modules)
            .map(|i| Module {
                ecosystem: Ecosystem::Npm,
                build_system: BuildSystem::Npm,
                path: format!("{dir}/{i}"),
                manifest_path: format!("{dir}/{i}/package.json"),
                name: None,
                role: ModuleRole::Primary,
                parent: None,
                provenance: provenance.clone(),
            })
            .collect(),
        locks: vec![lock],
        ..ParseOutput::default()
    }
}

#[test]
fn extend_moves_the_modules_of_a_lockfile_and_nothing_else() {
    let mut out = output("a", 3, &[0, 2]);
    out.extend(output("b", 2, &[0, 1]));
    out.extend(output("c", 1, &[0]));

    let used: Vec<(&str, Vec<&str>)> = out
        .locks
        .iter()
        .map(|l| {
            let mods = l
                .modules
                .iter()
                .map(|m| out.modules[m.module.0 as usize].path.as_str())
                .collect();
            (l.path.as_str(), mods)
        })
        .collect();
    assert_eq!(
        used,
        [
            ("a/package-lock.json", vec!["a/0", "a/2"]),
            ("b/package-lock.json", vec!["b/0", "b/1"]),
            ("c/package-lock.json", vec!["c/0"]),
        ]
    );
    // Ordinals of entries belong to the lockfile.
    let first = &out.locks[0];
    for l in &out.locks[1..] {
        assert_eq!(l.content, first.content);
        assert_eq!(l.loose, first.loose);
        assert!(l.modules.iter().all(|m| m.starts[0].entry == 1));
    }
}

// ------------------------------------------------------ states, reasons

#[test]
fn states_and_reasons_round_trip() {
    for s in LockState::ALL {
        assert_eq!(LockState::from_name(s.as_str()), Some(s));
    }
    for r in LockReason::ALL {
        assert_eq!(LockReason::from_name(r.as_str()), Some(r));
    }
    for r in StartsReason::ALL {
        assert_eq!(StartsReason::from_name(r.as_str()), Some(r));
    }
    for f in LockFormat::ALL {
        assert_eq!(LockFormat::from_name(f.as_str()), Some(f));
    }
    assert_eq!(LockState::from_name("Read"), None);
    assert_eq!(LockReason::from_name("stale_lockfile"), None);
    assert_eq!(StartsReason::from_name("dangling"), None);
    assert_eq!(LockFormat::from_name(""), None);
}

#[test]
fn reasons_are_in_order_and_the_first_decides_the_state() {
    assert!(LockReason::ALL.windows(2).all(|w| w[0] < w[1]));
    // No reason that loses a part comes before one that loses the whole.
    assert!(
        LockReason::ALL
            .windows(2)
            .all(|w| w[0].state() >= w[1].state())
    );
    assert!(LockReason::ALL.iter().all(|r| r.state() != LockState::Read));
}

#[test]
fn every_status_round_trips_and_edges_are_never_better_than_entries() {
    for a in LockReason::ALL {
        for b in LockReason::ALL {
            let mut s = LockStatus::READ;
            s.lose_edges(b);
            assert_eq!(s.entries_state(), LockState::Read);
            assert_eq!(s.edges_reason(), Some(b));
            s.lose_entries(a);
            assert_eq!(s.entries_reason(), Some(a));
            assert_eq!(s.edges_reason(), Some(a.min(b)));
            assert!(s.edges_state() >= s.entries_state());
            assert_eq!(
                LockStatus::from_columns(
                    s.entries_state().as_str(),
                    s.entries_reason().map(LockReason::as_str),
                    s.edges_state().as_str(),
                    s.edges_reason().map(LockReason::as_str),
                ),
                Some(s)
            );
        }
    }
    let read = LockStatus::READ;
    assert_eq!(
        LockStatus::from_columns("read", None, "read", None),
        Some(read)
    );
}

#[test]
fn a_stored_status_that_does_not_add_up_is_refused() {
    for (es, er, gs, gr) in [
        ("read", Some("dangling"), "partial", Some("dangling")),
        ("partial", None, "partial", Some("dangling")),
        ("not_read", None, "not_read", None),
        // Edges that claim more than their entries.
        ("not_read", Some("size_cap"), "read", None),
        ("partial", Some("dangling"), "partial", Some("overrides")),
        ("read", None, "partial", Some("from_the_future")),
        ("", None, "read", None),
    ] {
        assert_eq!(
            LockStatus::from_columns(es, er, gs, gr),
            None,
            "{es} {er:?} {gs} {gr:?}"
        );
    }
}

#[test]
fn an_occurrence_is_the_worse_of_the_bytes_and_its_snapshot() {
    let mut bytes = LockStatus::READ;
    bytes.lose_edges(LockReason::ExtensionsNotStated);
    let mut here = LockStatus::READ;
    here.lose_entries(LockReason::Dangling);
    for s in [bytes.worse(here), here.worse(bytes)] {
        assert_eq!(s.entries_reason(), Some(LockReason::Dangling));
        assert_eq!(s.edges_reason(), Some(LockReason::Dangling));
    }
    assert_eq!(bytes.worse(LockStatus::READ), bytes);
}

fn open(name: &str, name_has_entry: bool) -> OpenEdge {
    OpenEdge {
        parent: 0,
        name: name.into(),
        range: "^1.0.0".into(),
        name_has_entry,
    }
}

fn classic(open: Vec<OpenEdge>) -> LockReading {
    let mut graph = graph(2, vec![edge(1, 0)]);
    graph.format = LockFormat::Yarn;
    LockReading::new(graph, open)
}

fn judge(reading: LockReading, members: &[&str]) -> LockOccurrence {
    LockOccurrence::judged("yarn.lock".into(), "b1".into(), reading, |e| {
        members.contains(&e.name.as_str())
    })
}

#[test]
fn an_occurrence_judges_every_open_edge() {
    use LockReason::{Dangling, MemberEdge, Overrides};
    let (none, other) = (|| open("a", false), || open("b", true));
    for (edges, members, entries_why, edges_why) in [
        (vec![], vec![], None, None),
        (vec![none()], vec!["a"], None, Some(MemberEdge)),
        (vec![other()], vec!["b"], None, Some(MemberEdge)),
        (vec![other()], vec![], None, Some(Overrides)),
        (vec![none()], vec![], Some(Dangling), Some(Dangling)),
        // Of several, the first reason in order of precedence.
        (vec![none(), other()], vec!["a"], None, Some(Overrides)),
        (
            vec![other(), none()],
            vec!["b"],
            Some(Dangling),
            Some(Dangling),
        ),
    ] {
        let reading = classic(edges);
        let o = judge(reading.clone(), &members);
        let case = format!("{:?} {members:?}", reading.open());
        assert_eq!(o.status.entries_reason(), entries_why, "{case}");
        assert_eq!(o.status.edges_reason(), edges_why, "{case}");
        // The graph is shared, so no member may show in it.
        assert_eq!(
            o.content,
            LockContent::Graph(Box::new(reading.graph.clone()))
        );
    }
}

#[test]
fn judging_does_not_improve_what_the_bytes_lost() {
    let mut reading = classic(vec![open("a", false)]);
    reading.graph.status.lose_edges(LockReason::EdgeCap);
    let o = judge(reading.clone(), &["a"]);
    assert_eq!(o.status, reading.graph.status);
    let o = judge(reading, &[]);
    assert_eq!(o.status.entries_reason(), Some(LockReason::Dangling));
    assert_eq!(o.status.edges_reason(), Some(LockReason::EdgeCap));
}

#[test]
fn open_edges_that_nobody_judged_are_never_read() {
    for name_has_entry in [false, true] {
        let reading = classic(vec![open("a", name_has_entry)]);
        let o = LockOccurrence::read("yarn.lock".into(), "b1".into(), reading);
        assert_eq!(o.status.entries_reason(), Some(LockReason::Dangling));
        assert_eq!(o.status.edges_reason(), Some(LockReason::Dangling));
    }
}

#[test]
fn starts_round_trip_and_impossible_pairs_are_refused() {
    let all = [
        StartsState::Read,
        StartsState::Partial(StartsReason::ManifestNotRead),
        StartsState::Partial(StartsReason::StaleLockfile),
        StartsState::Partial(StartsReason::DeclarationNotCompared),
        StartsState::Partial(StartsReason::PackageMissing),
        StartsState::Partial(StartsReason::PeerNotInstalled),
        StartsState::Partial(StartsReason::PackageNotReached),
        StartsState::Partial(StartsReason::OptionalNotRecorded),
        StartsState::Partial(StartsReason::OmittedBySettings),
        StartsState::Partial(StartsReason::PeersNotRecorded),
        StartsState::Partial(StartsReason::FeaturesNotRecorded),
        StartsState::NoOwnEntry,
        StartsState::LockfileNotRead,
    ];
    for s in all {
        assert_eq!(
            StartsState::from_columns(s.state().as_str(), s.reason().map(StartsReason::as_str)),
            Some(s)
        );
    }
    for (state, reason) in [
        ("read", Some("stale_lockfile")),
        ("partial", None),
        ("not_read", Some("manifest_not_read")),
        ("partial", Some("size_cap")),
        ("unknown", None),
    ] {
        assert_eq!(StartsState::from_columns(state, reason), None);
    }
}

#[test]
fn stored_numbers_round_trip_and_do_not_collide() {
    for s in EntrySource::ALL {
        assert_eq!(EntrySource::from_code(s.code()), Some(s));
    }
    assert_eq!(EntrySource::from_code(Some(0)), None);

    let mut edges = Vec::new();
    for kind in EdgeKind::ALL {
        for one_of in [false, true] {
            let e = LockEdge {
                child: 0,
                parent: 0,
                kind,
                one_of,
            };
            assert_eq!(
                LockEdge::from_kind_code(e.kind_code()),
                Some((kind, one_of))
            );
            edges.push(e.kind_code());
        }
        let start = StartKind::Direct(kind);
        assert_ne!(start.code(), StartKind::Own.code());
        assert_eq!(StartKind::from_code(start.code()), Some(start));
    }
    edges.sort_unstable();
    assert_eq!(edges, [0, 1, 2, 3, 4, 6, 8, 9, 10, 11, 12, 14]);
    assert_eq!(
        StartKind::from_code(StartKind::Own.code()),
        Some(StartKind::Own)
    );
    for bad in [-1, 5, 7, 13, 15, 16] {
        assert_eq!(LockEdge::from_kind_code(bad), None, "{bad}");
    }
    assert_eq!(StartKind::from_code(8), None);
}

// --------------------------------------------------------------- caps

#[test]
fn a_graph_at_its_caps_is_kept_and_its_edges_are_sorted() {
    let g = draft(3, vec![edge(2, 1), edge(1, 0), edge(2, 1)]).read_to_end(&small());
    assert_eq!(g.status, LockStatus::READ);
    assert_eq!(g.entries.len(), 3);
    assert_eq!(g.edges, [edge(1, 0), edge(2, 1)]);
}

#[test]
fn a_cap_drops_the_whole_layer() {
    let g = draft(4, vec![edge(1, 0)]).read_to_end(&small());
    assert_eq!(g.status.entries_reason(), Some(LockReason::EntryCap));
    assert_eq!(g.status.edges_reason(), Some(LockReason::EntryCap));
    assert!(g.entries.is_empty() && g.edges.is_empty());
    assert_eq!(g.dangling, 0);

    let g = draft(3, vec![edge(1, 0), edge(2, 0), edge(2, 1)]).read_to_end(&small());
    assert_eq!(g.status.entries_state(), LockState::Read);
    assert_eq!(g.status.edges_reason(), Some(LockReason::EdgeCap));
    assert_eq!(g.entries.len(), 3);
    assert!(g.edges.is_empty());
}

#[test]
fn a_long_format_version_is_unsupported_and_not_kept() {
    let mut g = draft(1, vec![]);
    g.format_version = Some("12345".to_string());
    let g = g.read_to_end(&small());
    assert_eq!(g.format_version, None);
    assert_eq!(
        g.status.entries_reason(),
        Some(LockReason::UnsupportedVersion)
    );
    assert!(g.entries.is_empty());
}

#[test]
fn what_the_status_says_is_not_read_is_not_kept() {
    let mut g = draft(2, vec![edge(1, 0)]);
    g.losses.lose_edges(LockReason::EdgesNotStated);
    let g = g.read_to_end(&small());
    assert_eq!(g.entries.len(), 2);
    assert!(g.edges.is_empty());

    let mut g = draft(2, vec![edge(1, 0)]);
    g.losses.lose_entries(LockReason::ParseError);
    let g = g.read_to_end(&small());
    assert!(g.entries.is_empty() && g.edges.is_empty());
}

#[test]
fn an_edge_to_or_from_an_entry_that_does_not_exist_is_dangling() {
    for bad in [edge(2, 0), edge(0, 2)] {
        let g = draft(2, vec![edge(1, 0), bad]).read_to_end(&small());
        assert_eq!(g.edges, [edge(1, 0)], "{bad:?}");
        assert_eq!(g.dangling, 1);
        assert_eq!(g.status.entries_state(), LockState::Read);
        assert_eq!(g.status.edges_reason(), Some(LockReason::Dangling));
    }
}

#[test]
fn the_caps_are_those_of_the_design() {
    assert_eq!(
        LockCaps::default(),
        LockCaps {
            entries: 100_000,
            edges: 500_000,
            snapshot_edges: 2_000_000,
            loose: 10_000,
            snapshot_loose: 50_000,
            format_version_bytes: 64,
            key_bytes: 4_096,
            version_bytes: 256,
            candidates: 64,
            walk_levels: 128,
            walk_lookups: 20_000_000,
            comparisons: 1_000_000,
        }
    );
}

/// Whether a type has a `Default`: the inherent constant exists only then,
/// and comes before the one of the trait.
struct Probe<T>(std::marker::PhantomData<T>);

trait HasNoDefault {
    const DEFAULT: bool = false;
}

impl<T> HasNoDefault for Probe<T> {}

impl<T: Default> Probe<T> {
    const DEFAULT: bool = true;
}

#[test]
fn nothing_is_read_by_default() {
    // The probe itself works.
    assert_eq!(
        [Probe::<LockCaps>::DEFAULT, Probe::<LockState>::DEFAULT],
        [true, false]
    );
    // `from_columns(..).unwrap_or_default()` must not compile.
    assert_eq!(
        [
            Probe::<LockStatus>::DEFAULT,
            Probe::<StartsState>::DEFAULT,
            Probe::<LockDraft>::DEFAULT,
            Probe::<LockGraph>::DEFAULT,
            Probe::<LockReading>::DEFAULT,
            Probe::<LockContent>::DEFAULT,
            Probe::<LockOccurrence>::DEFAULT,
        ],
        [false; 7]
    );
}

#[test]
fn a_reader_that_stops_leaves_nothing_whatever_reason_it_gives() {
    for why in LockReason::ALL {
        let g = draft(2, vec![edge(1, 0)]).stopped(why, &LockCaps::DEFAULT);
        assert_eq!(g.status().entries_state(), LockState::NotRead, "{why:?}");
        assert!(g.entries.is_empty() && g.edges.is_empty(), "{why:?}");
        let want = if why.state() == LockState::NotRead && !why.edges_only() {
            why
        } else {
            LockReason::ParseError
        };
        assert_eq!(g.status().entries_reason(), Some(want));
    }
}

#[test]
fn an_occurrence_without_content_is_not_read_whatever_reason_it_has() {
    for why in LockReason::ALL {
        let o = LockOccurrence::unread("Cargo.lock".into(), "b1".into(), LockFormat::Cargo, why);
        let mut dropped = occurrence(graph(2, vec![]));
        dropped.drop_content(why);
        for o in [o, dropped] {
            assert_eq!(o.content, LockContent::NotRead);
            assert_eq!(o.status.entries_state(), LockState::NotRead, "{why:?}");
            assert_eq!(o.status.edges_state(), LockState::NotRead, "{why:?}");
        }
    }
}

#[test]
fn a_yarn_graph_without_a_list_of_open_edges_is_not_judged() {
    let yarn = classic(vec![]).graph;
    let path = || "yarn.lock".to_string();
    let read = LockOccurrence::read(path(), "b1".into(), yarn.clone());
    let judged = LockOccurrence::judged(path(), "b1".into(), yarn.clone().into(), |_| true);
    for o in [read, judged] {
        assert_eq!(o.status.entries_reason(), Some(LockReason::Dangling));
        assert_eq!(o.status.edges_reason(), Some(LockReason::Dangling));
    }
    // Saying that there are none is another matter.
    let o = LockOccurrence::read(path(), "b1".into(), LockReading::new(yarn, vec![]));
    assert_eq!(o.status, LockStatus::READ);
    assert_eq!(occurrence(graph(2, vec![])).status, LockStatus::READ);
}

// ------------------------------------------------------------ repeats

fn uses(module: u32, state: StartsState, starts: &[u32]) -> LockModule {
    LockModule {
        module: ModuleIdx(module),
        state,
        starts: starts
            .iter()
            .map(|entry| LockStart {
                entry: *entry,
                kind: StartKind::Direct(EdgeKind::Normal),
            })
            .collect(),
    }
}

fn finished(locks: Vec<LockOccurrence>) -> Vec<LockOccurrence> {
    finish_occurrences(locks, &LockCaps::DEFAULT)
        .as_slice()
        .to_vec()
}

#[test]
fn loose_rows_of_a_snapshot_are_capped_in_path_order() {
    let at = |path: &str, rows: u32| {
        let mut o = occurrence(graph(3, vec![edge(1, 0)]));
        o.path = path.into();
        o.loose = (0..rows)
            .map(|entry| LockLoose { entry, group: 0 })
            .collect();
        o
    };
    let caps = LockCaps {
        loose: 3,
        snapshot_loose: 4,
        ..LockCaps::DEFAULT
    };
    let locks = finish_occurrences(vec![at("c", 2), at("b", 3), at("a", 2)], &caps);
    let got: Vec<_> = locks
        .as_slice()
        .iter()
        .map(|l| (l.path.as_str(), l.loose.len(), l.status.edges_reason()))
        .collect();
    assert_eq!(
        got,
        [
            ("a", 2, None),
            ("b", 0, Some(LockReason::LooseCap)),
            ("c", 2, None),
        ]
    );
    assert!(
        locks
            .as_slice()
            .iter()
            .all(|l| l.status.entries_state() == LockState::Read)
    );
}

/// Two aliases of one package lead to the same entry.
#[test]
fn a_start_that_repeats_is_one_start() {
    let mut o = occurrence(graph(3, vec![]));
    o.modules = vec![uses(0, StartsState::Read, &[2, 1, 2])];
    let locks = finished(vec![o]);
    assert_eq!(locks[0].modules, [uses(0, StartsState::Read, &[1, 2])]);
}

/// A package can be a normal and a development dependency at once.
#[test]
fn starts_of_different_kinds_at_one_entry_all_stay() {
    let start = |kind| LockStart { entry: 1, kind };
    let all = [
        start(StartKind::Own),
        start(StartKind::Direct(EdgeKind::Normal)),
        start(StartKind::Direct(EdgeKind::Dev)),
    ];
    let mut o = occurrence(graph(3, vec![]));
    o.modules = vec![LockModule {
        module: ModuleIdx(0),
        state: StartsState::Read,
        starts: all.to_vec(),
    }];
    assert_eq!(finished(vec![o])[0].modules[0].starts, all);
}

#[test]
fn a_path_that_repeats_keeps_the_loose_rows_of_both() {
    let row = |entry| LockLoose { entry, group: 0 };
    let with = |rows: &[u32]| {
        let mut o = occurrence(graph(3, vec![]));
        o.loose = rows.iter().map(|e| row(*e)).collect();
        o
    };
    let locks = finished(vec![with(&[2, 0]), with(&[1, 2])]);
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].loose, [row(0), row(1), row(2)]);
}

#[test]
fn a_module_that_repeats_in_one_lockfile_keeps_its_starts_and_its_doubts() {
    let mut o = occurrence(graph(3, vec![]));
    let stale = StartsState::Partial(StartsReason::StaleLockfile);
    o.modules = vec![
        uses(1, StartsState::Read, &[2]),
        uses(0, StartsState::Read, &[0]),
        uses(1, stale, &[1, 2]),
    ];
    let locks = finished(vec![o]);
    assert_eq!(
        locks[0].modules,
        [uses(0, StartsState::Read, &[0]), uses(1, stale, &[1, 2])]
    );
}

#[test]
fn a_module_whose_starts_are_not_read_has_none() {
    let mut o = occurrence(graph(3, vec![]));
    o.modules = vec![
        uses(0, StartsState::Read, &[1]),
        uses(0, StartsState::NoOwnEntry, &[]),
    ];
    let locks = finished(vec![o]);
    assert_eq!(locks[0].modules, [uses(0, StartsState::NoOwnEntry, &[])]);
}

#[test]
fn a_module_under_two_lockfiles_stays_under_one_and_is_not_read() {
    let at = |path: &str, modules| {
        let mut o = occurrence(graph(3, vec![]));
        o.path = path.into();
        o.modules = modules;
        o
    };
    let locks = finished(vec![
        at("b/yarn.lock", vec![uses(0, StartsState::Read, &[1])]),
        at(
            "a/package-lock.json",
            vec![
                uses(0, StartsState::Read, &[2]),
                uses(1, StartsState::Read, &[1]),
            ],
        ),
    ]);
    let doubt = StartsState::Partial(StartsReason::DeclarationNotCompared);
    assert_eq!(
        locks,
        [
            at(
                "a/package-lock.json",
                vec![uses(0, doubt, &[2]), uses(1, StartsState::Read, &[1])]
            ),
            at("b/yarn.lock", vec![]),
        ]
    );
}

#[test]
fn a_path_that_repeats_is_one_occurrence_and_the_worse_one() {
    let mut o = occurrence(graph(3, vec![]));
    o.modules = vec![uses(0, StartsState::Read, &[1])];
    assert_eq!(finished(vec![o.clone(), o.clone()]), [o.clone()]);

    let unread = LockOccurrence::unread(
        o.path.clone(),
        o.blob_oid.clone(),
        o.format,
        LockReason::ExcludedByConfig,
    );
    for pair in [[o.clone(), unread.clone()], [unread, o.clone()]] {
        let locks = finished(pair.to_vec());
        assert_eq!(locks.len(), 1);
        assert_eq!(locks[0].content, LockContent::NotRead);
        assert_eq!(
            locks[0].status.entries_reason(),
            Some(LockReason::ExcludedByConfig)
        );
        assert_eq!(
            locks[0].modules,
            [uses(0, StartsState::LockfileNotRead, &[])]
        );
    }

    // Two different contents: neither is trusted.
    let mut other = o.clone();
    other.content = LockContent::Graph(Box::new(graph(1, vec![])));
    let locks = finished(vec![o, other]);
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].content, LockContent::NotRead);
    assert_eq!(locks[0].status.entries_state(), LockState::NotRead);
}

/// The state of the lockfile that is dropped says nothing about the one that
/// is kept, whose own row would then be asked for a reason it does not have.
#[test]
fn a_module_under_two_lockfiles_does_not_take_over_the_state_of_the_other() {
    use StartsReason::{DeclarationNotCompared, ManifestNotRead, StaleLockfile};
    use StartsState::{LockfileNotRead, NoOwnEntry, Partial, Read};
    let doubt = Partial(DeclarationNotCompared);
    for (kept, dropped, want, starts) in [
        (Read, LockfileNotRead, doubt, 1),
        (Read, NoOwnEntry, doubt, 1),
        (
            Partial(StaleLockfile),
            LockfileNotRead,
            Partial(StaleLockfile),
            1,
        ),
        (LockfileNotRead, Read, LockfileNotRead, 0),
        (NoOwnEntry, Read, NoOwnEntry, 0),
        // The manifest is the same one for both.
        (Read, Partial(ManifestNotRead), Partial(ManifestNotRead), 1),
    ] {
        let mut a = occurrence(graph(3, vec![]));
        a.path = "a".into();
        a.modules = vec![uses(0, kept, &[1])];
        let mut b = a.clone();
        b.path = "b".into();
        b.modules = vec![uses(0, dropped, &[2])];
        let locks = finished(vec![a, b]);
        let m = &locks[0].modules[0];
        assert_eq!(
            (m.state, m.starts.len()),
            (want, starts),
            "{kept:?} {dropped:?}"
        );
        assert!(locks[1].modules.is_empty());
    }
}

/// What `finish_occurrences` returns fits the keys of the tables.
#[test]
fn finished_occurrences_can_all_be_inserted() {
    let mut a = occurrence(graph(3, vec![edge(1, 0), edge(1, 0)]));
    a.loose = vec![LockLoose { entry: 1, group: 0 }; 2];
    a.modules = vec![
        uses(0, StartsState::Read, &[1, 1]),
        uses(0, StartsState::Read, &[1]),
    ];
    let mut b = a.clone();
    b.path = "x/package-lock.json".into();
    let conn = Connection::open_in_memory().expect("db");
    conn.execute_batch(crate::facts::store::BF_SCHEMA)
        .expect("schema");
    let locks: FinishedLocks = finish_occurrences(vec![b, a.clone(), a], &LockCaps::DEFAULT);
    for (id, l) in locks.as_slice().iter().enumerate() {
        let id = id as i64;
        conn.execute(
            "INSERT INTO bf_lockfile(id, snapshot_id, path, format, blob_oid, entries_state,
               edges_state) VALUES (?1, 1, ?2, 'npm', 'b1', 'read', 'read')",
            rusqlite::params![id, l.path],
        )
        .expect("lockfile");
        for r in &l.loose {
            conn.execute(
                "INSERT INTO bf_lock_loose VALUES (?1, ?2, ?3)",
                [id, r.entry.into(), r.group.into()],
            )
            .expect("loose");
        }
        for m in &l.modules {
            conn.execute(
                "INSERT INTO bf_lock_module VALUES (?1, ?2, 'read', NULL)",
                [m.module.0.into(), id],
            )
            .expect("module");
            for s in &m.starts {
                conn.execute(
                    "INSERT INTO bf_lock_root VALUES (?1, ?2, ?3)",
                    [m.module.0.into(), s.entry.into(), s.kind.code()],
                )
                .expect("start");
            }
        }
    }
}

#[test]
fn loose_rows_past_the_cap_lose_the_edges_of_that_occurrence_only() {
    let row = |entry| LockLoose { entry, group: 0 };
    let mut o = occurrence(graph(3, vec![edge(1, 0)]));
    o.loose = vec![row(2), row(1), row(2)];
    o.finish(&small());
    assert_eq!(o.loose, [row(1), row(2)]);
    assert_eq!(o.status, LockStatus::READ);

    o.loose = vec![row(0), row(1), row(2)];
    o.finish(&small());
    assert!(o.loose.is_empty());
    assert_eq!(o.status.entries_state(), LockState::Read);
    assert_eq!(o.status.edges_reason(), Some(LockReason::LooseCap));
    let LockContent::Graph(g) = &o.content else {
        panic!("content is kept");
    };
    assert_eq!(g.status, LockStatus::READ);
}

#[test]
fn dropped_content_leaves_nothing_that_points_into_it() {
    let mut o = output("a", 3, &[0, 1, 2]).locks.remove(0);
    o.modules[1].state = StartsState::Partial(StartsReason::ManifestNotRead);
    o.modules[2].state = StartsState::NoOwnEntry;
    o.drop_content(LockReason::SnapshotBudget);
    assert_eq!(o.content, LockContent::NotRead);
    assert_eq!(o.status.entries_reason(), Some(LockReason::SnapshotBudget));
    assert_eq!(o.status.edges_state(), LockState::NotRead);
    assert!(o.loose.is_empty());
    assert!(o.modules.iter().all(|m| m.starts.is_empty()));
    let states: Vec<StartsState> = o.modules.iter().map(|m| m.state).collect();
    assert_eq!(
        states,
        [
            StartsState::LockfileNotRead,
            StartsState::Partial(StartsReason::ManifestNotRead),
            StartsState::LockfileNotRead,
        ]
    );
}

#[test]
fn a_digest_tells_graphs_apart() {
    let base = graph(2, vec![edge(1, 0)]);
    assert_eq!(base.digest(), base.clone().digest());
    let mut seen = vec![base.digest()];
    let mut differs = |change: &dyn Fn(&mut LockGraph)| {
        let mut g = base.clone();
        change(&mut g);
        assert_ne!(g, base);
        assert!(!seen.contains(&g.digest()), "{g:?}");
        seen.push(g.digest());
    };
    differs(&|g| g.format = LockFormat::Yarn);
    differs(&|g| g.format_version = None);
    differs(&|g| g.format_version = Some(String::new()));
    differs(&|g| g.status.lose_edges(LockReason::Dangling));
    differs(&|g| g.status.lose_entries(LockReason::Dangling));
    differs(&|g| g.skipped = 1);
    differs(&|g| g.dangling = 1);
    differs(&|g| g.entries[0].name = "p01".into());
    // The same letters, split differently between name and version.
    differs(&|g| {
        g.entries[0].name = "p".into();
        g.entries[0].version = "01.0.0".into();
    });
    differs(&|g| g.entries[0].source = EntrySource::Local);
    differs(&|g| g.entries[0].flags = Some(0));
    differs(&|g| g.entries[0].flags = Some(flag::DEV));
    differs(&|g| g.entries[0].line = Some(0));
    differs(&|g| g.edges[0].one_of = true);
    differs(&|g| g.edges[0] = edge(0, 1));
}

// ------------------------------------------------------------- schema

/// The two tables as graphs had them before the lock tables were filled.
const OLD_TABLES: &str = "
CREATE TABLE bf_lock_entry(
  blob_oid TEXT NOT NULL, ecosystem TEXT NOT NULL, name TEXT NOT NULL, version TEXT NOT NULL,
  scope TEXT, condition TEXT, line INTEGER,
  PRIMARY KEY(blob_oid, ecosystem, name, version, condition)
);
CREATE TABLE bf_lockfile(
  snapshot_id INTEGER NOT NULL, module_id INTEGER NOT NULL, path TEXT NOT NULL,
  blob_oid TEXT NOT NULL, kind TEXT NOT NULL, status TEXT NOT NULL,
  PRIMARY KEY(snapshot_id, path)
);";

fn columns(conn: &Connection, table: &str) -> Vec<String> {
    conn.prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
        .and_then(|mut s| s.query_map([table], |r| r.get(0))?.collect())
        .expect("columns")
}

fn empty_graph(path: &std::path::Path) {
    let mut corpus = crate::Corpus::default();
    let resolved = crate::resolve::resolve(&mut corpus);
    crate::store::write(path, &corpus, &resolved, &[]).expect("write");
}

/// Tests that run in one process do not share a folder, whatever they call it.
#[test]
fn every_test_folder_is_another_one() {
    let (a, b) = (TempDir::new("same"), TempDir::new("same"));
    assert_ne!(a.0, b.0);
    drop(a);
    assert!(b.0.is_dir());
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    /// Each call has a folder of its own: tests can share a process and a name.
    fn new(name: &str) -> Self {
        static MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = std::process::id();
        let p = std::env::temp_dir().join(format!("lf-locks-{name}-{id}-{n}"));
        std::fs::create_dir_all(&p).expect("create");
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_graph_has_the_lock_tables_and_they_are_empty() {
    let dir = TempDir::new("schema");
    let db = dir.0.join("g.db");
    empty_graph(&db);
    let conn = crate::store::open_read_only(&db).expect("open");
    for (table, want) in [
        (
            "bf_lock",
            "id blob_oid format format_version entries_state edges_state entries_reason \
             edges_reason skipped dangling",
        ),
        ("bf_lock_entry", "lock_id n name version src flags line"),
        ("bf_lock_edge", "lock_id child parent kind"),
        (
            "bf_lockfile",
            "id snapshot_id path format blob_oid lock_id entries_state edges_state \
             entries_reason edges_reason",
        ),
        ("bf_lock_module", "module_id lockfile_id roots_state reason"),
        ("bf_lock_root", "module_id entry kind"),
        ("bf_lock_loose", "lockfile_id entry grp"),
    ] {
        assert_eq!(columns(&conn, table).join(" "), want, "{table}");
        let n: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .expect("count");
        assert_eq!(n, 0, "{table}");
    }
    // Empty because the corpus is: a build that fills them says so.
    assert!(crate::facts::store::has_lock_facts(&conn));
}

/// A lookup by name alone would do work in proportion to lockfiles the
/// caller cannot see, so no index may offer one.
#[test]
fn every_index_on_shared_rows_starts_with_the_lockfile() {
    let conn = Connection::open_in_memory().expect("db");
    conn.execute_batch(crate::facts::store::BF_SCHEMA)
        .expect("schema");
    let first: Vec<(String, String)> = conn
        .prepare(
            "SELECT t.name, c.name FROM sqlite_master t, pragma_index_list(t.name) i,
                    pragma_index_info(i.name) c
              WHERE t.type = 'table'
                AND t.name IN ('bf_lock_entry', 'bf_lock_edge')
                AND c.seqno = 0 ORDER BY 1, 2",
        )
        .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
        .expect("indexes");
    let want: Vec<(String, String)> = ["bf_lock_edge", "bf_lock_entry", "bf_lock_entry"]
        .iter()
        .map(|t| (t.to_string(), "lock_id".to_string()))
        .collect();
    assert_eq!(first, want);
}

/// Both ways through the loose groups have an index: from an entry to its
/// group, and from a group to its entries.
#[test]
fn loose_groups_are_found_from_both_sides() {
    let conn = Connection::open_in_memory().expect("db");
    conn.execute_batch(crate::facts::store::BF_SCHEMA)
        .expect("schema");
    for by in ["entry", "grp"] {
        let plan: String = conn
            .query_row(
                &format!(
                    "EXPLAIN QUERY PLAN SELECT * FROM bf_lock_loose
                      WHERE lockfile_id = 1 AND {by} = 1"
                ),
                [],
                |r| r.get(3),
            )
            .expect("plan");
        assert!(
            plan.contains(&format!("(lockfile_id=? AND {by}=?)")),
            "{plan}"
        );
    }
}

#[test]
fn the_schema_refuses_a_second_row_for_the_same_thing() {
    let conn = Connection::open_in_memory().expect("db");
    conn.execute_batch(crate::facts::store::BF_SCHEMA)
        .expect("schema");
    for insert in [
        "INSERT INTO bf_lock(blob_oid, format, entries_state, edges_state, skipped, dangling)
         VALUES ('b1', 'npm', 'read', 'read', 0, 0)",
        "INSERT INTO bf_lock_entry(lock_id, n, name, version) VALUES (1, 0, 'a', '1')",
        "INSERT INTO bf_lock_edge(lock_id, child, parent, kind) VALUES (1, 0, 0, 0)",
        "INSERT INTO bf_lockfile(snapshot_id, path, format, blob_oid, entries_state, edges_state)
         VALUES (1, 'package-lock.json', 'npm', 'b1', 'not_read', 'not_read')",
        "INSERT INTO bf_lock_module(module_id, lockfile_id, roots_state) VALUES (1, 1, 'read')",
        "INSERT INTO bf_lock_root(module_id, entry, kind) VALUES (1, 0, 5)",
        "INSERT INTO bf_lock_loose(lockfile_id, entry, grp) VALUES (1, 0, 0)",
    ] {
        conn.execute(insert, []).expect(insert);
        assert!(
            conn.execute(insert, []).is_err(),
            "accepted twice: {insert}"
        );
    }
    // The same bytes under another file name are another content.
    conn.execute(
        "INSERT INTO bf_lock(blob_oid, format, entries_state, edges_state, skipped, dangling)
         VALUES ('b1', 'yarn', 'read', 'read', 0, 0)",
        [],
    )
    .expect("another format");
}

#[test]
fn an_older_graph_is_refused_and_a_build_replaces_it() {
    let dir = TempDir::new("older");
    let db = dir.0.join("g.db");
    {
        let conn = Connection::open(&db).expect("create");
        conn.execute_batch(&format!(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta VALUES ('schema_version', '4'), ('bf_resolver_version', '5');
             {OLD_TABLES}"
        ))
        .expect("old graph");
    }
    {
        let why = crate::store::open_read_only(&db).expect_err("refused");
        assert!(why.to_string().contains("build the graph again"), "{why}");
        // Nor would it be read as one with these facts.
        let conn = Connection::open(&db).expect("open");
        assert!(!crate::facts::store::has_build_facts(&conn));
        assert!(!crate::facts::store::has_lock_facts(&conn));
        assert!(columns(&conn, "bf_lock").is_empty());
    }
    empty_graph(&db);
    let conn = crate::store::open_read_only(&db).expect("open");
    assert!(!columns(&conn, "bf_lock").is_empty());
    assert_eq!(columns(&conn, "bf_lock_entry")[0], "lock_id");
}

/// The number says which columns a graph has. With new tables under an old one
/// a reader of that version would open the graph and fail in the middle.
#[test]
fn a_graph_says_which_schema_it_has() {
    let dir = TempDir::new("schema");
    let db = dir.0.join("g.db");
    empty_graph(&db);
    let set = |v: &str| {
        let conn = Connection::open(&db).expect("open");
        let old: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .expect("version");
        conn.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
            [v],
        )
        .expect("set");
        old
    };
    assert!(crate::store::open_read_only(&db).is_ok());
    // An older one does not say what is not certain, and a newer one can say
    // what is not read here.
    let mut before = "9".to_string();
    for v in ["2", "3", "4", "5", "6", "7", "8", "10"] {
        assert_eq!(set(v), before);
        let why = crate::store::open_read_only(&db).expect_err(v).to_string();
        let want = format!("graph schema {v} is not one of [\"9\"]: build the graph again");
        assert_eq!(why, want);
        before = v.to_string();
    }
    set("9");
    assert!(crate::store::open_read_only(&db).is_ok());
}

#[test]
fn only_the_value_this_version_writes_means_lock_facts() {
    let conn = Connection::open_in_memory().expect("db");
    assert!(!crate::facts::store::has_lock_facts(&conn));
    conn.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .expect("meta");
    assert!(!crate::facts::store::has_lock_facts(&conn));
    for (value, want) in [
        ("0", false),
        ("1", false),
        ("3", false),
        ("4", false),
        ("5", false),
        ("6", false),
        ("7", false),
        ("8", false),
        ("9", false),
        ("10", false),
        ("11", false),
        ("12", false),
        ("", false),
        (LOCK_VERSION, true),
    ] {
        conn.execute(
            "INSERT OR REPLACE INTO meta VALUES ('bf_lock_version', ?1)",
            [value],
        )
        .expect("set");
        assert_eq!(
            crate::facts::store::has_lock_facts(&conn),
            want,
            "{value:?}"
        );
    }
}

// --------------------------------------------------------- diagnostic

#[test]
fn an_excluded_file_has_a_diagnostic_code_of_its_own() {
    assert_eq!(
        crate::store::kebab(&DiagCode::ExcludedByConfig),
        "excluded-by-config"
    );
}

// ----------------------------------------------- helpers for the readers

/// `name@version:line`, which tells two instances of one version apart.
pub(super) fn entry_lines(g: &LockGraph) -> Vec<String> {
    g.entries
        .iter()
        .map(|e| format!("{}@{}:{}", e.name, e.version, e.line.unwrap_or(0)))
        .collect()
}

/// `parent > child kind`, in the order of the parents.
pub(super) fn edge_lines(g: &LockGraph) -> Vec<String> {
    let names = entry_lines(g);
    let mut edges = g.edges.clone();
    edges.sort_by_key(|e| (e.parent, e.child, e.kind));
    edges
        .iter()
        .map(|e| {
            format!(
                "{} > {} {:?}",
                names[e.parent as usize], names[e.child as usize], e.kind
            )
        })
        .collect()
}

/// The reasons for entries and for edges.
pub(super) fn reasons(g: &LockGraph) -> (Option<LockReason>, Option<LockReason>) {
    (g.status().entries_reason(), g.status().edges_reason())
}

/// What `facts::indirect` says of a snapshot with these files, after a
/// warning that `excluded` was not indexed.
fn unread_with(files: &[(&str, &str)], excluded: Option<&str>) -> crate::facts::indirect::Unread {
    let id = crate::SnapshotId {
        repo_id: "acme/app".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c1".into(),
    };
    let mut snapshot = crate::snapshot_from_files(&id, files);
    if let Some(path) = excluded {
        snapshot.output.diagnostics.push(crate::Diagnostic {
            provenance: Provenance {
                path: path.into(),
                line: None,
                blob_oid: "b1".into(),
            },
            severity: crate::model::Severity::Warn,
            code: DiagCode::ExcludedByConfig,
            message: "content not indexed".into(),
        });
    }
    let mut corpus = crate::Corpus::default();
    corpus.repos.push(crate::RepoMeta {
        repo_id: id.repo_id.clone(),
        clone_url: "https://example.test/app.git".into(),
        ref_commits: vec![id.commit.clone()],
        ref_names: vec![id.ref_name.clone()],
        default_branch: id.ref_name.clone(),
        history: Default::default(),
    });
    corpus.snapshots.push(snapshot);
    let resolved = crate::resolve::resolve(&mut corpus);
    let mut conn = Connection::open_in_memory().expect("db");
    crate::store::write_conn(&mut conn, &corpus, &resolved, &[]).expect("write");
    crate::facts::indirect::unread(
        &conn,
        &crate::facts::indirect::Query::default(),
        &crate::query::Visible::All,
    )
    .expect("unread")
}

#[test]
fn a_module_whose_lockfile_is_excluded_has_a_lockfile_that_is_not_read() {
    let npm = r#"{"name": "app", "dependencies": {"left-pad": "^1.0.0"}}"#;
    let cargo = "[package]\nname = \"app\"\nversion = \"1.0.0\"\n[dependencies]\nserde = \"1\"\n";
    for (manifest, text, lock) in [
        ("package.json", npm, "package-lock.json"),
        ("web/package.json", npm, "web/yarn.lock"),
        ("Cargo.toml", cargo, "Cargo.lock"),
    ] {
        let none = unread_with(&[(manifest, text)], None);
        assert_eq!((none.modules, none.locked), (1, 0), "{lock}");
        let got = unread_with(&[(manifest, text)], Some(lock));
        assert_eq!((got.modules, got.locked), (1, 1), "{lock}");
    }
}

#[test]
fn an_excluded_lockfile_that_no_module_has_is_not_passed_over() {
    assert_eq!(unread_with(&[], None).modules, 0);
    let got = unread_with(&[], Some("package-lock.json"));
    assert_eq!((got.modules, got.unclaimed), (1, 1));
}

// -------------------------------------------------- helpers for the joins

/// The lockfiles of a snapshot with these files, as the parsers fill them.
pub(super) struct Joined(pub(super) crate::ParseOutput);

pub(super) fn join(files: &[(&str, &str)]) -> Joined {
    let id = crate::SnapshotId {
        repo_id: "acme/app".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c1".into(),
    };
    Joined(crate::snapshot_from_files(&id, files).output)
}

impl Joined {
    /// The lockfile in force for the module with this manifest, and what is
    /// known of its starts there.
    fn module(&self, manifest: &str) -> Option<(&LockOccurrence, &LockModule)> {
        let i = self
            .0
            .modules
            .iter()
            .position(|m| m.manifest_path == manifest);
        let i = ModuleIdx(i.expect("a module") as u32);
        let mut all = self.0.locks.iter().flat_map(|l| {
            l.modules
                .iter()
                .filter(move |m| m.module == i)
                .map(move |m| (l, m))
        });
        let found = all.next();
        assert!(all.next().is_none(), "{manifest} is under two lockfiles");
        found
    }

    pub(super) fn lockfile(&self, manifest: &str) -> &str {
        self.module(manifest).map_or("none", |(l, _)| &l.path)
    }

    /// Whether an entry of the lockfile needs one that is not there.
    fn lacks(&self, manifest: &str) -> bool {
        matches!(self.module(manifest), Some((l, _)) if matches!(
            &l.content,
            LockContent::Graph(g) if g.dangling > 0
        ))
    }

    /// `state`, or `state reason`.
    pub(super) fn state(&self, manifest: &str) -> String {
        let Some((_, m)) = self.module(manifest) else {
            return "none".into();
        };
        match m.state.reason() {
            None => m.state.state().as_str().into(),
            Some(r) => format!("{} {}", m.state.state().as_str(), r.as_str()),
        }
    }

    /// `name@version kind` of each start.
    pub(super) fn starts(&self, manifest: &str) -> Vec<String> {
        let Some((l, m)) = self.module(manifest) else {
            return Vec::new();
        };
        let LockContent::Graph(g) = &l.content else {
            return Vec::new();
        };
        let mut out: Vec<String> = m
            .starts
            .iter()
            .map(|s| {
                let e = &g.entries[s.entry as usize];
                format!("{}@{} {:?}", e.name, e.version, s.kind)
            })
            .collect();
        out.sort();
        out
    }
}

#[test]
fn a_manifest_with_too_many_facts_is_not_read_in_full() {
    use crate::parser::{EcosystemParser, FileKind, Limits, ParseInput, SourceFile};
    let npm = [
        (
            "package.json",
            r#"{"name":"x","dependencies":{"a":"1","b":"1"}}"#,
        ),
        (
            "package-lock.json",
            r#"{"lockfileVersion":1,"requires":true,"dependencies":{"a":{"version":"1.0.0"},"b":{"version":"1.0.0"}}}"#,
        ),
    ];
    let index = "registry+https://github.com/rust-lang/crates.io-index";
    let cargo_lock = format!(
        "version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"{index}\"\n\
         [[package]]\nname = \"x\"\nversion = \"0.1.0\"\ndependencies = [\"a\"]\n"
    );
    let cargo = [
        (
            "Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\n[dependencies]\na = \"1\"\n\
             [dev-dependencies]\na = \"1\"\n",
        ),
        ("Cargo.lock", &cargo_lock),
    ];
    let state = |parser: &dyn EcosystemParser, files: &[(&str, &str)], cap| {
        let files: Vec<SourceFile> = files
            .iter()
            .map(|(path, text)| SourceFile {
                path: (*path).into(),
                blob_oid: format!("b-{path}"),
                kind: if path.contains("lock") {
                    FileKind::Lockfile
                } else {
                    FileKind::Manifest
                },
                bytes: text.as_bytes().to_vec(),
            })
            .collect();
        let snapshot = crate::SnapshotId {
            repo_id: "acme/app".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c1".into(),
        };
        let out = parser.parse(&ParseInput {
            snapshot: &snapshot,
            files: &files,
            unread: &[],
            gitlinks: &[],
            symlinks: &[],
            superproject_url: "https://example.test/x.git",
            limits: &Limits {
                max_facts_per_file: cap,
                ..Limits::DEFAULT
            },
        });
        out.locks[0].modules[0].state
    };
    let cut = StartsState::Partial(StartsReason::ManifestNotRead);
    let agrees = StartsState::Partial(StartsReason::FeaturesNotRecorded);
    let npm_agrees = StartsState::Partial(StartsReason::PeersNotRecorded);
    for (parser, files, whole) in [
        (
            &crate::js::JsParser as &dyn EcosystemParser,
            &npm,
            npm_agrees,
        ),
        (&crate::gomod_cargo::GoCargoParser, &cargo, agrees),
    ] {
        assert_eq!(state(parser, files, 100), whole);
        assert_eq!(state(parser, files, 2), cut);
    }
}

/// Layouts of packages that were generated, locked by the tool itself and
/// then changed (`changed`), a small part of thousands. `moved` are the
/// manifests whose set of packages is another one once the tool has brought
/// the lockfile up to date (Cargo 1.100, npm 10.9). None of them may be read,
/// and those that were read when this was written (`read`) stay so, but for
/// what a `Cargo.lock` never says and what npm left out: the
/// needs of a folder outside the project, and a bundle that was empty.
///
/// In `npm-bundles.json` packages bring others along. npm wrote these
/// lockfiles, and those with `nothing` changed too: it adds packages to some of
/// them the next time.
///
/// In `npm-overrides.json` the first layouts are written by hand: an override
/// was added, removed or changed, beside a wider one or a bundle, or a copy of a
/// package from an address is gone. npm 10.9 and 11.21 locked them and brought
/// them up to date. The rest was generated. If neither changes the lockfile
/// (`kept`), it is not out of date. Some take packages from addresses outside
/// the registry, so each has a `.npmrc` that lets npm 12 do that.
#[test]
fn generated_layouts_are_read_only_if_the_tool_agrees() {
    #[derive(serde::Deserialize)]
    struct Layout {
        shape: String,
        changed: String,
        moved: Vec<String>,
        read: Vec<String>,
        #[serde(default)]
        kept: bool,
        files: std::collections::BTreeMap<String, String>,
    }
    for (text, count) in [
        (include_str!("fixtures/cargo-layouts.json"), 36),
        (include_str!("fixtures/npm-layouts.json"), 36),
        (include_str!("fixtures/npm-bundles.json"), 16),
        (include_str!("fixtures/npm-overrides.json"), 46),
    ] {
        let layouts: Vec<Layout> = serde_json::from_str(text).unwrap();
        assert_eq!(layouts.len(), count);
        for (i, l) in layouts.iter().enumerate() {
            let files = l.files.iter().map(|(p, t)| (&p[..], &t[..]));
            let settings = (".npmrc", "allow-git=all\nallow-remote=all\n");
            let files: Vec<(&str, &str)> = files.chain([settings]).collect();
            let got = join(&files);
            let name = format!("{i}: {} {}", l.shape, l.changed);
            for manifest in &l.moved {
                assert_ne!(got.state(manifest), "read", "{name}, {manifest}");
            }
            let manifests = l.files.keys().filter(|p| p.ends_with("package.json"));
            for manifest in manifests.filter(|_| l.kept) {
                let state = got.state(manifest);
                assert!(!state.contains("stale"), "{name}, {manifest}: {state}");
            }
            for manifest in &l.read {
                let state = got.state(manifest);
                // The tool left something out, and its own lockfile shows it.
                let is_short = state == "partial package_missing" && got.lacks(manifest);
                let agrees = matches!(&state[..], "read" | "partial features_not_recorded");
                assert!(agrees || is_short, "{name}, {manifest}: {state}");
            }
        }
    }
}

/// Of two states the one that comes first here is kept, whichever way round
/// they are met.
#[test]
fn the_reasons_have_an_order() {
    let reason = StartsState::Partial;
    let order = [
        reason(StartsReason::ManifestNotRead),
        StartsState::LockfileNotRead,
        StartsState::NoOwnEntry,
        reason(StartsReason::StaleLockfile),
        reason(StartsReason::DeclarationNotCompared),
        reason(StartsReason::PackageMissing),
        reason(StartsReason::VersionNotConfirmed),
        reason(StartsReason::PeerNotInstalled),
        reason(StartsReason::PackageNotReached),
        reason(StartsReason::OptionalNotRecorded),
        reason(StartsReason::DependsOnNpmVersion),
        reason(StartsReason::OmittedBySettings),
        reason(StartsReason::PeersNotRecorded),
        reason(StartsReason::FeaturesNotRecorded),
        StartsState::Read,
    ];
    assert_eq!(order.len(), StartsReason::ALL.len() + 3);
    for (i, a) in order.iter().enumerate() {
        for b in &order[i..] {
            assert_eq!(a.first(*b), *a, "{a:?} and {b:?}");
            assert_eq!(b.first(*a), *a, "{b:?} and {a:?}");
        }
    }
}

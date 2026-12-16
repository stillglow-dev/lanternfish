//! Serving generations while the index is updated underneath (design
//! `serving-incremental.md` §2.5, §5.2, §5.3), in process with a manual
//! clock:
//!
//! - a [`CurrentSource`] follows real `update`s and a `compaction`; a D20
//!   snapshot token keeps answering from its generation, including content
//!   the updates removed and without content they added, across two
//!   updates and a compaction;
//! - once the lease expires and is swept, its generation's segments are
//!   unpinned and the next writer collects them;
//! - a failed refresh (a corrupt overlay, a corrupt manifest copy) keeps
//!   the old generation and is reported, and the next good refresh clears
//!   it;
//! - a provenance change drops every lease.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use lanternfish_core::{Engine, Manifest, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{CurrentSource, Refresh};
use lanternfish_server::tools;
use lanternfish_server::visibility::AllVisible;
use serde_json::{Value, json};

/// The fixture manifest with alpha's `main` moved to `from`'s commit.
fn main_at(m: &Manifest, from: &str) -> Manifest {
    let mut m = m.clone();
    let alpha = m
        .repos
        .iter_mut()
        .find(|r| r.repo_id == "fixtures/alpha")
        .unwrap();
    let src = alpha.refs.iter().find(|r| r.name == from).unwrap().clone();
    let main = alpha
        .refs
        .iter_mut()
        .find(|r| r.name == "refs/heads/main")
        .unwrap();
    main.commit = src.commit;
    main.root_tree = src.root_tree;
    m
}

struct Fx {
    _tmp: tempfile::TempDir,
    /// main at C1 (no healthHandler; version "0.9").
    m1: Manifest,
    /// main at C2 (healthHandler).
    m2: Manifest,
    /// main at release-1.0 (version "1.0"; no healthHandler).
    m3: Manifest,
    dir: std::path::PathBuf,
}

fn fixture() -> Fx {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = fixtures::build(&tmp.path().join("fixtures")).unwrap();
    let m1 = main_at(&m, "refs/tags/v0.9");
    let m2 = m.clone();
    let m3 = main_at(&m, "refs/heads/release-1.0");
    let dir = tmp.path().join("idx");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&m1, &dir).unwrap();
    Fx {
        _tmp: tmp,
        m1,
        m2,
        m3,
        dir,
    }
}

fn core(src: Arc<CurrentSource>, clock: Arc<ManualClock>) -> Core {
    Core::with_config(
        src,
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig::default(),
    )
}

fn call(core: &Core, tool: &str, args: &Value) -> Value {
    match tools::call(core, &Principal::user("u"), tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured}),
        Err(e) => json!({"err": e.to_json()}),
    }
}

/// `(ref, path)` rows of an exhaustive search on alpha's `main`, and the
/// snapshot token.
fn on_main(core: &Core, query: &str, tok: Option<&str>) -> (Vec<String>, String) {
    let mut a = json!({"query": query, "scope": {"repos": ["fixtures/alpha"]},
                       "refs": ["refs/heads/main"], "k": null});
    if let Some(t) = tok {
        a["snapshot"] = json!(t);
    }
    let v = call(core, "search_code", &a);
    let ok = v.get("ok").unwrap_or_else(|| panic!("{query}: {v}"));
    assert_eq!(ok["complete"], true, "{query}: {v}");
    let rows = ok["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            format!(
                "{}:{}",
                r["ref"].as_str().unwrap(),
                r["path"].as_str().unwrap()
            )
        })
        .collect();
    (rows, ok["snapshot"].as_str().unwrap().to_string())
}

fn expired(core: &Core, tok: &str) -> bool {
    let v = call(
        core,
        "search_code",
        &json!({"query": "x", "snapshot": tok, "k": 1}),
    );
    v["err"]["error"]["code"] == "snapshot_expired"
}

const MAIN_GO: &str = "refs/heads/main:src/main.go";
const APP_YAML: &str = "refs/heads/main:config/app.yaml";
const V09: &str = "version: \"0.9\"";
const V10: &str = "version: \"1.0\"";

fn refresh(core: &Core, src: &CurrentSource) -> Refresh {
    core.refresh(src).unwrap()
}

#[test]
fn tokens_keep_their_generation_across_updates_and_a_compaction_until_swept() {
    let fx = fixture();
    let dir = &fx.dir;
    let clock = Arc::new(ManualClock::fixed());
    let src = Arc::new(CurrentSource::open(dir, None).unwrap());
    let core = core(src.clone(), clock.clone());
    assert_eq!(refresh(&core, &src), Refresh::Unchanged);

    let (rows, t0) = on_main(&core, "healthHandler", None);
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(on_main(&core, V09, None).0, vec![APP_YAML]);

    // Update 1 (main gains healthHandler): published while serving.
    let mut e = SpikeEngine::legacy_d2();
    e.update(&fx.m2, dir).unwrap();
    let r = refresh(&core, &src);
    assert!(
        matches!(
            r,
            Refresh::Published {
                provenance_changed: false,
                ..
            }
        ),
        "{r:?}"
    );
    let (rows, t1) = on_main(&core, "healthHandler", None);
    assert_eq!(rows, vec![MAIN_GO]);
    assert_ne!(t1, t0, "a visible change mints a new token");
    // The old token still answers from generation 0.
    assert!(on_main(&core, "healthHandler", Some(&t0)).0.is_empty());

    // Update 2 (main moves to release-1.0: healthHandler and 0.9 removed).
    e.update(&fx.m3, dir).unwrap();
    assert!(matches!(refresh(&core, &src), Refresh::Published { .. }));
    assert!(on_main(&core, "healthHandler", None).0.is_empty());
    assert!(on_main(&core, V09, None).0.is_empty());
    assert_eq!(on_main(&core, V10, None).0, vec![APP_YAML]);

    // A compaction (generation 3, a new base); the old in-place base is
    // garbage but pinned by the leases.
    let s = e.compact(&fx.m3, dir).unwrap();
    assert!(s.extra["segments_pinned"].as_u64().unwrap() >= 1, "{s:?}");
    assert!(matches!(refresh(&core, &src), Refresh::Published { .. }));
    assert!(dir.join("lanternfish.idx").exists(), "pinned base removed");

    // Both old tokens keep their generations, removed content included.
    for _ in 0..2 {
        assert!(on_main(&core, "healthHandler", Some(&t0)).0.is_empty());
        assert_eq!(on_main(&core, V09, Some(&t0)).0, vec![APP_YAML]);
        assert!(on_main(&core, V10, Some(&t0)).0.is_empty());
        assert_eq!(on_main(&core, "healthHandler", Some(&t1)).0, vec![MAIN_GO]);
        assert_eq!(on_main(&core, V09, Some(&t1)).0, vec![APP_YAML]);
        let (now, t3) = on_main(&core, V10, None);
        assert_eq!(now, vec![APP_YAML]);
        assert!(t3 != t0 && t3 != t1);
    }

    // Past the TTL with no use, a sweep drops the leases (nothing touched
    // the table), releasing the pins: the next writer collects the old
    // base and overlays.
    clock.advance(Duration::from_secs(31 * 60));
    assert!(core.sweep_leases() >= 2);
    assert_eq!(core.open_leases(), 0);
    let s = e.compact(&fx.m3, dir).unwrap();
    assert_eq!(s.extra["segments_pinned"], 1, "the served base only: {s:?}");
    assert!(
        !dir.join("lanternfish.idx").exists(),
        "old base not collected"
    );
    assert!(matches!(refresh(&core, &src), Refresh::Published { .. }));
    // The source's previous base is collected by the writer after it.
    e.update(&fx.m1, dir).unwrap();
    let s = e.compact(&fx.m1, dir).unwrap();
    assert_eq!(s.extra["segments_pinned"], 1, "{s:?}");
    assert!(expired(&core, &t0) && expired(&core, &t1));
    // The source still serves the generation it last published.
    assert_eq!(on_main(&core, V10, None).0, vec![APP_YAML]);
    assert!(matches!(refresh(&core, &src), Refresh::Published { .. }));
    assert_eq!(on_main(&core, V09, None).0, vec![APP_YAML]);
}

fn flip_byte(p: &Path) -> Vec<u8> {
    let good = std::fs::read(p).unwrap();
    let mut bad = good.clone();
    let i = bad.len() / 2;
    bad[i] ^= 0x20;
    std::fs::write(p, &bad).unwrap();
    good
}

#[test]
fn a_failed_refresh_keeps_the_old_generation() {
    let fx = fixture();
    let dir = &fx.dir;
    let clock = Arc::new(ManualClock::fixed());
    let src = Arc::new(CurrentSource::open(dir, None).unwrap());
    let core = core(src.clone(), clock.clone());
    let mut e = SpikeEngine::legacy_d2();
    for corrupt_overlay in [true, false] {
        let before = src.generation();
        e.update(&fx.m2, dir).unwrap();
        let rec = lanternfish_index::snapshot::read_record(dir)
            .unwrap()
            .unwrap();
        let bad = if corrupt_overlay {
            dir.join(&rec.overlay.as_ref().unwrap().dir)
                .join("overlay.json")
        } else {
            dir.join(&rec.manifest.as_ref().unwrap().path)
        };
        let good = flip_byte(&bad);
        let err = core.refresh(src.as_ref()).unwrap_err();
        assert!(format!("{err:#}").contains("BLAKE3"), "{err:#}");
        assert!(core.refresh_failing_since().is_some());
        assert_eq!(src.generation(), before, "still serving the old generation");
        assert!(on_main(&core, "healthHandler", None).0.is_empty());
        assert_eq!(on_main(&core, V09, None).0, vec![APP_YAML]);
        // Still failing on the next try: never a partial generation.
        assert!(core.refresh(src.as_ref()).is_err());
        std::fs::write(&bad, good).unwrap();
        assert_eq!(
            refresh(&core, &src),
            Refresh::Published {
                generation: rec.generation,
                provenance_changed: false
            }
        );
        assert!(core.refresh_failing_since().is_none());
        assert_eq!(on_main(&core, "healthHandler", None).0, vec![MAIN_GO]);
        // Back to the base's manifest for the next round.
        e.update(&fx.m1, dir).unwrap();
        assert!(matches!(refresh(&core, &src), Refresh::Published { .. }));
        assert!(on_main(&core, "healthHandler", None).0.is_empty());
    }
}

#[test]
fn a_provenance_change_drops_every_lease() {
    let fx = fixture();
    let dir = &fx.dir;
    let clock = Arc::new(ManualClock::fixed());
    let src = Arc::new(CurrentSource::open(dir, None).unwrap());
    let core = core(src.clone(), clock);
    let (_, t0) = on_main(&core, V09, None);
    // Same content, another tier: the provenance differs.
    let mut other = fx.m1.clone();
    other.tier = "fixtures-retiered".into();
    SpikeEngine::legacy_d2().update(&other, dir).unwrap();
    assert_eq!(
        refresh(&core, &src),
        Refresh::Published {
            generation: 1,
            provenance_changed: true
        }
    );
    assert!(expired(&core, &t0));
    let (rows, t1) = on_main(&core, V09, None);
    assert_eq!(rows, vec![APP_YAML]);
    assert_ne!(t1, t0, "never forwarded across provenance");
    // Same provenance again: leases survive the next publish.
    SpikeEngine::legacy_d2().update(&fx.m2, dir).unwrap();
    let r = refresh(&core, &src);
    assert!(
        matches!(
            r,
            Refresh::Published {
                provenance_changed: true,
                ..
            }
        ),
        "the tier changes back: {r:?}"
    );
    let (_, t2) = on_main(&core, V09, None);
    let mut third = fx.m3.clone();
    third.tier = fx.m2.tier.clone();
    SpikeEngine::legacy_d2().update(&third, dir).unwrap();
    assert!(matches!(
        refresh(&core, &src),
        Refresh::Published {
            provenance_changed: false,
            ..
        }
    ));
    assert!(!expired(&core, &t2));
}

/// An `index` interrupted after it removed `CURRENT`, then rerun, must not
/// publish a generation number the server already serves (or one a pinned
/// old segment carries): the refresh would read it as unchanged and keep
/// answering from the old generation with no sign of it.
#[test]
fn an_interrupted_rebuild_never_reuses_a_generation_number() {
    let fx = fixture();
    let dir = &fx.dir;
    let clock = Arc::new(ManualClock::fixed());
    let src = Arc::new(CurrentSource::open(dir, None).unwrap());
    let core = core(src.clone(), clock);
    let mut e = SpikeEngine::legacy_d2();
    e.update(&fx.m2, dir).unwrap();
    e.compact(&fx.m2, dir).unwrap();
    assert_eq!(
        refresh(&core, &src),
        Refresh::Published {
            generation: 2,
            provenance_changed: false
        }
    );
    // The rebuild is interrupted after it dropped CURRENT: refreshes fail
    // and the server keeps generation 2.
    std::fs::remove_file(dir.join(lanternfish_index::snapshot::CURRENT_FILE)).unwrap();
    assert!(core.refresh(src.as_ref()).is_err());
    assert_eq!(src.generation(), 2);
    // The rerun numbers past everything on disk.
    SpikeEngine::legacy_d2().index(&fx.m3, dir).unwrap();
    let rec = lanternfish_index::snapshot::read_record(dir)
        .unwrap()
        .unwrap();
    assert!(rec.generation > 2, "reused {}", rec.generation);
    let r = refresh(&core, &src);
    assert!(
        matches!(r, Refresh::Published { generation, .. } if generation == rec.generation),
        "{r:?}"
    );
    let (rows, _) = on_main(&core, V10, None);
    assert_eq!(rows, vec![APP_YAML]);
}

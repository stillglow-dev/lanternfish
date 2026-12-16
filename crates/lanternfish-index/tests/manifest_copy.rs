//! A generation carries its manifest (design `serving-incremental.md` §4):
//! every writer (`index`, `update`, `compact`) records a copy in
//! `manifests/m-<gen>.json`, `CURRENT` names it with its length and
//! BLAKE3, a pinned reader loads it under the publish lock, unnamed copies
//! are collected, and a corrupt or mismatched copy refuses the generation.

mod common;

use std::path::Path;

use common::{ref_at, repo_entry, synth_repo};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::generation::{Generation, SegmentCache};
use lanternfish_index::locks::resolve_current;
use lanternfish_index::snapshot::{CURRENT_FILE, MANIFESTS_DIR, SnapshotRecord, read_record};
use lanternfish_index::{SpikeEngine, manifest_fingerprint};

struct Fx {
    _tmp: tempfile::TempDir,
    a: Manifest,
    b: Manifest,
    dir: std::path::PathBuf,
}

fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let synth = synth_repo(&tmp.path().join("synth.git"), 3, 60, 4, 20, 2);
    let c = |i: usize| &synth.commits[i];
    let main = &synth.main;
    let m = |refs: Vec<(&str, usize)>| {
        let mut m = Manifest {
            format_version: 1,
            tier: "mcopy".into(),
            repos: vec![repo_entry(
                "synth/one",
                &synth.dir,
                refs.into_iter().map(|(n, i)| ref_at(n, c(i))).collect(),
            )],
        };
        m.sort();
        m.validate().unwrap();
        m
    };
    let a = m(vec![("refs/heads/main", main[0])]);
    let b = m(vec![
        ("refs/heads/main", main[2]),
        ("refs/heads/new", main[1]),
    ]);
    let dir = tmp.path().join("index");
    std::fs::create_dir_all(&dir).unwrap();
    Fx {
        _tmp: tmp,
        a,
        b,
        dir,
    }
}

fn copies(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join(MANIFESTS_DIR))
        .map(|rd| {
            rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn write_record(dir: &Path, rec: &SnapshotRecord) {
    std::fs::write(
        dir.join(CURRENT_FILE),
        serde_json::to_vec_pretty(rec).unwrap(),
    )
    .unwrap();
}

fn open_err(dir: &Path) -> String {
    let e = Generation::open_current(dir, &SegmentCache::new()).unwrap_err();
    format!("{e:#}")
}

#[test]
fn every_writer_records_a_copy_that_round_trips_and_old_copies_are_collected() {
    let fx = fixture();
    let dir = &fx.dir;
    let mut e = SpikeEngine::legacy_d2();
    for (step, m) in [(0, &fx.a), (1, &fx.b), (2, &fx.a)] {
        if step == 0 {
            e.index(m, dir).unwrap();
        } else {
            e.update(m, dir).unwrap();
        }
        let rec = read_record(dir).unwrap().unwrap();
        let named = rec.manifest.as_ref().expect("a manifest copy").path.clone();
        assert_eq!(named, format!("{MANIFESTS_DIR}/m-{step:08}.json"));
        let g = Generation::open_current(dir, &SegmentCache::new()).unwrap();
        assert_eq!(g.manifest(), Some(m), "step {step}");
        // The unpinned open reads the same copy.
        assert_eq!(Generation::open(dir, None).unwrap().manifest(), Some(m));
        // Only the named copy is left.
        assert_eq!(copies(dir), vec![format!("m-{step:08}.json")]);
    }
    e.compact(&fx.a, dir).unwrap();
    let g = Generation::open_current(dir, &SegmentCache::new()).unwrap();
    assert_eq!(g.manifest(), Some(&fx.a));
    assert_eq!(copies(dir), vec!["m-00000003.json".to_string()]);
    // The resolver returns the copy with the pins.
    let r = resolve_current(dir, |_, _| None).unwrap().unwrap();
    assert_eq!(r.manifest.as_ref(), Some(&fx.a));
    assert_eq!(r.pins.len(), 1);
}

/// A copy-less record (from before manifest copies) whose generation is
/// below a segment it names is refused as corrupt (lane index-robust D2,
/// the copy-less half); the same record with its true generation opens.
#[test]
fn a_copy_less_record_naming_a_newer_segment_is_refused() {
    let fx = fixture();
    let dir = &fx.dir;
    let mut e = SpikeEngine::legacy_d2();
    e.index(&fx.a, dir).unwrap();
    e.update(&fx.b, dir).unwrap();
    let mut rec = read_record(dir).unwrap().unwrap();
    assert!(rec.overlay.is_some());
    rec.manifest = None;
    write_record(dir, &rec);
    assert!(Generation::open_current(dir, &SegmentCache::new()).is_ok());
    rec.generation -= 1;
    write_record(dir, &rec);
    let err = format!(
        "{:#}",
        Generation::open_current(dir, &SegmentCache::new()).unwrap_err()
    );
    assert!(err.contains("CURRENT is corrupt"), "{err}");
}

#[test]
fn a_record_without_the_field_reads_as_before() {
    let fx = fixture();
    let dir = &fx.dir;
    let mut e = SpikeEngine::legacy_d2();
    e.index(&fx.a, dir).unwrap();
    e.update(&fx.b, dir).unwrap();
    let mut rec = read_record(dir).unwrap().unwrap();
    rec.manifest = None;
    write_record(dir, &rec);
    let text = std::fs::read_to_string(dir.join(CURRENT_FILE)).unwrap();
    assert!(!text.contains("\"manifest\""), "absent, not null: {text}");
    let g = Generation::open_current(dir, &SegmentCache::new()).unwrap();
    assert!(g.manifest().is_none());
    assert_eq!(g.manifest_fingerprint(), manifest_fingerprint(&fx.b));
    // The next writer records a copy again.
    e.update(&fx.a, dir).unwrap();
    let g = Generation::open_current(dir, &SegmentCache::new()).unwrap();
    assert_eq!(g.manifest(), Some(&fx.a));
}

#[test]
fn a_corrupt_or_mismatched_copy_refuses_the_generation() {
    let fx = fixture();
    let dir = &fx.dir;
    let mut e = SpikeEngine::legacy_d2();
    e.index(&fx.a, dir).unwrap();
    e.update(&fx.b, dir).unwrap();
    let rec = read_record(dir).unwrap().unwrap();
    let mrec = rec.manifest.clone().unwrap();
    let path = dir.join(&mrec.path);
    let good = std::fs::read(&path).unwrap();

    // One flipped byte: the BLAKE3 differs.
    let mut bad = good.clone();
    let i = bad.iter().position(|&b| b == b'{').unwrap();
    bad[i] = b'[';
    std::fs::write(&path, &bad).unwrap();
    assert!(open_err(dir).contains("BLAKE3"), "{}", open_err(dir));
    assert!(Generation::open(dir, None).is_err());
    std::fs::write(&path, &good).unwrap();

    // A self-consistent copy (length and BLAKE3 rewritten in CURRENT) of
    // another manifest: a root-tree change, and a ref-set change.
    let mut moved = fx.b.clone();
    moved.repos[0].refs[0].root_tree = fx.a.repos[0].refs[0].root_tree.clone();
    let mut fewer = fx.b.clone();
    fewer.repos[0].refs.pop();
    for other in [moved, fewer] {
        let bytes = other.to_json_string().unwrap().into_bytes();
        std::fs::write(&path, &bytes).unwrap();
        let mut r = rec.clone();
        let m = r.manifest.as_mut().unwrap();
        m.len = bytes.len() as u64;
        m.blake3 = blake3::hash(&bytes).to_hex().to_string();
        write_record(dir, &r);
        let err = open_err(dir);
        assert!(err.contains("fingerprint differs"), "{err}");
    }
    std::fs::write(&path, &good).unwrap();
    write_record(dir, &rec);
    Generation::open_current(dir, &SegmentCache::new()).unwrap();

    // A path outside manifests/ is refused before anything is read.
    let mut r = rec.clone();
    r.manifest.as_mut().unwrap().path = "../escape.json".into();
    write_record(dir, &r);
    assert!(
        open_err(dir).contains("bad manifest copy path"),
        "{}",
        open_err(dir)
    );
    write_record(dir, &rec);

    // A missing copy is an error, never a generation without a manifest.
    std::fs::remove_file(&path).unwrap();
    assert!(open_err(dir).contains("reading"), "{}", open_err(dir));
}

#[test]
fn a_copy_that_disagrees_with_the_live_refs_is_refused() {
    // CURRENT's own root trees (the live refs') against the copy: the
    // fingerprints agree, the root tree does not.
    let fx = fixture();
    let dir = &fx.dir;
    SpikeEngine::legacy_d2().index(&fx.a, dir).unwrap();
    let rec = read_record(dir).unwrap().unwrap();
    let mut r = rec.clone();
    r.base.repos[0].refs[0].root_tree = "0".repeat(40);
    write_record(dir, &r);
    let err = open_err(dir);
    assert!(err.contains("root tree differs"), "{err}");
    write_record(dir, &rec);
    Generation::open_current(dir, &SegmentCache::new()).unwrap();
}

//! R67 (`status/rollback.md`): every refusal of an index another release
//! or builder wrote is the typed [`NeedsRebuild`], which the daemon
//! matches structurally and rebuilds on; damage stays an ordinary error.
//! Each case is written by hand with its checksums fixed up
//! (`lanternfish_index::tamper`).

mod common;

use std::path::Path;

use common::{ref_at, repo_entry, synth_repo};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::generation::{Generation, SegmentCache};
use lanternfish_index::refusal::{RebuildReason, needs_rebuild};
use lanternfish_index::snapshot::read_record;
use lanternfish_index::tamper::{self, Damage};
use lanternfish_index::{Snapshot, SpikeEngine};

/// An index of `a` updated to `b`: a base and an overlay with docs.
fn indexed(root: &Path) -> std::path::PathBuf {
    let synth = synth_repo(&root.join("synth.git"), 3, 60, 4, 20, 2);
    let c = |i: usize| &synth.commits[i];
    let main = &synth.main;
    let m = |refs: Vec<(&str, usize)>| {
        let mut m = Manifest {
            format_version: 1,
            tier: "refusals".into(),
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
    let dir = root.join("index");
    std::fs::create_dir_all(&dir).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.index(&a, &dir).unwrap();
    e.update(&b, &dir).unwrap();
    let rec = read_record(&dir).unwrap().unwrap();
    assert!(rec.overlay.as_ref().is_some_and(|o| o.docs > 0));
    dir
}

/// An index of `a` only: a base and no overlay.
fn indexed_base_only(root: &Path) -> std::path::PathBuf {
    let synth = synth_repo(&root.join("synth.git"), 3, 60, 4, 20, 2);
    let mut m = Manifest {
        format_version: 1,
        tier: "refusals".into(),
        repos: vec![repo_entry(
            "synth/one",
            &synth.dir,
            vec![ref_at("refs/heads/main", &synth.commits[synth.main[0]])],
        )],
    };
    m.sort();
    m.validate().unwrap();
    let dir = root.join("index");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&m, &dir).unwrap();
    let rec = read_record(&dir).unwrap().unwrap();
    assert!(rec.overlay.is_none() && rec.manifest.is_some(), "{rec:?}");
    dir
}

/// Every way a reader opens a generation: pinned (the serve role), unpinned
/// with `CURRENT`'s own fingerprint (the daemon's probe), and unpinned.
fn open_errors(dir: &Path, fp: &str) -> Vec<anyhow::Error> {
    vec![
        Generation::open_current(dir, &SegmentCache::new())
            .map(drop)
            .expect_err("open_current must refuse"),
        Snapshot::open(dir, Some(fp))
            .map(drop)
            .expect_err("Snapshot::open must refuse"),
        Generation::open(dir, None)
            .map(drop)
            .expect_err("Generation::open must refuse"),
    ]
}

#[test]
fn each_newer_release_shape_is_a_typed_refusal() {
    for reason in RebuildReason::ALL {
        let tmp = tempfile::tempdir().unwrap();
        let dir = indexed(tmp.path());
        let fp = read_record(&dir).unwrap().unwrap().manifest_fingerprint;
        assert!(Generation::open_current(&dir, &SegmentCache::new()).is_ok());
        tamper::future_release(&dir, reason).unwrap();
        for e in open_errors(&dir, &fp) {
            assert_eq!(needs_rebuild(&e), Some(reason), "{reason:?}: {e:#}");
            let text = format!("{e:#}");
            assert!(text.contains("rebuild the index"), "{text}");
        }
    }
}

#[test]
fn damage_stays_loud() {
    for d in Damage::ALL {
        let tmp = tempfile::tempdir().unwrap();
        let dir = indexed(tmp.path());
        let fp = read_record(&dir).unwrap().unwrap().manifest_fingerprint;
        tamper::damage(&dir, d).unwrap();
        for e in open_errors(&dir, &fp) {
            // Loud: fatal, or rebuilt with the old directory kept (never
            // a refusal whose old directory is removed).
            assert!(
                needs_rebuild(&e).is_none_or(RebuildReason::keeps_old),
                "{d:?}: {e:#}"
            );
        }
    }
}

/// R67 M2: in a generation without an overlay, damage to `CURRENT` (no
/// checksum of its own) stays loud too: a changed fingerprint is checked
/// against the base meta's (CRC-checked) before it is typed as another
/// fingerprint scheme, and a changed key or format string is kept.
#[test]
fn damage_stays_loud_without_an_overlay() {
    for d in Damage::BASE_ONLY {
        let tmp = tempfile::tempdir().unwrap();
        let dir = indexed_base_only(tmp.path());
        let fp = read_record(&dir).unwrap().unwrap().manifest_fingerprint;
        tamper::damage(&dir, d).unwrap();
        for e in open_errors(&dir, &fp) {
            assert!(
                needs_rebuild(&e).is_none_or(RebuildReason::keeps_old),
                "{d:?}: {e:#}"
            );
        }
        if d == Damage::CurrentFingerprint {
            // Fatal: it names the damage.
            let e = Generation::open_current(&dir, &SegmentCache::new())
                .map(drop)
                .unwrap_err();
            assert_eq!(needs_rebuild(&e), None);
            assert!(format!("{e:#}").contains("CURRENT is corrupt"), "{e:#}");
        }
    }
}

/// Every non-test source line of this crate that tells the reader to
/// rebuild, with whether it is typed. A new one fails here until it is
/// classified: typed ([`RebuildReason`]) when another release or builder
/// writes it, untyped (loud) when it is damage or not a format question.
#[test]
fn every_rebuild_text_is_classified() {
    const SITES: &[(&str, &str, bool)] = &[
        // Typed: `format.rs` constants and versions (FormatVersion).
        (
            "format.rs",
            "(old format); rebuild the index with `lanternfish index`\";",
            true,
        ),
        (
            "format.rs",
            "(format 3 or 4, before the tree catalog); rebuild the index with `lanternfish index`\";",
            true,
        ),
        (
            "format.rs",
            "(this reader opens {READABLE_VERSIONS:?}); rebuild the index with `lanternfish index`\"",
            true,
        ),
        // Typed: ContentRules, Builder.
        (
            "reader.rs",
            ".context(\"index records content rules this build does not know; rebuild it\"),",
            true,
        ),
        ("reader.rs", "{want:?}); rebuild it\",", true),
        // Untyped: a segment answering for another manifest than asked
        // (inside a generation `CURRENT`, by the same writer: damage).
        (
            "reader.rs",
            "\"index was built from a different manifest (fingerprint {} != {fp}); rebuild it\",",
            false,
        ),
        // Untyped: rules other than the configured ones (the daemon's
        // content-rules rebuild owns that case).
        (
            "reader.rs",
            "\"index was built under other skip rules ({:?}, required {:?}); rebuild it\",",
            false,
        ),
        // Untyped: damage (per-document checksum).
        (
            "reader.rs",
            "corrupt; no answer that reads it is given (compact the index to rebuild it from the mirrors, or rebuild it with `lanternfish index`)\",",
            false,
        ),
        // Typed: SnapshotFormat.
        (
            "snapshot.rs",
            "\"{}: snapshot format {:?}, expected {SNAPSHOT_FORMAT:?}; rebuild the index\",",
            true,
        ),
        // Untyped: a generation of another manifest than the caller asked
        // for (stale, not another format).
        (
            "generation.rs",
            "fingerprint {}, not {fp}); update or rebuild it\",",
            false,
        ),
    ];
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found: Vec<(String, String)> = Vec::new();
    for e in std::fs::read_dir(&src).unwrap() {
        let p = e.unwrap().path();
        assert!(!p.is_dir(), "make the scan recursive: {}", p.display());
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if p.extension().is_none_or(|x| x != "rs") || name == "refusal.rs" || name == "tamper.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&p).unwrap();
        let body = text.split("#[cfg(test)]\nmod tests").next().unwrap();
        for line in body.lines() {
            let t = line.trim();
            if t.starts_with("//") {
                continue;
            }
            if t.contains("rebuild the index") || t.contains("rebuild it") {
                found.push((name.clone(), t.to_owned()));
            }
        }
    }
    found.sort();
    let mut want: Vec<(String, String)> = SITES
        .iter()
        .map(|(f, l, _)| ((*f).to_owned(), (*l).to_owned()))
        .collect();
    want.sort();
    assert_eq!(found, want, "classify the new rebuild text in SITES");
}

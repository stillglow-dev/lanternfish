//! Per-document content sums (lane index-robust D1): format 7/8 indexes
//! carry a BLAKE3-64 sum per doc in a CRC-checked idx section, and the
//! first content read of a doc through a mapping checks it (the scrub
//! re-checks: `verify_once.rs`). Here: the typed error on every read path, the
//! verify-once property of a query, compatibility with format 5/6
//! segments (open, serve, log, upgrade on rewrite, never copy unchecked
//! bytes into a summed segment), compaction healing a corrupt doc (it
//! rebuilds from the mirrors), and a non-gating cost measurement.
//! The flip sweeps are in `corruption.rs`.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use common::{exhaustive, query, ref_at, repo_entry, tree_commit};
use lanternfish_core::{Engine, Manifest, Query, SearchOpts};
use lanternfish_index::format::{
    CONTENT_FILE, FORMAT_VERSION, FORMAT_VERSION_NO_DOC_SUMS, FORMAT_VERSION_V2,
    FORMAT_VERSION_V2_NO_DOC_SUMS, Header, INDEX_FILE, SectionKind, doc_sum,
};
use lanternfish_index::reader::ContentCorrupt;
use lanternfish_index::scheme::AnyScheme;
use lanternfish_index::snapshot::read_record;
use lanternfish_index::sparse::SparseScheme;
use lanternfish_index::{Snapshot, SpikeEngine};

const A_RS: &[u8] = b"pub fn alpha() -> u32 { 1 }\n// needle in alpha\n";
const B_RS: &[u8] = b"pub fn beta() -> u32 { 2 }\n// needle in beta\nfn more() {}\n";
const C_TXT: &[u8] = b"no match here\n";
const D_TXT: &[u8] = b"needle the fourth, needle again\nand needle on line two? no, three\n";
const E_TXT: &[u8] = b"needle five\n";

struct Fx {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    a: Manifest,
    b: Manifest,
    c: Manifest,
}

/// A: one ref. B: A plus a ref with new docs (an overlay). C: B plus one
/// more new doc, so an update to C finds B's overlay docs in the
/// previous overlay (the copy path). Every doc is at two paths of two
/// refs, so a doc has several occurrences in an answer.
fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_owned();
    let mirror = root.join("m.git");
    let one = tree_commit(
        &mirror,
        "refs/heads/main",
        &[("a.rs", A_RS), ("copy/a.rs", A_RS), ("c.txt", C_TXT)],
    );
    let two = tree_commit(
        &mirror,
        "refs/heads/next",
        &[
            ("a.rs", A_RS),
            ("b.rs", B_RS),
            ("copy/b.rs", B_RS),
            ("d.txt", D_TXT),
        ],
    );
    let three = tree_commit(
        &mirror,
        "refs/heads/third",
        &[("b.rs", B_RS), ("d.txt", D_TXT), ("e.txt", E_TXT)],
    );
    let mk = |refs| {
        let mut m = Manifest {
            format_version: 1,
            tier: "sums".into(),
            repos: vec![repo_entry("x/one", &mirror, refs)],
        };
        m.sort();
        m
    };
    let a = mk(vec![
        ref_at("refs/heads/main", &one),
        ref_at("refs/heads/also", &one),
    ]);
    let b = mk(vec![
        ref_at("refs/heads/main", &one),
        ref_at("refs/heads/also", &one),
        ref_at("refs/heads/next", &two),
    ]);
    let c = mk(vec![
        ref_at("refs/heads/main", &one),
        ref_at("refs/heads/also", &one),
        ref_at("refs/heads/next", &two),
        ref_at("refs/heads/third", &three),
    ]);
    Fx {
        _tmp: tmp,
        root,
        a,
        b,
        c,
    }
}

fn needle() -> Query {
    query("N", "needle", false, true, None)
}

fn engine(sparse: bool) -> SpikeEngine {
    if sparse {
        SpikeEngine::with_scheme(
            AnyScheme::Sparse(SparseScheme::default_trained(8).unwrap()),
            lanternfish_core::SkipRules::LEGACY_D2,
        )
    } else {
        SpikeEngine::legacy_d2()
    }
}

/// `dir` at B: a base (A) and an overlay.
fn at_b(fx: &Fx, name: &str, sparse: bool) -> PathBuf {
    let dir = fx.root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let mut e = engine(sparse);
    e.index(&fx.a, &dir).unwrap();
    e.update(&fx.b, &dir).unwrap();
    dir
}

fn chain_has_corrupt(e: &anyhow::Error) -> Option<ContentCorrupt> {
    e.chain()
        .find_map(|c| c.downcast_ref::<ContentCorrupt>())
        .cloned()
}

/// Flip one byte of the doc whose content is `needle_doc` in segment
/// `seg` of `dir`; returns that doc's local id.
fn flip_doc(dir: &Path, seg: &str, content: &[u8]) -> u32 {
    let path = dir.join(seg).join(CONTENT_FILE);
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes
        .windows(content.len())
        .position(|w| w == content)
        .expect("doc in segment");
    bytes[at + content.len() / 2] ^= 0x20;
    std::fs::write(&path, bytes).unwrap();
    let ix = lanternfish_index::Index::open(&dir.join(seg), None).unwrap();
    (0..ix.n_docs())
        .find(|&d| ix.content_len(d).unwrap() == content.len() as u64 && ix.content(d).is_err())
        .unwrap()
}

/// A corrupt doc is a typed error on every read path, single-target and
/// search, in the base and in the overlay; its length (from the
/// CRC-checked doc table) still reads, and uncorrupted docs still read.
#[test]
fn a_corrupt_doc_is_a_typed_error_on_every_read_path() {
    let fx = fixture();
    for (seg_of, content) in [("base", A_RS), ("overlay", D_TXT)] {
        let dir = at_b(&fx, &format!("typed-{seg_of}"), false);
        let rec = read_record(&dir).unwrap().unwrap();
        let seg = if seg_of == "base" {
            rec.base.dir.clone()
        } else {
            rec.overlay.as_ref().unwrap().dir.clone()
        };
        let local = flip_doc(&dir, &seg, content);
        let s = Snapshot::open_pinned(&dir).unwrap();
        let g = s.as_generation();
        let gdoc = if seg_of == "base" {
            local
        } else {
            s.base().n_docs() + local
        };
        // Single-target read (file read, snippets, nav inputs, compare).
        let e = g.content(gdoc).unwrap_err();
        let c = chain_has_corrupt(&e).unwrap_or_else(|| panic!("{seg_of}: untyped: {e:#}"));
        assert_eq!(c.doc, local);
        assert!(e.to_string().contains("does not match its checksum"), "{e}");
        assert_eq!(g.content_len(gdoc).unwrap(), content.len() as u64);
        // Search, with and without line text, top-k and exhaustive: the
        // query fails closed, never answers without the doc.
        for opts in [
            SearchOpts::exhaustive(),
            SearchOpts {
                include_line_text: false,
                ..SearchOpts::exhaustive()
            },
        ] {
            let e = s.search(&needle(), &opts).unwrap_err();
            assert!(chain_has_corrupt(&e).is_some(), "{seg_of}: {e:#}");
        }
        let mut eng = SpikeEngine::legacy_d2();
        eng.open_current(&dir).unwrap();
        let e = eng
            .search(&needle(), &SearchOpts::exhaustive())
            .unwrap_err();
        assert!(chain_has_corrupt(&e).is_some(), "{seg_of}: {e:#}");
        // A query that never reads the doc is unaffected.
        let r = s
            .search(
                &query("Q", "no match here", false, true, None),
                &SearchOpts::exhaustive(),
            )
            .unwrap();
        assert!(r.complete);
        assert!(!r.hits.is_empty());
        // Compaction rebuilds the base from the mirrors, not from
        // `content.bin`, so it heals the corruption: the query answers
        // again, as a fresh build does.
        drop((s, eng));
        engine(false).compact(&fx.b, &dir).unwrap();
        assert_ne!(read_record(&dir).unwrap().unwrap(), rec);
        let mut eng = SpikeEngine::legacy_d2();
        eng.open_current(&dir).unwrap();
        let clean = at_b(&fx, &format!("typed-clean-{seg_of}"), false);
        let mut want = SpikeEngine::legacy_d2();
        want.open_current(&clean).unwrap();
        assert_eq!(exhaustive(&eng, &needle()), exhaustive(&want, &needle()));
    }
}

/// A doc with many occurrences in an answer is hashed once per query:
/// bytes hashed equal bytes scanned, on the base-only path and on the
/// base + overlay path, with line text.
#[test]
fn each_doc_is_hashed_once_per_query() {
    let fx = fixture();
    // Base only.
    let dir = fx.root.join("once-base");
    std::fs::create_dir_all(&dir).unwrap();
    engine(false).index(&fx.a, &dir).unwrap();
    let s = Snapshot::open(&dir, None).unwrap();
    let before = s.base().hashed_bytes();
    let r = s.search(&needle(), &SearchOpts::exhaustive()).unwrap();
    assert!(r.hits.len() >= 4, "a doc at several occurrences");
    let scanned = r.stats.bytes_scanned.unwrap();
    assert_eq!(s.base().hashed_bytes() - before, scanned);
    // Base + overlay.
    let dir = at_b(&fx, "once-ov", false);
    let s = Snapshot::open(&dir, None).unwrap();
    let hashed = |s: &Snapshot| s.base().hashed_bytes() + s.overlay_index().unwrap().hashed_bytes();
    let before = hashed(&s);
    let r = s.search(&needle(), &SearchOpts::exhaustive()).unwrap();
    assert!(r.hits.len() >= 8, "{}", r.hits.len());
    assert_eq!(hashed(&s) - before, r.stats.bytes_scanned.unwrap());
}

/// Rewrite the idx of segment `seg` as the format before per-document
/// sums (5 or 6): drop the `DocSums` entry and lower the version. The
/// section bytes stay in the file, unreferenced, as an older writer would
/// not have written them; nothing else changes.
fn downgrade(dir: &Path, seg: &str) {
    let path = dir.join(seg).join(INDEX_FILE);
    let mut bytes = std::fs::read(&path).unwrap();
    let mut h = Header::decode(&bytes).unwrap();
    let old_len = Header::encoded_len_for(h.format_version, h.sections.len());
    h.format_version = match h.format_version {
        FORMAT_VERSION => FORMAT_VERSION_NO_DOC_SUMS,
        FORMAT_VERSION_V2 => FORMAT_VERSION_V2_NO_DOC_SUMS,
        v => panic!("version {v}"),
    };
    h.sections.retain(|s| s.kind != SectionKind::DocSums);
    let enc = h.encode();
    bytes[..enc.len()].copy_from_slice(&enc);
    bytes[enc.len()..old_len].fill(0);
    std::fs::write(&path, bytes).unwrap();
}

/// An index written before per-document sums (format 5, and 6 for sparse
/// grams) opens and serves the same answers unchecked; an update writes
/// a summed overlay and does not copy the unchecked overlay's bytes into
/// it (it reads them from the mirror); a compaction writes a summed base.
#[test]
fn a_format_5_or_6_index_serves_and_is_upgraded_by_rewrites() {
    let fx = fixture();
    for sparse in [false, true] {
        let clean = at_b(&fx, &format!("clean-{sparse}"), sparse);
        let want_b = {
            let mut e = SpikeEngine::legacy_d2();
            e.open_current(&clean).unwrap();
            exhaustive(&e, &needle())
        };
        let dir = at_b(&fx, &format!("legacy-{sparse}"), sparse);
        let rec = read_record(&dir).unwrap().unwrap();
        downgrade(&dir, &rec.base.dir);
        downgrade(&dir, &rec.overlay.as_ref().unwrap().dir);
        let s = Snapshot::open_pinned(&dir).unwrap();
        let legacy = if sparse {
            FORMAT_VERSION_V2_NO_DOC_SUMS
        } else {
            FORMAT_VERSION_NO_DOC_SUMS
        };
        assert_eq!(s.base().format_version(), legacy);
        assert!(!s.base().has_doc_sums());
        assert!(!s.overlay_index().unwrap().has_doc_sums());
        let mut e = SpikeEngine::legacy_d2();
        e.open_current(&dir).unwrap();
        assert_eq!(exhaustive(&e, &needle()), want_b, "sparse={sparse}");
        drop((s, e));

        // Update to C: B's overlay docs are not copied from the unchecked
        // overlay.
        let st = engine(sparse).update(&fx.c, &dir).unwrap();
        assert_eq!(st.extra["overlay_docs_copied"], 0, "{:?}", st.extra);
        let s = Snapshot::open_pinned(&dir).unwrap();
        assert!(
            !s.base().has_doc_sums(),
            "the base is not rewritten by update"
        );
        assert!(s.overlay_index().unwrap().has_doc_sums());
        let fresh = fx.root.join(format!("fresh-c-{sparse}"));
        std::fs::create_dir_all(&fresh).unwrap();
        let mut f = engine(sparse);
        f.index(&fx.c, &fresh).unwrap();
        let want_c = exhaustive(&f, &needle());
        let mut e = SpikeEngine::legacy_d2();
        e.open_current(&dir).unwrap();
        assert_eq!(exhaustive(&e, &needle()), want_c);
        drop((s, e));

        // Compaction: a summed base.
        engine(sparse).compact(&fx.c, &dir).unwrap();
        let s = Snapshot::open_pinned(&dir).unwrap();
        assert!(s.base().has_doc_sums());
        let want = if sparse {
            FORMAT_VERSION_V2
        } else {
            FORMAT_VERSION
        };
        assert_eq!(s.base().format_version(), want);
        let mut e = SpikeEngine::legacy_d2();
        e.open_current(&dir).unwrap();
        assert_eq!(exhaustive(&e, &needle()), want_c);
    }
    // With a summed previous overlay, the same update copies (the copy
    // path is live, so the zero above is the legacy rule at work).
    let dir = at_b(&fx, "summed", false);
    let st = engine(false).update(&fx.c, &dir).unwrap();
    assert!(
        st.extra["overlay_docs_copied"].as_u64().unwrap() > 0,
        "{:?}",
        st.extra
    );
}

/// The CLI on a format 5 index logs, once per segment, that it is served
/// unchecked.
#[test]
fn a_format_5_segment_is_reported_once_in_the_log() {
    let fx = fixture();
    let dir = at_b(&fx, "log", false);
    let rec = read_record(&dir).unwrap().unwrap();
    downgrade(&dir, &rec.base.dir);
    let pc = fx.root.join("c.json");
    fx.c.save(&pc).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish"))
        .args(["update", "--manifest"])
        .arg(&pc)
        .arg("--index-dir")
        .arg(&dir)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let n = err.matches("written before per-document checksums").count();
    assert_eq!(n, 1, "{err}");
}

/// Cost, non-gating (macOS dev box; the build profile of the run is
/// printed): the per-document hash rate, against the CRC the idx uses.
#[test]
fn hash_rate_non_gating() {
    let buf: Vec<u8> = (0..16u32 << 20)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let docs: Vec<&[u8]> = buf.chunks(8 << 10).collect();
    let t = Instant::now();
    let mut x = 0u8;
    for d in &docs {
        x ^= doc_sum(d)[0];
    }
    let blake = t.elapsed();
    let t = Instant::now();
    let mut y = 0u32;
    for d in &docs {
        y ^= lanternfish_index::crc::crc32(d);
    }
    let crc = t.elapsed();
    let mb = buf.len() as f64 / (1 << 20) as f64;
    eprintln!(
        "hash rate over {mb} MiB in 8 KiB docs ({} build) [{}]: BLAKE3-64 {:.0} MiB/s, CRC-32 \
         {:.0} MiB/s ({x}{y})",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        lanternfish_index::NON_GATING_LABEL,
        mb / blake.as_secs_f64(),
        mb / crc.as_secs_f64(),
    );
}

/// Search overhead, non-gating (run in release with `--ignored
/// --nocapture`): the same synthetic index served with per-document sums
/// and after a downgrade to format 5 (unchecked), a few queries repeated;
/// prints bytes hashed per query and the median time of each.
#[test]
#[ignore = "measurement (non-gating): run in release with --ignored --nocapture"]
fn search_overhead_non_gating() {
    let tmp = tempfile::tempdir().unwrap();
    let synth = common::synth_repo(&tmp.path().join("s.git"), 7, 4000, 4, 200, 2);
    let mut m = Manifest {
        format_version: 1,
        tier: "measure".into(),
        repos: vec![repo_entry(
            "s/one",
            &synth.dir,
            vec![
                ref_at(
                    "refs/heads/main",
                    &synth.commits[*synth.main.last().unwrap()],
                ),
                ref_at("refs/heads/old", &synth.commits[synth.main[0]]),
            ],
        )],
    };
    m.sort();
    let dir = tmp.path().join("ix");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&m, &dir).unwrap();
    let qs = [
        query("lit", "TOKEN_1", false, true, None),
        query("re", "line (alpha|beta) [0-9]+", true, true, None),
        query("ci", "token_42", false, false, None),
    ];
    let run = |label: &str| {
        let s = Snapshot::open(&dir, None).unwrap();
        for q in &qs {
            let mut times = Vec::new();
            let mut hashed = 0;
            let mut scanned = 0;
            for _ in 0..15 {
                let h0 = s.base().hashed_bytes();
                let t = Instant::now();
                let r = s.search(q, &SearchOpts::exhaustive()).unwrap();
                times.push(t.elapsed());
                hashed = s.base().hashed_bytes() - h0;
                scanned = r.stats.bytes_scanned.unwrap();
            }
            times.sort();
            eprintln!(
                "{label} {}: median {:?}, bytes scanned {scanned}, bytes hashed {hashed} [{}]",
                q.id,
                times[times.len() / 2],
                lanternfish_index::NON_GATING_LABEL
            );
        }
    };
    run("sums");
    downgrade(&dir, ".");
    run("unchecked");
}

/// Review M1: an update over a previous overlay with a corrupt doc reads
/// that blob from the mirror (counted), publishes, and answers as a fresh
/// build does; it never stops publishing.
#[test]
fn an_update_over_a_corrupt_overlay_doc_reads_the_mirror_and_publishes() {
    let fx = fixture();
    let dir = at_b(&fx, "m1", false);
    let rec = read_record(&dir).unwrap().unwrap();
    flip_doc(&dir, &rec.overlay.as_ref().unwrap().dir, D_TXT);
    let st = engine(false).update(&fx.c, &dir).unwrap();
    assert_eq!(st.extra["corrupt_docs_reread"], 1, "{:?}", st.extra);
    assert!(read_record(&dir).unwrap().unwrap().generation > rec.generation);
    let fresh = fx.root.join("m1-fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    let mut f = engine(false);
    f.index(&fx.c, &fresh).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.open_current(&dir).unwrap();
    assert_eq!(exhaustive(&e, &needle()), exhaustive(&f, &needle()));
}
